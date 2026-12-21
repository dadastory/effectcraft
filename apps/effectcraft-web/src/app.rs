//! The app: startup (storage, session restore, hooks), the eframe app and the page glue.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use effectcraft_engine::Session;

use crate::{api, audio, files, worker};
use effectcraft_ui_egui::EffectcraftApp;
use serde_json::json;
use wasm_bindgen::prelude::*;

#[wasm_bindgen(module = "/js/host.js")]
extern "C" {
    #[wasm_bindgen(js_name = showDeviceLost)]
    fn show_device_lost(message: &str);
    #[wasm_bindgen(js_name = disposeHost)]
    fn dispose_host();
    #[wasm_bindgen(js_name = installCanvasShortcuts)]
    fn install_canvas_shortcuts(canvas: &web_sys::HtmlCanvasElement);
}

/// Work for the UI thread with access to the app (posted by async tasks: picked files…).
type Action = Box<dyn FnOnce(&mut EffectcraftApp)>;

static WORKER: AtomicBool = AtomicBool::new(false);

/// Running inside a Web Worker (no page, no downloads).
pub fn is_worker() -> bool {
    WORKER.load(Ordering::Relaxed)
}

pub(crate) fn set_worker() {
    WORKER.store(true, Ordering::Relaxed);
}

/// Resolve worklets and job workers relative to the pinned editor module.
pub fn page_url(rel: &str) -> String {
    let href = BASE.with_borrow(Clone::clone);
    web_sys::Url::new_with_base(if rel.is_empty() { "./" } else { rel }, &href).map(|u| u.href()).unwrap_or_else(|_| rel.to_string())
}

thread_local! {
    static RUNNER: eframe::WebRunner = eframe::WebRunner::new();
    static MOUNTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static BASE: RefCell<String> = const { RefCell::new(String::new()) };
    static ACTIONS: RefCell<Vec<Action>> = const { RefCell::new(Vec::new()) };
    static CTX: RefCell<Option<egui::Context>> = const { RefCell::new(None) };
}

/// Run `f` on the UI thread at the next frame.
pub fn post(f: impl FnOnce(&mut EffectcraftApp) + 'static) {
    ACTIONS.with(|a| a.borrow_mut().push(Box::new(f)));
    repaint();
}

/// Ask for a UI frame.
pub fn repaint() {
    CTX.with(|c| {
        if let Some(c) = c.borrow().as_ref() {
            c.request_repaint();
        }
    });
}

/// Open a project or import media from table paths (picked or dropped files).
pub(crate) fn open_or_import(app: &mut EffectcraftApp, paths: Vec<String>) {
    let (projects, media): (Vec<String>, Vec<String>) = paths.into_iter().partition(|p| p.to_ascii_lowercase().ends_with(".ecproj"));
    if let Some(p) = projects.last()
        && let Err(e) = app.session.execute("file.open", json!({"path": p}))
    {
        app.ui.status = e.to_string();
    }
    if !media.is_empty() {
        match app.session.execute("file.import", json!({"paths": media})) {
            Ok(r) => {
                if let Some(errs) = r["errors"].as_array().filter(|e| !e.is_empty()) {
                    app.ui.status = errs.iter().filter_map(|e| e.as_str()).collect::<Vec<_>>().join("; ");
                }
            }
            Err(e) => app.ui.status = e.to_string(),
        }
    }
}

/// The eframe app: the shared EffectCraft UI plus the browser host's per-frame duties.
pub struct WebApp {
    pub app: EffectcraftApp,
}

