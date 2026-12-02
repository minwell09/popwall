use eframe::egui;
use popwall_core::autostart;
use popwall_core::config::{Config, QualityPreset, ScaleMode};
use popwall_core::gif_engine::{effective_delay, load_gif_preview, CompressedPreviewFrame};
use popwall_core::ipc::{send_command, DaemonCommand, DaemonResponse, DaemonStatus};
use popwall_core::library::{
    detect_media_kind, is_supported_media_path, LibraryEntry, MediaKind, WallpaperLibrary,
};
use popwall_core::session::SessionInfo;
use popwall_core::video_engine::extract_video_preview_frames;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const POP_TEAL: egui::Color32 = egui::Color32::from_rgb(72, 185, 199);
const POP_ORANGE: egui::Color32 = egui::Color32::from_rgb(250, 164, 26);

/// Low-RAM animated preview state: stores downscaled LZ4-compressed frames in RAM
/// and updates a single reusable GPU texture in place (cutting GUI RAM/VRAM by 10x–50x).
struct PreviewState {
    path: PathBuf,
    kind: MediaKind,
    texture: egui::TextureHandle,
    frames: Vec<CompressedPreviewFrame>,
    rgba_scratch: Vec<u8>,
    source_width: u32,
    source_height: u32,
    total_frames: usize,
    cache_bytes: usize,
    frame_idx: usize,
    next_tick: Instant,
}

struct PopWallApp {
    config: Config,
    library: Option<WallpaperLibrary>,
    entries: Vec<LibraryEntry>,
    selected_path: Option<PathBuf>,
    manual_path_input: String,
    preview: Option<PreviewState>,
    daemon_status: Option<DaemonStatus>,
    last_status_poll: Instant,
    autostart_enabled: bool,
    session: SessionInfo,
    notice: Option<(String, bool)>,
}

