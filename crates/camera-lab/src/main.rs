#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]
#[cfg(feature = "input-diagnostics")]
mod input_diagnostics;
use camera_lab::display_recipe::Recipe;
use camera_lab::{
    Frame,
    controls::{Mode, Settings},
    session::{Request, Source, Worker},
};
use eframe::egui;
use kohdalab_control_protocol::{
    is_common, prepare as prepare_common, response as common_response,
};
use nusb::MaybeFuture;
mod control_gui;
mod image_view;
mod natural_ui;
mod parity_ui;
mod preferences;
#[cfg(windows)]
mod recovery;
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, SyncSender},
    time::Duration,
};
#[cfg(test)]
mod control_gui_tests;
#[cfg(all(test, windows))]
mod gui_continuous_tests;
#[cfg(test)]
mod integrated_ux_tests;
#[cfg(test)]
mod parity_tests;
#[derive(Clone, Copy)]
enum SaveOrigin {
    Window,
    External,
}

struct App {
    #[cfg(windows)]
    recovery: recovery::Recovery,
    preferences_path: Option<PathBuf>,
    saved_preferences: preferences::Preferences,
    preferences_checked: std::time::Instant,
    save_folder: Option<PathBuf>,
    save_sequence: u64,
    view: image_view::View,
    fake_only: bool,
    fake_until: Option<std::time::Instant>,
    devices: Vec<nusb::DeviceInfo>,
    selected: Option<usize>,
    picker_simulation: bool,
    other_devices: Vec<nusb::DeviceInfo>,
    picker: bool,
    viewport_picker: bool,
    live_size: egui::Vec2,
    matching_revision: Option<u64>,
    displayed_revision: Option<u64>,
    scan_error: Option<String>,
    outcome_fault: Option<String>,
    connection_fault: bool,
    tab: usize,
    recipe: Recipe,
    displayed_recipe: Recipe,
    full_recipe: Recipe,
    display_size: Option<[usize; 2]>,
    cursor: String,
    viewport_rect: egui::Rect,
    estimate_rx: Option<Receiver<Result<Recipe, String>>>,
    estimate_base: Option<Recipe>,
    status: String,
    terminal_preview_failure: Option<String>,
    worker: Worker,
    session: camera_lab::session::Snapshot,
    revision: u64,
    source: Option<Source>,
    settings: Settings,
    intent: camera_lab::startup::Intent,
    requested_intent: camera_lab::startup::Intent,
    product: camera_lab::product::Controller,
    full_destination: Option<(PathBuf, SaveOrigin)>,
    save_result: String,
    export_full: bool,
    control_error: Option<String>,
    frame: Option<Frame>,
    frame_received: Option<camera_lab::progress::FrameTiming>,
    texture: Option<egui::TextureHandle>,
    preview: Option<camera_lab::preview_pipeline::Pipeline>,
    preview_generation: Option<camera_lab::preview_pipeline::Generation>,
    gui_submits: u64,
    measurement: camera_lab::measurement::Live,
    paused: bool,
    tx: SyncSender<(Frame, PathBuf, Recipe)>,
    rx: Receiver<Result<String, String>>,
    busy: bool,
    closing: bool,
    close_started: Option<std::time::Instant>,
    scan_rx: Option<Receiver<Result<Vec<nusb::DeviceInfo>, String>>>,
    control_api: Option<camera_lab::control_api::Server>,
    /// Common-protocol lease and receipts; actions still use the GUI paths.
    external: camera_lab::external_control::Controller,
    /// Last acquisition owner kind, kept for cleanup evidence after Stop.
    last_source: Option<camera_lab::external_control::SourceKind>,
}
impl App {
    #[expect(
        dead_code,
        reason = "retained constructor; main uses new_with_worker with its own Worker"
    )]
    fn new(ctx: &egui::Context) -> Self {
        Self::new_with_worker(ctx, Worker::new())
    }
    fn new_with_worker(ctx: &egui::Context, worker: Worker) -> Self {
        let mut app =
            Self::with_recipe_exporter_worker(ctx, camera_lab::image_export::save_recipe, worker);
        if std::env::args().nth(1).as_deref() == Some("--continuous-fake-gui") {
            app.fake_only = true;
            app.picker = false;
            // Physical transport is refused in this window; preselect the only
            // permitted picker source, as the input-diagnostics build does.
            app.picker_simulation = true;
            app.fake_until = Some(std::time::Instant::now() + Duration::from_secs(65));
            #[cfg(windows)]
            if let Some(root) = std::env::args()
                .nth(2)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
            {
                app.settings.mode = Mode::Full;
                app.request(Some(Source::Fixture {
                    root,
                    fault: camera_lab::continuous_session::Fixture::FullFrames,
                }));
            } else {
                app.status = "SIMULATION requires an absolute private fake root".into();
            }
            #[cfg(not(windows))]
            {
                app.status = "Unsupported continuous fixture transport: Windows required".into();
            }
            return app;
        }
        #[cfg(feature = "input-diagnostics")]
        {
            // Diagnostic builds cannot select or open physical hardware.
            app.fake_only = true;
            app.picker_simulation = true;
            app.fake_until = Some(std::time::Instant::now() + Duration::from_secs(180));
            return app;
        }
        #[cfg(not(feature = "input-diagnostics"))]
        {
            app.preferences_path = preferences::Preferences::path();
            if let Some(path) = &app.preferences_path {
                let creation_error = preferences::Preferences::ensure_default(path).err();
                match preferences::Preferences::load(path) {
                    Ok(p)=>{ app.restore_preferences(p); if let Some(error)=creation_error { app.status=format!("Default settings could not be created: {error}"); } },
                    Err(error)=>app.status=creation_error.map_or_else(||format!("Saved settings could not be loaded: {error}"),|create|format!("Default settings could not be created: {create}; saved settings could not be loaded: {error}")),
                }
            }
            app.scan();
        }
        #[cfg(not(feature = "input-diagnostics"))]
        app
    }
    #[cfg(test)]
    fn without_scan(ctx: &egui::Context) -> Self {
        Self::with_recipe_exporter_worker(ctx, camera_lab::image_export::save_recipe, Worker::new())
    }
    #[cfg(test)]
    fn with_exporter(
        ctx: &egui::Context,
        export: impl Fn(&Frame, &std::path::Path) -> Result<(), String> + Send + 'static,
    ) -> Self {
        Self::with_exporter_worker(ctx, export, Worker::new())
    }
    #[cfg(test)]
    fn with_exporter_worker(
        ctx: &egui::Context,
        export: impl Fn(&Frame, &std::path::Path) -> Result<(), String> + Send + 'static,
        worker: Worker,
    ) -> Self {
        Self::with_recipe_exporter_worker(ctx, move |f, p, _| export(f, p), worker)
    }
    fn with_recipe_exporter_worker(
        ctx: &egui::Context,
        export: impl Fn(&Frame, &std::path::Path, Recipe) -> Result<(), String> + Send + 'static,
        worker: Worker,
    ) -> Self {
        parity_ui::force_dark(ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
        let wake = ctx.clone();
        worker.set_wake(move || wake.request_repaint());
        let repaint = ctx.clone();
        let preview =
            camera_lab::preview_pipeline::Pipeline::new(move || repaint.request_repaint());
        let preview_error = preview.as_ref().err().cloned();
        let (tx, rx) = mpsc::sync_channel::<(Frame, PathBuf, Recipe)>(1);
        let (rt, rr) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            while let Ok((f, p, recipe)) = rx.recv() {
                if rt
                    .send(export(&f, &p, recipe).map(|_| {
                        format!(
                            "Saved image and original RAW/metadata sidecars: {}",
                            p.display()
                        )
                    }))
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            preferences_path: None,
            saved_preferences: Default::default(),
            preferences_checked: std::time::Instant::now(),
            save_folder: None,
            save_sequence: 1,
            view: Default::default(),
            #[cfg(windows)]
            recovery: Default::default(),
            fake_only: false,
            fake_until: None,
            devices: vec![],
            selected: None,
            picker_simulation: false,
            other_devices: vec![],
            picker: true,
            viewport_picker: true,
            live_size: preferences::DEFAULT_LIVE_SIZE.into(),
            matching_revision: None,
            displayed_revision: None,
            scan_error: None,
            outcome_fault: None,
            connection_fault: false,
            tab: usize::MAX,
            recipe: Recipe::default(),
            displayed_recipe: Recipe::default(),
            full_recipe: Recipe::default(),
            display_size: None,
            cursor: String::new(),
            viewport_rect: egui::Rect::NOTHING,
            estimate_rx: None,
            estimate_base: None,
            terminal_preview_failure: preview_error.map(|e| {
                format!(
                    "{e}. Reopen the application to restore preview; automatic restart is disabled."
                )
            }),
            status: String::new(),
            worker,
            session: Default::default(),
            revision: 0,
            source: None,
            settings: Default::default(),
            intent: camera_lab::startup::Intent::Normal,
            requested_intent: camera_lab::startup::Intent::Normal,
            product: Default::default(),
            full_destination: None,
            save_result: String::new(),
            export_full: false,
            control_error: None,
            frame: None,
            frame_received: None,
            texture: None,
            preview: preview.ok(),
            preview_generation: None,
            gui_submits: 0,
            measurement: Default::default(),
            paused: false,
            tx,
            rx: rr,
            busy: false,
            closing: false,
            close_started: None,
            scan_rx: None,
            control_api: if std::env::args().any(|arg| arg == "--gui-api") {
                camera_lab::control_api::Server::start_with_wake(None, {
                    let wake = ctx.clone();
                    move || wake.request_repaint()
                })
                .ok()
            } else {
                None
            },
            external: Default::default(),
            last_source: None,
        }
    }
    fn process_control_api(&mut self) {
        let requests: Vec<_> = self
            .control_api
            .as_ref()
            .map(|api| api.requests.try_iter().take(8).collect())
            .unwrap_or_default();
        for request in requests {
            let original = request.body.clone();
            // Expired requests are refused before dispatch: no action starts.
            let value = if request.deadline < std::time::Instant::now() {
                common_response(
                    &original,
                    serde_json::json!({"ok":false,"error_code":"timeout","error":"Request expired before execution; no new action started"}),
                )
            } else {
                match prepare_common(&original) {
                    Err(error) => error,
                    Ok(native) => {
                        let method = native
                            .get("_control_method")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        // Reads use this tick's Worker snapshot; mutations go
                        // through the same App actions as the window controls.
                        let result = self.control_dispatch(method, &native);
                        if is_common(&original) {
                            common_response(&original, result)
                        } else {
                            result
                        }
                    }
                }
            };
            let _ = request.reply.send(value);
        }
    }
    fn scan(&mut self) {
        if self.fake_only || self.scan_rx.is_some() {
            return;
        }
        self.scan_error = None;
        let (tx, rx) = mpsc::sync_channel(1);
        self.scan_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(
                nusb::list_devices()
                    .wait()
                    .map(|d| d.collect())
                    .map_err(|e| e.to_string()),
            );
        });
    }
    fn identity(d: &nusb::DeviceInfo) -> (String, Vec<u8>, u16, u16, Option<String>) {
        (
            d.bus_id().to_owned(),
            d.port_chain().to_vec(),
            d.vendor_id(),
            d.product_id(),
            d.serial_number().map(str::to_owned),
        )
    }
    fn request(&mut self, source: Option<Source>) {
        if source.is_none() {
            self.product.stop();
            self.full_destination = None;
        } else if self.product.busy() || self.closing {
            return;
        } else {
            self.product.start();
        }
        self.request_settings(source, self.settings, self.intent);
    }
    fn request_settings(
        &mut self,
        source: Option<Source>,
        settings: Settings,
        intent: camera_lab::startup::Intent,
    ) {
        if self.fake_only && matches!(source, Some(Source::Physical(_))) {
            self.control_error = Some("SIMULATION window cannot use physical transport".into());
            return;
        }
        match self.worker.request(source.clone().map(|source| Request {
            source,
            settings,
            startup_intent: intent,
        })) {
            Ok(id) => {
                if let Some(e) = self.control_error.take() {
                    self.outcome_fault = Some(e);
                }
                self.matching_revision = None;
                self.status.clear();
                if source.is_some() {
                    self.picker = false;
                    if !self.product.busy() {
                        if self.save_result.starts_with("Saved image")
                            || self.save_result.contains("cancelled")
                        {
                            self.save_result.clear();
                        }
                        if self.product.restore_result.starts_with("Original applied") {
                            self.product.restore_result.clear();
                            self.product.capture_result.clear();
                        }
                    }
                }
                self.requested_intent = intent;
                self.preview_generation =
                    source
                        .as_ref()
                        .map(|_| camera_lab::preview_pipeline::Generation {
                            revision: id,
                            settings,
                        });
                if let Some(preview) = &self.preview {
                    preview.set_generation(self.preview_generation);
                }
                self.revision = id;
                self.measurement.reset();
                #[cfg(windows)]
                if let Some(requested) = &source {
                    self.recovery.remember(requested);
                }
                self.source = source;
                self.control_error = None;
                self.paused = false;
                self.product.requested(id, std::time::Instant::now());
            }
            Err(e) => self.control_error = Some(e),
        }
    }
    fn restore_preferences(&mut self, p: preferences::Preferences) {
        self.settings = p.settings().expect("validated preferences");
        self.recipe = p.recipe;
        self.displayed_recipe = p.recipe;
        self.full_recipe = p.recipe;
        self.live_size = egui::vec2(p.live_size[0], p.live_size[1]);
        self.save_folder = p.folder.clone();
        self.save_sequence = p.next_sequence;
        self.saved_preferences = p;
        if let Some(preview) = &self.preview {
            preview.set_recipe(self.recipe);
        }
    }
    fn needs_periodic_updates(&self) -> bool {
        self.source.is_some()
            || self.session.active
            || self.busy
            || self.closing
            || self.scan_rx.is_some()
            || self.estimate_rx.is_some()
            || self.fake_until.is_some()
            // Lease expiry and receipts are evaluated even while idle.
            || self.external.needs_updates()
    }
    fn current_preferences(&self) -> preferences::Preferences {
        preferences::Preferences {
            application: preferences::APPLICATION.into(),
            version: preferences::SCHEMA_VERSION,
            mode: self.settings.mode.profile().id.into(),
            exposure: self.settings.exposure_rows,
            gain: self.settings.gain_eighths,
            recipe: self.recipe,
            live_size: [self.live_size.x, self.live_size.y],
            folder: self.save_folder.clone(),
            next_sequence: self.save_sequence,
        }
    }
    fn persist_preferences(&mut self, force: bool) {
        let Some(path) = self.preferences_path.clone() else {
            return;
        };
        if !force && self.preferences_checked.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.preferences_checked = std::time::Instant::now();
        let p = self.current_preferences();
        if p == self.saved_preferences {
            return;
        }
        match p.save(&path) {
            Ok(()) => self.saved_preferences = p,
            Err(_) => self.status = "Settings could not be saved. Check folder permissions.".into(),
        }
    }
    fn save_dialog(&self, full: bool) -> rfd::FileDialog {
        let p = self.current_preferences();
        let mut dialog = rfd::FileDialog::new()
            .set_title(if full { "Capture Full" } else { "Save image" })
            .add_filter("PNG", &["png"])
            .add_filter("TIFF", &["tiff", "tif"])
            .set_file_name(p.suggested_name(full));
        if let Some(folder) = self.save_folder.as_ref().filter(|p| p.is_dir()) {
            dialog = dialog.set_directory(folder);
        }
        dialog
    }
    fn reset_preferences(&mut self, ctx: &egui::Context) {
        self.settings = Settings::default();
        self.recipe = Recipe::default();
        self.live_size = preferences::DEFAULT_LIVE_SIZE.into();
        self.save_folder = None;
        self.save_sequence = 1;
        self.view = Default::default();
        self.intent = camera_lab::startup::Intent::Normal;
        if !self.picker {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(self.live_size));
        }
        self.status = "Defaults restored. Apply camera settings to update acquisition.".into();
    }
    fn capture(&mut self) {
        if self.busy || self.closing || self.product.busy() {
            return;
        }
        // Freeze both displayed RAW and displayed recipe before the modal dialog.
        let recipe = self.displayed_recipe;
        if let Some(f) = self.frame.clone()
            && let Some(p) = self.save_dialog(false).save_file()
        {
            self.capture_to(f, p, recipe, SaveOrigin::Window);
        } else {
            self.save_result = "Save cancelled".into();
        }
    }
    /// The step after the Capture image dialog, shared with `control.capture`.
    fn capture_to(&mut self, f: Frame, p: PathBuf, recipe: Recipe, origin: SaveOrigin) {
        self.export_full = false;
        self.save_with_recipe(f, p, recipe, origin);
    }
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "frozen-save entry point is exercised only by GUI tests"
        )
    )]
    fn save_frozen(&mut self, f: Frame, p: PathBuf) {
        if self.busy || self.closing {
            self.save_result = "Save unavailable while saving or closing".into();
            return;
        }
        self.export_full = false;
        self.save_with_recipe(f, p, self.displayed_recipe, SaveOrigin::Window);
    }
    fn save_with_recipe(&mut self, f: Frame, p: PathBuf, recipe: Recipe, origin: SaveOrigin) {
        if self.busy || self.closing {
            return;
        }
        let folder = p.parent().map(std::path::Path::to_path_buf);
        match self.tx.try_send((f, p, recipe)) {
            Ok(()) => {
                if let SaveOrigin::Window = origin {
                    self.save_folder = folder;
                    self.save_sequence = self.save_sequence.saturating_add(1);
                }
                self.busy = true;
                self.save_result = "Saving frozen RAW + software recipe…".into();
            }
            Err(e) => self.save_result = format!("Export queue error: {e}"),
        }
    }
    fn capture_full(&mut self) {
        if self.closing || self.busy || self.product.busy() || self.product.applied.is_none() {
            return;
        }
        self.full_recipe = self.recipe;
        let path = self.save_dialog(true).save_file();
        self.full_selection(path);
    }
    fn full_selection(&mut self, path: Option<PathBuf>) {
        if let Some(path) = path {
            self.begin_full(path);
        } else {
            self.save_result = "Full capture cancelled before acquisition change".into();
        }
    }
    fn begin_full(&mut self, path: PathBuf) {
        self.begin_full_with_origin(path, SaveOrigin::Window);
    }

    fn begin_full_with_origin(&mut self, path: PathBuf, origin: SaveOrigin) {
        if self.closing || self.busy {
            return;
        }
        self.full_recipe = self.recipe;
        let now = std::time::Instant::now();
        match self.product.begin(now) {
            Ok(full) => {
                self.export_full = true;
                if self.save_result.starts_with("Saved image")
                    || self.save_result.contains("cancelled")
                {
                    self.save_result.clear();
                }
                self.full_destination = Some((path, origin));
                if self
                    .product
                    .applied
                    .is_some_and(|a| a.settings != full.settings)
                {
                    self.request_settings(self.source.clone(), full.settings, full.intent);
                    if let Some(e) = self.control_error.clone() {
                        self.product.fail(&e);
                    }
                }
            }
            Err(e) => self.control_error = Some(e),
        }
    }
    #[cfg(test)]
    fn show_frame(&mut self, ctx: &egui::Context, f: Frame) {
        let (width, height, pixels) = match f.preview_rgb(1024) {
            Ok(p) => p,
            Err(e) => {
                self.status = e;
                return;
            }
        };
        let im = egui::ColorImage::from_rgb([width as usize, height as usize], &pixels);
        self.upload_frame(ctx, f, im, std::time::Instant::now());
    }
    fn upload_frame(
        &mut self,
        ctx: &egui::Context,
        f: Frame,
        im: egui::ColorImage,
        now: std::time::Instant,
    ) {
        self.display_size = Some(im.size);
        if let Some(t) = self.texture.as_mut() {
            t.set(im, egui::TextureOptions::LINEAR);
        } else {
            self.texture = Some(ctx.load_texture("preview", im, egui::TextureOptions::LINEAR));
        }
        self.frame_received = Some(camera_lab::progress::FrameTiming::received_at(&f, now));
        if self.source.is_some()
            && f.metadata
                .acquisition
                .as_ref()
                .is_some_and(|a| a.settings_generation == self.revision)
        {
            self.measurement.submit(&f, now);
        }
        self.frame = Some(f);
        self.gui_submits += 1;
    }
    fn logic_at(&mut self, ctx: &egui::Context, mut clock: impl FnMut() -> std::time::Instant) {
        let now = clock();
        if let Some(result) = self.scan_rx.as_ref().and_then(|r| match r.try_recv() {
            Ok(v) => Some(v),
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("Enumeration worker disconnected".into()))
            }
            Err(mpsc::TryRecvError::Empty) => None,
        }) {
            self.scan_rx = None;
            let identity = self
                .selected
                .and_then(|i| self.devices.get(i))
                .map(Self::identity);
            match result {
                Ok(devices) => {
                    let (supported, other) = devices.into_iter().partition(|d| {
                        camera_lab::device_catalog::usb_candidate(d.vendor_id(), d.product_id())
                            .is_some()
                    });
                    self.devices = supported;
                    self.other_devices = other;
                    self.selected = Self::refreshed_selection(
                        identity,
                        self.devices.iter().map(Self::identity),
                    );
                }
                Err(e) => {
                    self.selected = None;
                    self.scan_error = Some(format!("Could not refresh cameras. Try Refresh. {e}"));
                }
            }
        }
        match self.rx.try_recv() {
            Ok(r) => {
                self.busy = false;
                let saved = r.is_ok();
                self.save_result = r.unwrap_or_else(|e| format!("Save failed: {e}"));
                if !self.save_result.starts_with("Saved image") {
                    self.outcome_fault = Some(self.save_result.clone());
                }
                self.external_export_finished(saved);
            }
            Err(mpsc::TryRecvError::Disconnected) if self.busy => {
                self.busy = false;
                self.save_result = "Export worker disconnected; file completion unproved".into();
                self.outcome_fault = Some(self.save_result.clone());
                self.external_export_finished(false);
            }
            _ => {}
        }
        // Close has precedence over frame-driven automatic restoration.
        if (ctx.input(|i| i.viewport().close_requested())
            || self.fake_until.is_some_and(|t| now >= t))
            && !self.closing
        {
            self.closing = true;
            self.external
                .revoke(camera_lab::external_control::Revocation::Closing);
            self.product.stop();
            self.full_destination = None;
            self.preview_generation = None;
            if let Some(preview) = &self.preview {
                preview.close();
            }
            self.worker.close();
        }
        self.session = self.worker.snapshot();
        // Expire a silent lease before serving queued requests, conservatively.
        self.expire_external_lease(now);
        // Status reads this tick's snapshot without consuming its pending frame.
        self.process_control_api();
        if self.session.restart_disabled || self.session.state == camera_lab::session::State::Error
        {
            self.connection_fault = true;
            self.outcome_fault = Some(self.session.message.clone());
            self.product.fail(&self.session.message);
        }
        if self.product.tick(now) {
            self.request(None);
        }
        if let Some((id, f)) = self.session.frame.take()
            && id == self.revision
            && !self.closing
            && let Some(generation) = self.preview_generation
        {
            if f.validate().is_ok()
                && (f.metadata.simulated || self.session.applied_revision == Some(id))
            {
                self.matching_revision = Some(id);
                self.status.clear();
            }
            self.measurement.receive(&f, clock());
            let intent = self.requested_intent;
            if let Some(restore) = self
                .product
                .observe(&f, id, generation.settings, intent, now)
            {
                if let (Some((path, origin)), Some(held)) =
                    (self.full_destination.take(), self.product.held.clone())
                {
                    self.save_with_recipe(held, path, self.full_recipe, origin);
                }
                // An already-Full capture needs another sequence, not another owner.
                if generation.settings != restore.settings {
                    self.request_settings(self.source.clone(), restore.settings, restore.intent);
                    if let Some(e) = self.control_error.clone() {
                        self.product.fail(&e);
                    }
                }
            }
            if !self.paused
                && let Some(preview) = &self.preview
            {
                preview.submit(
                    camera_lab::preview_pipeline::Key {
                        generation,
                        sequence: f.metadata.sequence,
                    },
                    f,
                );
            }
        }
        if let Some(preview) = &self.preview
            && let Some(e) = preview.error()
        {
            if preview.terminal_failure() {
                self.terminal_preview_failure = Some(format!(
                    "{e}. Reopen the application to restore preview; automatic restart is disabled."
                ));
            } else {
                self.status = e;
            }
        }
        if self.closing {
            let started = self.close_started.get_or_insert(now);
            let deadline = now.saturating_duration_since(*started) >= Duration::from_secs(70);
            if deadline {
                self.status = "Close deadline: acquisition cleanup/export completion unproved; inspect evidence before retry".into();
            }
            if self.worker.closed() && !self.busy {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
        }
        // Receipts become terminal only from this tick's Worker/export evidence.
        self.evaluate_external_jobs();
        self.persist_preferences(self.closing);
        if self.needs_periodic_updates() {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if self.preferences_path.is_some()
            && self.current_preferences() != self.saved_preferences
        {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }
    fn draw(&mut self, root: &mut egui::Ui) {
        self.draw_at(root, std::time::Instant::now);
    }
    fn draw_at(&mut self, root: &mut egui::Ui, mut clock: impl FnMut() -> std::time::Instant) {
        let ctx = root.ctx().clone();
        #[cfg(feature = "input-diagnostics")]
        input_diagnostics::events(&ctx);
        if (!self.paused || self.recipe != self.displayed_recipe)
            && !self.closing
            && let Some(image) = self.preview.as_ref().and_then(|p| p.take())
        {
            let matches = if image.held {
                self.frame.as_ref().is_some_and(|f| {
                    f.metadata == image.raw.metadata
                        && std::sync::Arc::ptr_eq(&f.raw, &image.raw.raw)
                })
            } else {
                Some(image.key.generation) == self.preview_generation
            };
            if matches && image.recipe == self.recipe {
                if !image.held {
                    self.displayed_revision = Some(image.key.generation.revision);
                }
                self.displayed_recipe = image.recipe;
                self.upload_frame(&ctx, image.raw, image.image, clock());
            }
        }
        // Observe after upload: an entry timestamp precedes the submitted frame and
        // would falsely trip Rolling's genuine clock-regression guard each update.
        self.parity_ui(root, clock());
    }
    #[cfg(test)]
    fn render(&mut self, root: &mut egui::Ui) {
        let ctx = root.ctx().clone();
        self.logic_at(&ctx, std::time::Instant::now);
        self.draw(root);
    }
    #[cfg(test)]
    fn render_at(&mut self, root: &mut egui::Ui, mut clock: impl FnMut() -> std::time::Instant) {
        let ctx = root.ctx().clone();
        self.logic_at(&ctx, &mut clock);
        self.draw_at(root, clock);
    }
}
impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.logic_at(ctx, std::time::Instant::now);
    }
    fn ui(&mut self, root: &mut egui::Ui, _: &mut eframe::Frame) {
        self.draw(root);
    }
}
fn main() -> eframe::Result {
    // Explicit support command: enumeration only; no Worker, USB open or helper launch.
    if std::env::args().nth(1).as_deref() == Some("--startup-report") {
        let result = (|| -> Result<(), String> {
            let destination = std::env::args()
                .nth(2)
                .ok_or("Expected a new JSON output path")?;
            let devices = nusb::list_devices().wait().map_err(|e| e.to_string())?;
            let cameras:Vec<_>=devices.filter(|d|camera_lab::device_catalog::usb_candidate(d.vendor_id(),d.product_id()).is_some()).map(|d| {
                #[cfg(windows)] let driver=d.driver().map(str::to_owned);
                #[cfg(not(windows))] let driver:Option<String>=None;
                let usb_id=camera_lab::device_catalog::UsbId {vendor:d.vendor_id(),product:d.product_id()};
                serde_json::json!({"product":d.product_string(),"usb_id":usb_id.to_string(),"installed_driver":driver,
                    "driver_connection_error":camera_lab::driver_policy::connection_error(&d)})
            }).collect();
            let helper = std::env::current_exe()
                .map_err(|e| e.to_string())?
                .with_file_name("continuous-helper.exe");
            let report = serde_json::json!({"version":env!("CARGO_PKG_VERSION"),"platform":std::env::consts::OS,
                "driver_policy":"preserve-installed-driver/v1","vendor_sdk_backend_available":false,
                "helper_present":helper.is_file(),"cameras":cameras,"usb_opens":0,"helper_starts":0,"driver_changes":0});
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(destination)
                .map_err(|e| e.to_string())?;
            serde_json::to_writer_pretty(file, &report).map_err(|e| e.to_string())
        })();
        if let Err(e) = result {
            eprintln!("Startup report failed: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("--physical-adapter-test") {
        #[cfg(feature = "input-diagnostics")]
        {
            eprintln!("Physical adapter access is disabled in input diagnostic builds");
            std::process::exit(2);
        }
        #[cfg(not(feature = "input-diagnostics"))]
        if let Err(e) = physical_adapter_test() {
            eprintln!("Physical adapter test failed: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("--list-usb") {
        match nusb::list_devices().wait() {
            Ok(devices) => {
                for d in devices {
                    println!(
                        "{:04x}:{:04x} product={:?} serial={:?} id={:?}",
                        d.vendor_id(),
                        d.product_id(),
                        d.product_string(),
                        d.serial_number(),
                        d.id()
                    );
                }
            }
            Err(e) => {
                eprintln!("USB enumeration failed: {e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    let worker = Worker::new();
    let mut guardian = worker.guardian();
    #[cfg(windows)]
    let pending = std::sync::Arc::<std::sync::OnceLock<recovery::Review>>::default();
    #[cfg(windows)]
    let approval = pending.clone();
    // Safe Rust unwind contract: discard App/GUI state; never reuse it after
    // unwind. Only the separately owned Worker continues collection.
    // Abort, OOM and external kill cannot be caught.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        eframe::run_native(
            concat!(
                "Select a camera — KohdaLab Camera v",
                env!("CARGO_PKG_VERSION")
            ),
            eframe::NativeOptions {
                // Present ready camera frames without waiting for display refresh.
                // Repainting remains driven by readiness and the bounded status timer.
                vsync: false,
                viewport: egui::ViewportBuilder::default()
                    .with_icon(application_icon())
                    .with_inner_size([640., 480.])
                    .with_min_inner_size([520., 360.]),
                ..Default::default()
            },
            Box::new(move |cc| {
                let app = App::new_with_worker(&cc.egui_ctx, worker);
                #[cfg(windows)]
                let app = {
                    let mut app = app;
                    app.recovery.approved = approval;
                    app
                };
                Ok(Box::new(app))
            }),
        )
    }));
    if !matches!(&result, Ok(Ok(()))) {
        guardian.gui_failed();
    }
    let _final_state = guardian.wait(); // after teardown, never in painting or startup
    #[cfg(windows)]
    if matches!(&result, Ok(Ok(())))
        && let Some(review) = pending.get()
    {
        review.after_shutdown(&_final_state);
    }
    match result {
        Ok(result) => result,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn physical_adapter_test() -> Result<(), String> {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(80));
        eprintln!("Adapter test deadline; inspect child cleanup before further writes");
        std::process::exit(124);
    });
    let mode = std::env::args()
        .nth(2)
        .ok_or("Use --physical-adapter-test small|full|stop")?;
    if !matches!(mode.as_str(), "small" | "full" | "stop") {
        return Err("Unknown adapter test mode".into());
    }
    let devices: Vec<_> = nusb::list_devices()
        .wait()
        .map_err(|e| e.to_string())?
        .filter(|d| d.vendor_id() == 0x0547 && d.product_id() == 0x4d33 && d.port_chain() == [2, 1])
        .collect();
    if devices.len() != 1 {
        return Err("Expected unique explicitly tested physical port 2.1".into());
    }
    let mut adapter =
        camera_lab::physical_preview::PhysicalPreview::start(&devices[0], mode == "full")?;
    println!("session={}", adapter.directory.display());
    let mut exporter = None;
    let mut deliveries = 0u64;
    let mut stop_sent = false;
    loop {
        match adapter.poll() {
            Ok((frame, status)) => {
                if let Some(frame) = frame {
                    deliveries += 1;
                    if frame.metadata.simulated {
                        return Err("Unexpected simulation".into());
                    }
                    if exporter.is_none() {
                        let directory = adapter.directory.clone();
                        exporter = Some(std::thread::spawn(move || -> Result<(), String> {
                            for extension in ["png", "tiff"] {
                                let name = format!("physical.{extension}");
                                camera_lab::export(&frame, &directory.join(&name))?;
                                let bundle = directory.join(format!("{name}.capture"));
                                if image::open(bundle.join(&name))
                                    .map_err(|e| e.to_string())?
                                    .to_rgb8()
                                    .as_raw()
                                    != frame.legacy_display_rgb().as_ref()
                                {
                                    return Err("Physical RGB export mismatch".into());
                                }
                                if std::fs::read(bundle.join("raw.bin"))
                                    .map_err(|e| e.to_string())?
                                    != *frame.raw
                                {
                                    return Err("Original Bayer bytes mismatch".into());
                                }
                                let metadata: camera_lab::Metadata = serde_json::from_slice(
                                    &std::fs::read(bundle.join("metadata.json"))
                                        .map_err(|e| e.to_string())?,
                                )
                                .map_err(|e| e.to_string())?;
                                if metadata != frame.metadata {
                                    return Err("Metadata mismatch".into());
                                }
                            }
                            Ok(())
                        }));
                    }
                    if mode == "stop" && !stop_sent {
                        adapter.stop()?;
                        stop_sent = true;
                    }
                }
                if let Some(status) = status {
                    println!("{status}");
                    break;
                }
            }
            Err(error) if stop_sent => {
                if !camera_lab::physical::cleanup_receipt(&adapter.directory.join("capture")) {
                    return Err(error);
                }
                println!("Requested stop recovered with verified cleanup");
                break;
            }
            Err(error) => return Err(error),
        }
        std::thread::sleep(Duration::from_millis(33));
    }
    exporter
        .ok_or("No physical preview frames received")?
        .join()
        .map_err(|_| "Exporter panicked")??;
    println!(
        "preview_deliveries={deliveries}; physical RGB PNG/TIFF decode equality, original Bayer raw and metadata equality passed. Acquisition counts are in child metrics."
    );
    Ok(())
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;

// Use the same project artwork for native windows and the packaged executable.
fn application_icon() -> egui::IconData {
    let image = image::load_from_memory(include_bytes!("../assets/kohdalab-camera.png"))
        .expect("embedded application icon must be valid PNG")
        .into_rgba8();
    let (width, height) = image.dimensions();
    egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    }
}