impl eframe::App for WebApp {
    /// Take dropped files out of `raw_input` before eframe can replay them on a hidden tab, read them asynchronously
    /// through `open_or_import`, then run the shared app's input hook.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some((percent, dark)) = ctx.data_mut(|data| data.remove_temp::<(u16, bool)>(egui::Id::unique("page-appearance"))) {
            self.app.session.prefs.appearance.ui_scale = u32::from(percent);
            self.app.session.prefs.appearance.appearance_mode = if dark { "dark" } else { "light" }.into();
            self.app.apply_prefs(ctx);
        }
        // Files dropped on the page are input: read them here, where the browser's drop event is
        // still the current pass's, not from a later (possibly logic-only) tick.
        //
        // The list is *taken* out of the raw input: a hidden tab runs `logic` and eframe appends
        // the same prepared raw input back for the next pass, so leaving the files there would
        // import them again on every hidden logic tick.
        let dropped_files = std::mem::take(&mut raw_input.dropped_files);
        let dropped: Vec<web_sys::File> = dropped_files.iter().filter_map(|f| f.web_file().cloned()).collect();
        if !dropped.is_empty() {
            files::read_files(dropped, |paths| post(move |app| open_or_import(app, paths)));
        }
        self.app.raw_input_hook(ctx, raw_input);
    }

    /// The browser host's logic tick: run queued UI actions, tick the shared app, poll API replies, flush Render
    /// Queue downloads, persist the session snapshot when enabled, publish GPU/frame-worker/disk-cache info, close
    /// the IME pass and run the root window's close path.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let actions = ACTIONS.with(|a| std::mem::take(&mut *a.borrow_mut()));
        for f in actions {
            f(&mut self.app);
        }
        self.app.tick(ctx, frame);
        // Undo/Redo (or a sibling edit) may need the prior accepted revision of a path whose
        // reload replaced it before the edit committed; swap it back before anything renders.
        files::reconcile_accepted(&self.app.session.project);
        api::poll_replies();
        // Render Queue outputs written this frame (here or by a worker) → downloads.
        files::flush_downloads();
        api::set_info("gpu", json!({"compositor": self.app.gpu_adapter(), "viewerOnGpu": self.app.viewer_on_gpu()}));
        self.app.finish_ime_logic(ctx);
        self.app.close_path(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.app.ui(ui, frame);
        // Render parts to download or retry, over the app.
        files::downloads_window(ui.ctx());
    }
}

/// One in-memory session. No URL launch options, disk cache or prior document.
pub fn session() -> Session {
    let pool = Arc::new(effectcraft_media::MediaPool::new());
    files::note_pool(&pool);
    Session {
        services: Arc::new(files::WebServices),
        footage: pool.clone(),
        importer: Some(Arc::new(files::WebImporter { pool })),
        expr: Some(Arc::new(effectcraft_expr::Expressions)),
        expr_check: Some(effectcraft_expr::check_syntax),
        script: Some(effectcraft_host::script::runner),
        exporter: Some(Arc::new(worker::WebExporter)),
        offload: Some(Arc::new(worker::WorkerOffload)),
        ..Default::default()
    }
}

/// Browser file pickers in place of the desktop's file dialogs.
fn install_hooks(app: &mut EffectcraftApp) {
    app.hooks.pick_files = Some(Box::new(|exts: &[&str]| {
        let accept = exts.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(",");
        if let Err(e) = files::pick(&accept, true, |paths| post(move |app| open_or_import(app, paths))) {
            log::warn!("file picker: {e:?}");
        }
        // the import happens when the browser hands over the files
        Vec::new()
    }));
    app.hooks.pick_open_project = Some(Box::new(|| {
        if let Err(e) = files::pick(".ecproj", false, |paths| post(move |app| open_or_import(app, paths))) {
            log::warn!("file picker: {e:?}");
        }
        None
    }));
    // Saving downloads the file: the chosen name is all a "save dialog" needs. A project (Save As,
    // Save a Copy) asks for the name, starting from the open project's (#2788): without asking,
    // Save As would replace the open project's file; Cancel cancels. A name that is already in
    // browser storage asks before replacing it, as the desktop's save dialogs do.
    app.hooks.pick_save = Some(Box::new(|name: &str| {
        let name = if name.is_empty() { "Untitled Project.ecproj" } else { name };
        if !std::path::Path::new(name).extension().is_some_and(|e| e.eq_ignore_ascii_case("ecproj") || e.eq_ignore_ascii_case("ecprojx")) {
            return Some(files::path_for(name));
        }
        let window = web_sys::window()?;
        let typed = window.prompt_with_message_and_default("Save project as:", name).ok().flatten();
        let typed = crate::store::typed_save_name(name, typed)?;
        let path = files::path_for(&typed);
        if files::get(&path).is_some() && !window.confirm_with_message(&format!("{typed} already exists. Replace it?")).unwrap_or(false) {
            return None;
        }
        Some(path)
    }));
    app.hooks.audio_device = Some(Box::new(audio::open));
    app.hooks.audio_devices = Some(Box::new(|| vec!["Browser default output".into()]));
}

pub(crate) fn session_id() -> u64 {
    GENERATION.get()
}
pub(crate) fn running() -> bool {
    ACTIVE.get() && !MOUNTING.get()
}

#[wasm_bindgen]
pub fn destroy() {
    ACTIVE.set(false);
    if MOUNTING.get() {
        return;
    }
    GENERATION.set(GENERATION.get().wrapping_add(1));
    dispose_host();
    RUNNER.with(eframe::WebRunner::destroy);
    api::disconnect();
    worker::disconnect();
    ACTIONS.take();
    CTX.take();
    BASE.take();
    files::reset();
}

