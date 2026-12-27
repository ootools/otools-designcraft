//! DesignCraft 的 OTools 插件外壳。
//!
//! 本文件改编自上游 `apps/designcraft-web/src/web.rs`（上游 eframe web runner 的外壳）。
//! 改动都在「文件从哪来、存到哪去」上：
//!
//! 1. `services()` 的 `open_async` / `write` / `download` 走 [`otools`]
//! 2. 首次启动时用 OTools 的界面主题给 egui 一个初始亮度
//! 3. 不在 OTools 里时（把 dist 拖进普通浏览器）退回浏览器下载
//!
//! 上游 `crates/*` 一律不改：它们按 upstream.pin 的 commit 拉取，保持原样才能干净地跟上上游。

#[cfg(target_arch = "wasm32")]
mod otools;

#[cfg(target_arch = "wasm32")]
mod fontbridge;

#[cfg(target_arch = "wasm32")]
mod web {
    use std::cell::{Cell, RefCell};

    use designcraft_engine::Session;
    use designcraft_ui_egui::{DesignApp, ImportRequest, ImportedFile, Inbox, Services, theme::Brightness};
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::JsCast as _;

    const CANVAS_ID: &str = "designcraft_canvas";
    const LOADING_ID: &str = "designcraft_loading";

    /// 包一层应用：读拖放进来的文件（浏览器讲异步），通过 inbox 交给应用。
    struct WebShell {
        app: DesignApp,
        inbox: Inbox,
    }

    thread_local! {
        /// 宿主语言切换后，下一帧把 host locale 写进 `app.ui.language` 并重渲染。
        static NEEDS_LANG_SYNC: Cell<bool> = const { Cell::new(true) };
        /// 缓存 egui Context，供语言切换事件触发重绘。
        static APP_CTX: RefCell<Option<egui::Context>> = const { RefCell::new(None) };
    }