impl PopWallApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_pop_theme(&cc.egui_ctx);

        let config = Config::load().unwrap_or_default();
        let library = WallpaperLibrary::open_default().ok();
        let entries = library
            .as_ref()
            .and_then(|l| l.list().ok())
            .unwrap_or_default();
        let selected_path = config
            .current_wallpaper
            .clone()
            .or_else(|| entries.first().map(|e| e.path.clone()));

        let mut app = Self {
            config,
            library,
            entries,
            selected_path: selected_path.clone(),
            manual_path_input: String::new(),
            preview: None,
            daemon_status: None,
            last_status_poll: Instant::now() - Duration::from_secs(10),
            autostart_enabled: autostart::is_enabled(),
            session: SessionInfo::detect(),
            notice: None,
        };

        if let Some(path) = selected_path {
            if path.exists() {
                app.load_preview(&cc.egui_ctx, &path);
            }
        }
        app.refresh_daemon_status();
        app
    }

    fn set_notice(&mut self, msg: impl Into<String>, is_error: bool) {
        self.notice = Some((msg.into(), is_error));
    }

    fn refresh_library(&mut self) {
        if let Some(lib) = &self.library {
            if let Ok(list) = lib.list() {
                self.entries = list;
            }
        }
    }

    fn refresh_daemon_status(&mut self) {
        self.last_status_poll = Instant::now();
        match send_command(&DaemonCommand::Status) {
            Ok(DaemonResponse::Status { status }) => {
                self.daemon_status = Some(status);
            }
            _ => {
                self.daemon_status = None;
            }
        }
    }

    fn load_preview(&mut self, ctx: &egui::Context, path: &Path) {
        match detect_media_kind(path) {
            Some(MediaKind::Gif) => match load_gif_preview(path, 640, 120) {
                Ok((orig_w, orig_h, total_frames, frames)) => {
                    let mut rgba_scratch = Vec::new();
                    if let Some(first) = frames.first() {
                        if first.decompress_into(&mut rgba_scratch).is_ok() {
                            let img = egui::ColorImage::from_rgba_unmultiplied(
                                [first.width as usize, first.height as usize],
                                &rgba_scratch,
                            );
                            let texture = ctx.load_texture(
                                "popwall-live-preview",
                                img,
                                egui::TextureOptions::LINEAR,
                            );
                            let cache_bytes = frames.iter().map(|f| f.compressed_bytes()).sum();
                            self.preview = Some(PreviewState {
                                path: path.to_path_buf(),
                                kind: MediaKind::Gif,
                                texture,
                                frames,
                                rgba_scratch,
                                source_width: orig_w,
                                source_height: orig_h,
                                total_frames,
                                cache_bytes,
                                frame_idx: 0,
                                next_tick: Instant::now(),
                            });
                            return;
                        }
                    }
                    self.preview = None;
                    self.set_notice("Could not decode first GIF preview frame.", true);
                }
                Err(err) => {
                    self.preview = None;
                    self.set_notice(format!("Could not decode GIF: {err}"), true);
                }
            },
            Some(MediaKind::Video) => match extract_video_preview_frames(path, 540, 18) {
                Ok((w, h, frames)) => {
                    let mut rgba_scratch = Vec::new();
                    if let Some(first) = frames.first() {
                        if first.decompress_into(&mut rgba_scratch).is_ok() {
                            let img = egui::ColorImage::from_rgba_unmultiplied(
                                [first.width as usize, first.height as usize],
                                &rgba_scratch,
                            );
                            let texture = ctx.load_texture(
                                "popwall-live-preview",
                                img,
                                egui::TextureOptions::LINEAR,
                            );
                            let cache_bytes = frames.iter().map(|f| f.compressed_bytes()).sum();
                            let total_frames = frames.len();
                            self.preview = Some(PreviewState {
                                path: path.to_path_buf(),
                                kind: MediaKind::Video,
                                texture,
                                frames,
                                rgba_scratch,
                                source_width: w,
                                source_height: h,
                                total_frames,
                                cache_bytes,
                                frame_idx: 0,
                                next_tick: Instant::now(),
                            });
                            return;
                        }
                    }
                    self.preview = None;
                    self.set_notice("Could not decode video preview frame.", true);
                }
                Err(err) => {
                    self.preview = None;
                    self.set_notice(format!("Video preview unavailable: {err}"), true);
                }
            },
            None => {
                self.preview = None;
                self.set_notice("Unsupported media file format.", true);
            }
        }
    }

    fn import_media_path(&mut self, ctx: &egui::Context, path: &Path) {
        if !is_supported_media_path(path) {
            self.set_notice(
                "Please select a .gif, .mp4, .webm, .mkv, .mov, .m4v, .avi, or .ogv file.",
                true,
            );
            return;
        }
        if let Some(lib) = &self.library {
            match lib.import(path) {
                Ok(entry) => {
                    self.refresh_library();
                    self.selected_path = Some(entry.path.clone());
                    self.load_preview(ctx, &entry.path);
                    self.set_notice(format!("Imported '{}'", entry.name), false);
                }
                Err(err) => {
                    self.set_notice(format!("Import failed: {err}"), true);
                }
            }
        }
    }

    fn pick_file_with_zenity(&mut self, ctx: &egui::Context) {
        let output = Command::new("zenity")
            .args([
                "--file-selection",
                "--title=Select a GIF or Video Wallpaper",
                "--file-filter=Live Wallpapers (*.gif, *.mp4, *.webm, *.mkv, *.mov, *.m4v, *.avi, *.ogv) | *.gif *.GIF *.mp4 *.MP4 *.webm *.WEBM *.mkv *.MKV *.mov *.MOV *.m4v *.M4V *.avi *.AVI *.ogv *.OGV",
            ])
            .output();

        match output {
            Ok(out) if out.status.success() => {
                let path_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !path_str.is_empty() {
                    self.import_media_path(ctx, Path::new(&path_str));
                }
            }
            Ok(_) => {
                // User cancelled dialog
            }
            Err(_) => {
                self.set_notice(
                    "File dialog (zenity) not available. Drag & drop a .gif/.mp4/.webm onto the window or paste a path below.",
                    true,
                );
            }
        }
    }

    fn ensure_daemon_started(&mut self) -> bool {
        if send_command(&DaemonCommand::Status).is_ok() {
            return true;
        }
        let daemon_bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("popwall-daemon")))
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from("popwall-daemon"));

        match Command::new(&daemon_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => {
                for _ in 0..20 {
                    thread::sleep(Duration::from_millis(100));
                    if send_command(&DaemonCommand::Status).is_ok() {
                        return true;
                    }
                }
                self.set_notice("popwall-daemon started but did not respond in time.", true);
                false
            }
            Err(err) => {
                self.set_notice(
                    format!("Failed to launch popwall-daemon ({err}). Make sure it is installed."),
                    true,
                );
                false
            }
        }
    }

    fn apply_selected_wallpaper(&mut self) {
        let Some(path) = self.selected_path.clone() else {
            self.set_notice("Select or import a GIF or Video wallpaper first.", true);
            return;
        };
        self.config.current_wallpaper = Some(path.clone());
        let _ = self.config.save();

        if !self.ensure_daemon_started() {
            return;
        }
        match send_command(&DaemonCommand::SetWallpaper {
            path: path.clone(),
            scale_mode: Some(self.config.scale_mode),
            speed: Some(self.config.speed),
            max_fps: Some(self.config.max_fps),
            quality: Some(self.config.quality),
        }) {
            Ok(DaemonResponse::Ok { message }) => {
                self.set_notice(message, false);
                self.refresh_daemon_status();
            }
            Ok(DaemonResponse::Error { message }) => {
                self.set_notice(message, true);
            }
            Ok(_) => {}
            Err(err) => {
                self.set_notice(format!("IPC error: {err}"), true);
            }
        }
    }
}