#[wasm_bindgen]
pub async fn start(canvas_id: String, asset_base: String) -> Result<(), JsValue> {
    if MOUNTING.get() || ACTIVE.get() {
        return Err("already running".into());
    }
    MOUNTING.set(true);
    ACTIVE.set(true);
    let result = mount(canvas_id, asset_base).await;
    MOUNTING.set(false);
    if !ACTIVE.get() || result.is_err() {
        destroy();
        result?;
        return Err("mount cancelled".into());
    }
    Ok(())
}

async fn mount(canvas_id: String, asset_base: String) -> Result<(), JsValue> {
    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    let navigator = web_sys::window().map(|w| w.navigator());
    let browser = navigator.iter().flat_map(|n| n.languages().iter().filter_map(|v| v.as_string()).collect::<Vec<_>>());
    effectcraft_ui_egui::i18n::set_system_locales(None, browser.collect());
    let doc = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
    let canvas: web_sys::HtmlCanvasElement = doc.get_element_by_id(&canvas_id).ok_or("no canvas")?.dyn_into()?;
    if canvas.get_attribute("data-host").as_deref() != Some("page") {
        return Err("page canvas required".into());
    }
    let base = web_sys::Url::new_with_base("./", &asset_base)?;
    if base.origin() != doc.location().ok_or("no location")?.origin()? {
        return Err("foreign worker".into());
    }
    BASE.set(base.href());
    install_canvas_shortcuts(&canvas);
    audio::install_unlock();
    let id = session_id();
    let runner = RUNNER.with(Clone::clone);
    runner
        .start(
            canvas.clone(),
            eframe::WebOptions::default(),
            Box::new(move |cc| {
                if !ACTIVE.get() {
                    return Err("mount cancelled".into());
                }
                effectcraft_ui_egui::framework::install_headless(&cc.egui_ctx);
                EffectcraftApp::install_ime_reset_hooks(&cc.egui_ctx);
                CTX.with(|c| *c.borrow_mut() = Some(cc.egui_ctx.clone()));
                // The page owns this shared presentation device; worker devices retain their
                // separate owned-device handlers. No browser error-scope future is blocked on.
                let gpu_failures = effectcraft_ui_egui::gpu_failure::GpuFailureBridge::new(&cc.egui_ctx);
                if let Some(rs) = &cc.wgpu_render_state {
                    let errors = gpu_failures.clone();
                    rs.device.on_uncaptured_error(Arc::new(move |error| {
                        let message = format!("uncaptured GPU error: {error}");
                        if errors.report(&message, false) {
                            log::error!("{message}");
                        }
                    }));
                    let lost = gpu_failures.clone();
                    rs.device.set_device_lost_callback(move |reason, message| {
                        if session_id() != id || !ACTIVE.get() {
                            return;
                        }
                        let message = format!("GPU device lost ({reason:?}): {message}");
                        lost.report(&message, true);
                        show_device_lost(&message);
                    });
                }
                let session = session();
                api::set_info("storage", json!({"backend": "memory"}));
                api::set_info("restored", json!(false));
                files::note_picture_paths(&session.project);
                files::reconcile_accepted(&session.project);
                let mut app = EffectcraftApp::new(session);
                app.set_gpu_failure_bridge(gpu_failures);
                app.ui.start_screen = false;
                install_hooks(&mut app);
                app.frames.set_virtual_id(Arc::new(files::source_identity));
                let (tx, rx) = std::sync::mpsc::channel();
                api::set_sender(tx);
                app = app.with_control(rx);
                let backend = cc.wgpu_render_state.as_ref().map(|rs| format!("{:?}", rs.adapter.get_info().backend));
                api::set_info("backend", json!(backend));
                Ok(Box::new(WebApp { app }))
            }),
        )
        .await?;
    if !canvas.is_connected() {
        return Err("mount cancelled".into());
    }
    Ok(())
}

/// Hand changes to the native input pass without borrowing an active frame.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = setAppearance)]
pub fn set_appearance(percent: u16, dark: bool) {
    if !(100..=125).contains(&percent) {
        return;
    }
    CTX.with_borrow(|slot| {
        if let Some(ctx) = slot {
            ctx.data_mut(|data| data.insert_temp(eframe::egui::Id::unique("page-appearance"), (percent, dark)));
            ctx.request_repaint();
        }
    });
}