    impl eframe::App for WebShell {
        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            APP_CTX.with(|c| *c.borrow_mut() = Some(ctx.clone()));
            // 跟随宿主语言：切换后下一帧把 host locale 写进 `app.ui.language`（重渲染）。
            if NEEDS_LANG_SYNC.with(|f| f.replace(false)) {
                let code = host_lang_code(&crate::otools::host_language());
                if self.app.ui.language != code {
                    self.app.ui.language = code;
                }
            }
            let dropped = ctx.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
            for f in dropped {
                let request = self.app.import_request("drop");
                let inbox = self.inbox.clone();
                let ctx = ctx.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let name = f.path().file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "dropped".into());
                    match f.bytes_async().await {
                        Ok(bytes) => {
                            inbox.lock().unwrap_or_else(|e| e.into_inner()).push(ImportedFile { request, name, bytes });
                            ctx.request_repaint();
                        }
                        Err(e) => log::error!("读拖放文件 {name} 失败：{e}"),
                    }
                });
            }
            // 宿主投递的「打开方式」：系统里双击已绑定扩展名的文件 → 推进 inbox，
            // 紧接的 app.logic 会把它当一次普通导入（文档走 openBytes、媒体走 place）。
            crate::otools::drain_delivered();
            self.app.logic(ctx);
            // 系统字体桥：应用要过的系统字体（菜单里选了、文档引用了）按需读字节装库。
            crate::fontbridge::poll(ctx);
            // 让插件更纯粹：吞掉所有社区/外部链接（Discord、ArtCraft 官网、上游 GitHub），
            // 点击不再跳出插件。文档内普通链接不受影响。
            ctx.output_mut(|o| {
                o.commands.retain(|c| match c {
                    egui::OutputCommand::OpenUrl(u) => !crate::otools::is_community_url(&u.url),
                    _ => true,
                });
            });
        }

        fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
            // 浏览器把未知键名当文本事件；插件里 eframe 直接给键名，不需要这层修正。
            designcraft_ui_egui::drop_key_name_text(raw, ctx.text_edit_focused());
            self.app.raw_input_hook(ctx, raw);
        }

        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            self.app.ui(ui);
        }
    }

    fn query() -> String {
        web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default()
    }

    /// 请求一次重绘（缓存下来的 egui Context；供字体桥等后台任务用）。
    pub fn request_repaint() {
        if let Some(ctx) = APP_CTX.with(|c| c.borrow().clone()) {
            ctx.request_repaint();
        }
    }

    fn has_flag(query: &str, key: &str) -> bool {
        // 与上游 browser_policy.rs 一致：键精确匹配，值忽略（?sample=false 也算开）。
        query.trim_start_matches('?').split('&').any(|p| p == key || p.starts_with(&format!("{key}=")))
    }

    /// 宿主服务：在 OTools 里用宿主的对话框与磁盘；否则退回上游网页版的行为。
    ///
    /// 上游 0.15 起 wasm 不再有 `pick_save`：保存（含「另存为」）统一把建议文件名连同
    /// 字节交给 `download` 服务。宿主侧由 index.html 的 name→path 映射兜底——首次保存
    /// 弹对话框，之后同名静默覆写（见 `shell/index.html` 的 `saveFile`）。
    fn services(inbox: Inbox) -> Services {
        let shared = inbox.clone();
        if crate::otools::available() {
            let open_inbox = shared.clone();
            return Services {
                open_async: Some(Box::new(move |request: ImportRequest| {
                    let _ = &open_inbox;
                    crate::otools::pick_open_request(&request);
                })),
                write: Some(Box::new(|name: &str, bytes: &[u8]| {
                    if let Err(e) = crate::otools::deliver(name, bytes) {
                        log::error!("写 {name} 失败：{e}");
                    }
                    Ok(())
                })),
                download: Some(Box::new(|name: &str, bytes: &[u8]| {
                    if let Err(e) = crate::otools::deliver(name, bytes) {
                        log::error!("保存 {name} 失败：{e}");
                    }
                    Ok(())
                })),
                inbox: Some(shared),
                ..Services::default()
            };
        }
        Services {
            write: Some(Box::new(|name: &str, bytes: &[u8]| download(name, bytes))),
            download: Some(Box::new(|name: &str, bytes: &[u8]| {
                if let Err(e) = download(name, bytes) {
                    log::error!("download of {name} failed: {e}");
                }
                Ok(())
            })),
            inbox: Some(inbox),
            ..Services::default()
        }
    }

    /// 不在 OTools 里时的兜底：浏览器下载（这段改自上游 `apps/designcraft-web` 的同名函数）。
    fn download(path: &str, bytes: &[u8]) -> Result<(), String> {
        let js = |e: wasm_bindgen::JsValue| format!("{e:?}");
        let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "designcraft".into());
        let window = web_sys::window().ok_or("no window")?;
        let document = window.document().ok_or("no document")?;
        let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes));
        let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &web_sys::BlobPropertyBag::new()).map_err(js)?;
        let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(js)?;
        let a: web_sys::HtmlAnchorElement = document.create_element("a").map_err(js)?.dyn_into().map_err(|_| "not an anchor")?;
        a.set_href(&url);
        a.set_download(&name);
        let body = document.body().ok_or("no body")?;
        body.append_child(&a).map_err(js)?;
        a.click();
        a.remove();
        Ok(())
    }

    pub fn start() {
        eframe::WebLogger::init(log::LevelFilter::Info).ok();
        let query = query();
        wasm_bindgen_futures::spawn_local(async move {
            let Some(document) = web_sys::window().and_then(|w| w.document()) else { return };
            let Some(canvas) = document.get_element_by_id(CANVAS_ID).and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok()) else {
                log::error!("missing <canvas id=\"{CANVAS_ID}\">");
                return;
            };
            let mut options = eframe::WebOptions::default();
            if has_flag(&query, "webgl")
                && let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup
            {
                create.instance_descriptor.backends = eframe::wgpu::Backends::GL;
            }
            let result = eframe::WebRunner::new()
                .start(
                    canvas,
                    options,
                    Box::new(move |cc| {
                        let inbox: Inbox = Inbox::default();
                        let mut app = DesignApp::new(Session::new(), services(inbox.clone()));
                        // wasm 里没有系统字体（上游字体加载在 wasm 直接跳过），内嵌一份
                        // CJK + 阿拉伯 fallback，否则中文/日文/阿拉伯文界面全是方框。
                        designcraft_ui_egui::theme::set_extra_fallback_fonts(vec![
                            ("otools-cjk".into(), std::sync::Arc::new(eframe::egui::FontData::from_static(include_bytes!("../assets/fonts/otools-cjk-subset.ttf")))),
                            ("otools-arabic".into(), std::sync::Arc::new(eframe::egui::FontData::from_static(include_bytes!("../assets/fonts/otools-arabic-subset.ttf")))),
                        ]);
                        // 第一次打开跟随 OTools 的界面主题（插件 webview 的
                        // prefers-color-scheme 不一定等于宿主主题）。
                        if let Some(brightness) = Brightness::parse(&crate::otools::theme()) {
                            app.ui.brightness = brightness;
                            app.restyle = true;
                        }
                        app.install_framework(&cc.egui_ctx);
                        if has_flag(&query, "sample") {
                            let _ = app.run("file.newSample", serde_json::json!({}));
                        }
                        crate::otools::install(inbox.clone(), cc.egui_ctx.clone());
                        Ok(Box::new(WebShell { app, inbox }))
                    }),
                )
                .await;
            // 监听宿主语言切换（OTools 注入的 `otools-locale-changed` 事件）。
            install_locale_listener();
            // 系统字体桥：取宿主的字体目录（异步），之后字体菜单能列出系统字体。
            crate::fontbridge::fetch_catalog();
            if let Some(el) = document.get_element_by_id(LOADING_ID) {
                match result {
                    Ok(()) => el.remove(),
                    Err(e) => el.set_inner_html(&format!("<p>DesignCraft 启动失败：{e:?}</p><p>需要支持 WebGPU 或 WebGL2 的浏览器。</p>")),
                }
            }
        });
    }

    /// 监听宿主语言切换（OTools 注入的 `otools-locale-changed` 事件），置位标志并请求重绘；
    /// 真正把 host locale 写进 `app.ui.language` 发生在下一帧 `WebShell::logic`。
    fn install_locale_listener() {
        let Some(window) = web_sys::window() else { return };
        let closure = Closure::wrap(Box::new(|| {
            NEEDS_LANG_SYNC.with(|f| f.set(true));
            if let Some(ctx) = APP_CTX.with(|c| c.borrow().clone()) {
                ctx.request_repaint();
            }
        }) as Box<dyn FnMut()>);
        let _ = window.add_event_listener_with_callback(
            "otools-locale-changed",
            closure.as_ref().unchecked_ref::<js_sys::Function>(),
        );
        // 宿主投递了文件：同一份「置位 + 请求重绘」逻辑，让下一帧的 logic 去取件。
        let _ = window.add_event_listener_with_callback(
            "otools-open-files-arrived",
            closure.as_ref().unchecked_ref::<js_sys::Function>(),
        );
        closure.forget();
    }

    /// 把宿主的 BCP 47 locale 映射到 DesignCraft 的界面语言代码。
    /// DesignCraft 支持：`de` / `fr` / `es` / `ja` / `zh` / `ar` / `pt-br` / `it` / `uk` / `en`（默认）。
    fn host_lang_code(host: &str) -> String {
        let h = host.to_ascii_lowercase();
        let primary = h.split(['-', '_']).next().unwrap_or_default().to_ascii_lowercase();
        match primary.as_str() {
            "de" => "de",
            "fr" => "fr",
            "es" => "es",
            "ja" => "ja",
            "it" => "it",
            "uk" => "uk",
            "ar" => "ar",
            "pt" => "pt-br",
            "zh" => "zh",
            _ => "en",
        }
        .to_string()
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {
    web::start();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("otools-designcraft 只在浏览器里运行：在 shell/ 目录用 `trunk build --release` 构建");
}