impl eframe::App for PopWallApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Handle drag-and-drop GIF/Video files
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        for path in dropped {
            self.import_media_path(ctx, &path);
        }

        // Poll daemon status every 2 seconds
        if self.last_status_poll.elapsed() >= Duration::from_secs(2) {
            self.refresh_daemon_status();
        }

        // Advance animated preview frame (both GIFs and Videos) using a single reusable GPU texture
        if let Some(preview) = self.preview.as_mut() {
            if preview.frames.len() > 1 {
                let now = Instant::now();
                if now >= preview.next_tick {
                    preview.frame_idx = (preview.frame_idx + 1) % preview.frames.len();
                    let frame = &preview.frames[preview.frame_idx];
                    if frame.decompress_into(&mut preview.rgba_scratch).is_ok() {
                        let img = egui::ColorImage::from_rgba_unmultiplied(
                            [frame.width as usize, frame.height as usize],
                            &preview.rgba_scratch,
                        );
                        preview.texture.set(img, egui::TextureOptions::LINEAR);
                    }
                    let delay =
                        effective_delay(frame.delay, self.config.speed, self.config.max_fps);
                    preview.next_tick = now + delay;
                }
                let wait = preview.next_tick.saturating_duration_since(Instant::now());
                ctx.request_repaint_after(wait.min(Duration::from_millis(200)));
            }
        }

        // Top header bar
        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(egui::RichText::new("PopWall").color(POP_TEAL).strong());
                ui.label("Live GIF & Video Wallpaper for Pop!_OS");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (badge, color) = match &self.daemon_status {
                        Some(s) if s.paused || s.paused_on_battery => {
                            ("Daemon: Paused", POP_ORANGE)
                        }
                        Some(s) if s.paused_when_occluded => {
                            ("Daemon: Paused (Hidden)", POP_ORANGE)
                        }
                        Some(_) => ("Daemon: Running", egui::Color32::from_rgb(90, 210, 120)),
                        None => ("Daemon: Stopped", egui::Color32::from_rgb(160, 160, 170)),
                    };
                    ui.label(egui::RichText::new(badge).color(color).strong());
                    if let Some(s) = &self.daemon_status {
                        if s.cache_bytes > 0 {
                            ui.separator();
                            let mib = s.cache_bytes as f64 / (1024.0 * 1024.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "RAM: {mib:.1} MiB ({})",
                                    s.media_kind
                                ))
                                .small()
                                .color(POP_TEAL),
                            );
                        }
                    }
                    ui.separator();
                    ui.label(format!(
                        "{} • {}",
                        self.session.desktop, self.session.display_server
                    ));
                });
            });
            ui.add_space(4.0);
        });

        // Bottom notice bar
        if let Some((msg, is_err)) = &self.notice {
            egui::TopBottomPanel::bottom("notice").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let color = if *is_err {
                        egui::Color32::from_rgb(240, 100, 100)
                    } else {
                        POP_TEAL
                    };
                    ui.label(egui::RichText::new(msg).color(color));
                });
            });
        }

        // Left sidebar: Wallpaper Library
        egui::SidePanel::left("library_panel")
            .min_width(250.0)
            .default_width(270.0)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.heading("Library");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("+ Import").clicked() {
                            self.pick_file_with_zenity(ctx);
                        }
                    });
                });
                ui.add_space(4.0);

                // Quick path import fallback
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.manual_path_input)
                            .hint_text("Paste /path/to/.gif or .mp4..."),
                    );
                    if ui.button("Add").clicked()
                        || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                    {
                        let p = PathBuf::from(self.manual_path_input.trim());
                        if !p.as_os_str().is_empty() {
                            self.import_media_path(ctx, &p);
                            self.manual_path_input.clear();
                        }
                    }
                });
                ui.separator();

                let mut to_select: Option<PathBuf> = None;
                let mut to_remove: Option<String> = None;

                egui::ScrollArea::vertical().show(ui, |ui| {
                    if self.entries.is_empty() {
                        ui.add_space(16.0);
                        ui.label("No wallpapers in library yet.");
                        ui.label("Click '+ Import' or drag & drop any .gif, .mp4, .webm, .mkv, or .mov file here.");
                    } else {
                        for entry in &self.entries {
                            let is_selected = self
                                .selected_path
                                .as_ref()
                                .map(|p| p == &entry.path)
                                .unwrap_or(false);
                            ui.horizontal(|ui| {
                                let tag = match entry.kind {
                                    MediaKind::Gif => "GIF",
                                    MediaKind::Video => "VID",
                                };
                                let size_str = if entry.size_bytes >= 1024 * 1024 {
                                    format!("{:.1} MB", entry.size_bytes as f64 / (1024.0 * 1024.0))
                                } else {
                                    format!("{:.0} KB", entry.size_bytes as f64 / 1024.0)
                                };
                                let label = format!("[{tag}] {} ({size_str})", entry.name);
                                if ui.selectable_label(is_selected, label).clicked() {
                                    to_select = Some(entry.path.clone());
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("x").on_hover_text("Remove").clicked() {
                                            to_remove = Some(entry.name.clone());
                                        }
                                    },
                                );
                            });
                        }
                    }
                });

                if let Some(path) = to_select {
                    self.selected_path = Some(path.clone());
                    self.load_preview(ctx, &path);
                }
                if let Some(name) = to_remove {
                    if let Some(lib) = &self.library {
                        if let Err(e) = lib.remove(&name) {
                            self.set_notice(format!("Remove failed: {e}"), true);
                        } else {
                            self.refresh_library();
                            self.set_notice(format!("Removed '{name}'"), false);
                        }
                    }
                }
            });

        // Main panel: Live Preview + Playback Settings + Daemon Controls
        egui::CentralPanel::default().show(ctx, |ui| {
            let panel_h = ui.available_height();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(6.0);
                    ui.heading("Live Preview");
                    ui.add_space(4.0);

                    // Preview box: strictly bounded so settings & Apply button are always visible
                    let avail_w = (ui.available_width() - 12.0).max(200.0);
                    let preview_h = (panel_h - 270.0).clamp(150.0, 360.0);
                    egui::Frame::dark_canvas(ui.style())
                        .rounding(8.0)
                        .show(ui, |ui| {
                            ui.allocate_ui(egui::vec2(avail_w, preview_h), |ui| {
                                ui.centered_and_justified(|ui| {
                                    if let Some(preview) = &self.preview {
                                        let aspect = preview.source_width as f32
                                            / preview.source_height.max(1) as f32;
                                        let mut draw_w = avail_w - 16.0;
                                        let mut draw_h = draw_w / aspect;
                                        if draw_h > preview_h - 16.0 {
                                            draw_h = preview_h - 16.0;
                                            draw_w = draw_h * aspect;
                                        }
                                        ui.image(egui::load::SizedTexture::new(
                                            preview.texture.id(),
                                            egui::vec2(draw_w, draw_h),
                                        ));
                                    } else {
                                        ui.label("Drop a .gif or video (.mp4, .webm, .mkv, .mov) here or choose one from the library");
                                    }
                                });
                            });
                        });

            if let Some(preview) = &self.preview {
                ui.add_space(4.0);
                let preview_mib = preview.cache_bytes as f64 / (1024.0 * 1024.0);
                let detail = match preview.kind {
                    MediaKind::Gif => format!(
                        "[GIF] {} — {}x{}, {} frames (preview RAM: {:.2} MiB)",
                        preview.path.display(),
                        preview.source_width,
                        preview.source_height,
                        preview.total_frames,
                        preview_mib
                    ),
                    MediaKind::Video => format!(
                        "[VIDEO] {} — preview {}x{}, {} clip frames ({:.2} MiB; daemon streams 1 frame via ffmpeg)",
                        preview.path.display(),
                        preview.source_width,
                        preview.source_height,
                        preview.total_frames,
                        preview_mib
                    ),
                };
                ui.small(detail);
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);

            // Settings grid
            egui::Grid::new("settings_grid")
                .num_columns(2)
                .spacing([16.0, 10.0])
                .show(ui, |ui| {
                    ui.label("Scale Mode:");
                    egui::ComboBox::from_id_salt("scale_mode")
                        .selected_text(self.config.scale_mode.label())
                        .show_ui(ui, |ui| {
                            for mode in ScaleMode::all() {
                                ui.selectable_value(
                                    &mut self.config.scale_mode,
                                    *mode,
                                    mode.label(),
                                );
                            }
                        });
                    ui.end_row();

                    ui.label("Playback Speed:");
                    ui.add(
                        egui::Slider::new(&mut self.config.speed, 0.25..=3.0)
                            .suffix("x")
                            .step_by(0.05),
                    );
                    ui.end_row();

                    ui.label("Resource Mode:");
                    egui::ComboBox::from_id_salt("quality_preset")
                        .selected_text(self.config.quality.label())
                        .show_ui(ui, |ui| {
                            for preset in QualityPreset::all() {
                                ui.selectable_value(
                                    &mut self.config.quality,
                                    *preset,
                                    preset.label(),
                                );
                            }
                        });
                    ui.end_row();

                    ui.label("Max FPS (0 = native):");
                    ui.add(egui::Slider::new(&mut self.config.max_fps, 0..=60).suffix(" fps"));
                    ui.end_row();

                    ui.label("Power Saving:");
                    ui.vertical(|ui| {
                        if ui
                            .checkbox(
                                &mut self.config.pause_on_battery,
                                "Pause animation when on battery",
                            )
                            .changed()
                        {
                            let _ = self.config.save();
                            let _ = send_command(&DaemonCommand::ReloadConfig);
                        }
                        if ui
                            .checkbox(
                                &mut self.config.pause_when_occluded,
                                "Pause when desktop is covered (tiled/maximized/fullscreen)",
                            )
                            .changed()
                        {
                            let _ = self.config.save();
                            let _ = send_command(&DaemonCommand::ReloadConfig);
                        }
                    });
                    ui.end_row();

                    ui.label("Startup:");
                    if ui
                        .checkbox(&mut self.autostart_enabled, "Start automatically on login")
                        .changed()
                    {
                        let res = if self.autostart_enabled {
                            autostart::enable(None).map(|_| "Autostart enabled")
                        } else {
                            autostart::disable().map(|_| "Autostart disabled")
                        };
                        match res {
                            Ok(m) => self.set_notice(m, false),
                            Err(e) => self.set_notice(format!("Autostart error: {e}"), true),
                        }
                    }
                    ui.end_row();
                });

            ui.add_space(12.0);

            // Action buttons
            ui.horizontal(|ui| {
                let apply_btn = egui::Button::new(
                    egui::RichText::new("Apply Live Wallpaper")
                        .color(egui::Color32::BLACK)
                        .strong(),
                )
                .fill(POP_TEAL)
                .min_size(egui::vec2(170.0, 34.0));

                if ui.add(apply_btn).clicked() {
                    self.apply_selected_wallpaper();
                }

                let is_paused = self
                    .daemon_status
                    .as_ref()
                    .map(|s| s.paused)
                    .unwrap_or(false);
                let toggle_label = if is_paused { "Resume" } else { "Pause" };
                if ui
                    .add_sized([90.0, 34.0], egui::Button::new(toggle_label))
                    .clicked()
                {
                    let cmd = if is_paused {
                        DaemonCommand::Resume
                    } else {
                        DaemonCommand::Pause
                    };
                    match send_command(&cmd) {
                        Ok(DaemonResponse::Ok { message }) => {
                            self.set_notice(message, false);
                            self.refresh_daemon_status();
                        }
                        Ok(DaemonResponse::Error { message }) => self.set_notice(message, true),
                        Ok(_) => {}
                        Err(e) => self.set_notice(format!("{e}"), true),
                    }
                }

                if ui
                    .add_sized([110.0, 34.0], egui::Button::new("Stop Daemon"))
                    .clicked()
                {
                    match send_command(&DaemonCommand::Stop) {
                        Ok(DaemonResponse::Ok { message }) => {
                            self.set_notice(message, false);
                            self.daemon_status = None;
                        }
                        Ok(DaemonResponse::Error { message }) => self.set_notice(message, true),
                        Ok(_) => {}
                        Err(e) => self.set_notice(format!("{e}"), true),
                    }
                }
            });
            });
        });
    }
}

fn apply_pop_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = egui::Color32::from_rgb(24, 26, 31);
    visuals.panel_fill = egui::Color32::from_rgb(28, 30, 36);
    visuals.selection.bg_fill = egui::Color32::from_rgb(42, 118, 128);
    visuals.hyperlink_color = POP_TEAL;
    ctx.set_visuals(visuals);
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PopWall — Live GIF & Video Wallpaper for Pop!_OS")
            .with_inner_size([880.0, 620.0])
            .with_min_inner_size([680.0, 480.0]),
        ..Default::default()
    };

    eframe::run_native(
        "PopWall",
        options,
        Box::new(|cc| Ok(Box::new(PopWallApp::new(cc)))),
    )
}
