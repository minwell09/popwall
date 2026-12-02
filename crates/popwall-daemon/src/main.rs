mod backend;

use anyhow::{bail, Context, Result};
use backend::{create_backend, OutputInfo, WallpaperBackend};
use clap::Parser;
use popwall_core::config::Config;
use popwall_core::gif_engine::{
    effective_delay, render_gif_file_for_targets, rgba_to_bgrx_into, GifLoadResult, GifStream,
    RenderedFrame, DEFAULT_GIF_CACHE_BUDGET_BYTES,
};
use popwall_core::ipc::{default_socket_path, DaemonCommand, DaemonResponse, DaemonStatus};
use popwall_core::library::{detect_media_kind, MediaKind};
use popwall_core::session::is_on_battery;
use popwall_core::video_engine::{compute_decode_dimensions, scale_bgrx_into, VideoStream};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "popwall-daemon",
    about = "PopWall live GIF & Video wallpaper daemon for Pop!_OS"
)]
struct Args {
    /// Override display backend (auto, wayland, x11, headless)
    #[arg(long)]
    backend: Option<String>,

    /// Initial GIF or Video wallpaper to display on startup (overrides saved config)
    #[arg(long)]
    wallpaper: Option<PathBuf>,
}

struct IpcRequest {
    command: DaemonCommand,
    reply_tx: Sender<DaemonResponse>,
}

/// Deduplicate connected monitor resolutions so identical monitors share a single
/// LZ4 GIF cache or a single `ffmpeg` video stream.
fn deduplicate_outputs(outputs: &[OutputInfo]) -> (Vec<(u32, u32)>, Vec<usize>) {
    let mut unique: Vec<(u32, u32)> = Vec::new();
    let mut output_to_unique: Vec<usize> = Vec::with_capacity(outputs.len());
    for out in outputs {
        let dims = (out.width.max(1), out.height.max(1));
        if let Some(idx) = unique.iter().position(|&d| d == dims) {
            output_to_unique.push(idx);
        } else {
            output_to_unique.push(unique.len());
            unique.push(dims);
        }
    }
    (unique, output_to_unique)
}

enum ActiveMedia {
    GifCached {
        path: PathBuf,
        /// Per-unique-resolution lossless LZ4-compressed frames: `frames_per_res[res_idx][frame_idx]`.
        frames_per_res: Vec<Vec<RenderedFrame>>,
        /// Maps each connected monitor index to its `frames_per_res` index.
        output_to_res: Vec<usize>,
        frame_count: usize,
        cache_bytes: u64,
    },
    GifStreaming {
        path: PathBuf,
        stream: GifStream,
        /// Unique `(width, height)` targets to scale each streamed frame into.
        unique_res: Vec<(u32, u32)>,
        /// Maps each connected monitor index to its `unique_res` index.
        output_to_res: Vec<usize>,
        cache_bytes: u64,
    },
    Video {
        path: PathBuf,
        /// Single shared `ffmpeg` pipeline driving ALL monitors (max 1080p decode for minimal RAM).
        stream: VideoStream,
        /// Unique `(width, height)` targets for connected monitors.
        unique_res: Vec<(u32, u32)>,
        /// Maps each connected monitor index to its `unique_res` index.
        output_to_res: Vec<usize>,
        frame_delay: Duration,
        cache_bytes: u64,
    },
}

impl ActiveMedia {
    fn path(&self) -> &Path {
        match self {
            ActiveMedia::GifCached { path, .. }
            | ActiveMedia::GifStreaming { path, .. }
            | ActiveMedia::Video { path, .. } => path,
        }
    }

    fn kind_label(&self) -> &'static str {
        match self {
            ActiveMedia::GifCached { .. } => "gif (lz4-lossless)",
            ActiveMedia::GifStreaming { .. } => "gif (low-ram-stream)",
            ActiveMedia::Video { .. } => "video (ffmpeg-stream)",
        }
    }

    fn frame_count(&self) -> usize {
        match self {
            ActiveMedia::GifCached { frame_count, .. } => *frame_count,
            ActiveMedia::GifStreaming { .. } | ActiveMedia::Video { .. } => 0,
        }
    }

    fn cache_bytes(&self) -> u64 {
        match self {
            ActiveMedia::GifCached { cache_bytes, .. }
            | ActiveMedia::GifStreaming { cache_bytes, .. }
            | ActiveMedia::Video { cache_bytes, .. } => *cache_bytes,
        }
    }
}

fn load_media(path: &Path, backend: &dyn WallpaperBackend, cfg: &Config) -> Result<ActiveMedia> {
    let kind = detect_media_kind(path).with_context(|| {
        format!(
            "unsupported wallpaper format: {} (expected .gif, .mp4, .webm, .mkv, .mov, .m4v, .avi, .ogv)",
            path.display()
        )
    })?;

    match kind {
        MediaKind::Gif => load_gif(path, backend, cfg),
        MediaKind::Video => load_video(path, backend, cfg),
    }
}

fn load_gif(path: &Path, backend: &dyn WallpaperBackend, cfg: &Config) -> Result<ActiveMedia> {
    info!("Loading GIF wallpaper (streaming): {}", path.display());
    let outputs = backend.outputs();
    if outputs.is_empty() {
        bail!("no display outputs available");
    }

    let (unique_res, output_to_res) = deduplicate_outputs(&outputs);
    let result = render_gif_file_for_targets(
        path,
        &unique_res,
        cfg.scale_mode,
        cfg.background_color,
        DEFAULT_GIF_CACHE_BUDGET_BYTES,
    )
    .with_context(|| format!("failed to decode GIF {}", path.display()))?;

    match result {
        GifLoadResult::Cached {
            frames_per_target,
            frame_count,
            cache_bytes,
        } => {
            info!(
                "Loaded GIF ({} frames, {} unique resolution(s) for {} output(s)) into lossless LZ4 cache: {:.2} MiB",
                frame_count,
                unique_res.len(),
                outputs.len(),
                cache_bytes as f64 / (1024.0 * 1024.0)
            );
            Ok(ActiveMedia::GifCached {
                path: path.to_path_buf(),
                frames_per_res: frames_per_target,
                output_to_res,
                frame_count,
                cache_bytes,
            })
        }
        GifLoadResult::ExceedsBudget => {
            let single_frame_bytes: u64 = unique_res
                .iter()
                .map(|&(w, h)| (w as u64) * (h as u64) * 4)
                .max()
                .unwrap_or(0);
            info!(
                "GIF exceeds {:.0} MiB LZ4 cache budget; switching to low-RAM streaming mode (~{:.2} MiB buffer)",
                DEFAULT_GIF_CACHE_BUDGET_BYTES as f64 / (1024.0 * 1024.0),
                single_frame_bytes as f64 / (1024.0 * 1024.0)
            );
            let stream = GifStream::open(path, cfg.scale_mode, cfg.background_color)
                .with_context(|| format!("failed to open GIF stream {}", path.display()))?;
            Ok(ActiveMedia::GifStreaming {
                path: path.to_path_buf(),
                stream,
                unique_res,
                output_to_res,
                cache_bytes: single_frame_bytes,
            })
        }
    }
}

fn load_video(path: &Path, backend: &dyn WallpaperBackend, cfg: &Config) -> Result<ActiveMedia> {
    info!("Starting streaming video wallpaper: {}", path.display());
    let outputs = backend.outputs();
    if outputs.is_empty() {
        bail!("no display outputs available");
    }

    let (unique_res, output_to_res) = deduplicate_outputs(&outputs);
    let (decode_w, decode_h) = compute_decode_dimensions(&unique_res);

    let stream = VideoStream::spawn(
        path,
        decode_w,
        decode_h,
        cfg.scale_mode,
        cfg.background_color,
        cfg.speed,
        cfg.max_fps,
    )
    .with_context(|| format!("failed to start video stream for {}", path.display()))?;

    let frame_delay = stream.frame_delay;
    let decode_bytes = (stream.width as u64) * (stream.height as u64) * 4;
    let present_bytes = unique_res
        .iter()
        .map(|&(w, h)| (w as u64) * (h as u64) * 4)
        .max()
        .unwrap_or(0);
    let cache_bytes = if backend.supports_hardware_scaling()
        || (unique_res.len() == 1 && unique_res[0] == (stream.width, stream.height))
    {
        decode_bytes
    } else {
        decode_bytes + present_bytes
    };

    info!(
        "Streaming video via 1 shared ffmpeg pipeline ({}x{}) for {} output(s) (buffer: {:.2} MiB)",
        stream.width,
        stream.height,
        outputs.len(),
        cache_bytes as f64 / (1024.0 * 1024.0)
    );

    Ok(ActiveMedia::Video {
        path: path.to_path_buf(),
        stream,
        unique_res,
        output_to_res,
        frame_delay,
        cache_bytes,
    })
}

fn spawn_ipc_server(
    socket_path: PathBuf,
    running: Arc<AtomicBool>,
) -> Result<Receiver<IpcRequest>> {
    if socket_path.exists() {
        if UnixStream::connect(&socket_path).is_ok() {
            bail!(
                "another popwall-daemon is already running on {}",
                socket_path.display()
            );
        }
        let _ = fs::remove_file(&socket_path);
    }

    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("failed to bind IPC socket at {}", socket_path.display()))?;
    listener.set_nonblocking(true)?;

    let (req_tx, req_rx) = mpsc::channel::<IpcRequest>();

    thread::spawn(move || {
        while running.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let req_tx = req_tx.clone();
                    handle_client(stream, req_tx);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    warn!("IPC accept error: {e}");
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
        let _ = fs::remove_file(&socket_path);
    });

    Ok(req_rx)
}

fn handle_client(mut stream: UnixStream, req_tx: Sender<IpcRequest>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream);
        if reader.read_line(&mut line).is_err() {
            return;
        }
    }

    let response = match serde_json::from_str::<DaemonCommand>(line.trim()) {
        Ok(command) => {
            let (reply_tx, reply_rx) = mpsc::channel();
            if req_tx.send(IpcRequest { command, reply_tx }).is_ok() {
                reply_rx
                    .recv_timeout(Duration::from_secs(15))
                    .unwrap_or_else(|_| DaemonResponse::Error {
                        message: "daemon timed out processing command".to_string(),
                    })
            } else {
                DaemonResponse::Error {
                    message: "daemon is shutting down".to_string(),
                }
            }
        }
        Err(err) => DaemonResponse::Error {
            message: format!("invalid IPC command: {err}"),
        },
    };

    if let Ok(json) = serde_json::to_string(&response) {
        let _ = stream.write_all(json.as_bytes());
        let _ = stream.write_all(b"\n");
        let _ = stream.flush();
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let mut cfg = Config::load().unwrap_or_default();
    if let Some(wp) = args.wallpaper {
        cfg.current_wallpaper = Some(wp);
    }

    let backend_pref = args.backend.as_deref().unwrap_or(&cfg.backend);
    let mut backend = create_backend(backend_pref)?;
    info!(
        "PopWall daemon started using backend '{}' with {} output(s)",
        backend.name(),
        backend.outputs().len()
    );

    let running = Arc::new(AtomicBool::new(true));
    {
        let running = Arc::clone(&running);
        ctrlc::set_handler(move || {
            info!("Received termination signal, shutting down...");
            running.store(false, Ordering::SeqCst);
        })?;
    }

    let socket_path = default_socket_path();
    let ipc_rx = spawn_ipc_server(socket_path.clone(), Arc::clone(&running))?;
    info!("IPC socket listening at {}", socket_path.display());

    let mut active: Option<ActiveMedia> = None;
    if let Some(path) = cfg.current_wallpaper.clone() {
        if path.exists() {
            match load_media(&path, backend.as_ref(), &cfg) {
                Ok(loaded) => active = Some(loaded),
                Err(err) => error!("Failed to load saved wallpaper: {err:#}"),
            }
        } else {
            warn!("Saved wallpaper does not exist: {}", path.display());
        }
    }

    let mut paused = false;
    let mut frame_idx: usize = 0;
    let mut next_frame_at = Instant::now();
    let mut last_battery_check = Instant::now() - Duration::from_secs(10);
    let mut on_battery = false;
    let mut occluded = false;
    // Reusable scratch buffers for zero-alloc LZ4 decompression, GIF scaling, or Video frame reads.
    let mut scratch_buf: Vec<u8> = Vec::new();
    let mut video_decode_buf: Vec<u8> = Vec::new();

    while running.load(Ordering::Relaxed) {
        // 1. Handle IPC commands
        while let Ok(req) = ipc_rx.try_recv() {
            let reply = match req.command {
                DaemonCommand::SetWallpaper {
                    path,
                    scale_mode,
                    speed,
                    max_fps,
                } => {
                    if let Some(m) = scale_mode {
                        cfg.scale_mode = m;
                    }
                    if let Some(s) = speed {
                        cfg.speed = s;
                    }
                    if let Some(fps) = max_fps {
                        cfg.max_fps = fps;
                    }
                    cfg.sanitize();

                    // Drop previous active media & release scratch buffers before loading new media
                    active = None;
                    scratch_buf.clear();
                    scratch_buf.shrink_to_fit();
                    video_decode_buf.clear();
                    video_decode_buf.shrink_to_fit();

                    match load_media(&path, backend.as_ref(), &cfg) {
                        Ok(loaded) => {
                            cfg.current_wallpaper = Some(loaded.path().to_path_buf());
                            let _ = cfg.save();
                            active = Some(loaded);
                            frame_idx = 0;
                            paused = false;
                            next_frame_at = Instant::now();
                            DaemonResponse::Ok {
                                message: format!("Wallpaper set to {}", path.display()),
                            }
                        }
                        Err(err) => DaemonResponse::Error {
                            message: format!("{err:#}"),
                        },
                    }
                }
                DaemonCommand::Pause => {
                    paused = true;
                    DaemonResponse::Ok {
                        message: "Playback paused".to_string(),
                    }
                }
                DaemonCommand::Resume => {
                    paused = false;
                    next_frame_at = Instant::now();
                    DaemonResponse::Ok {
                        message: "Playback resumed".to_string(),
                    }
                }
                DaemonCommand::Stop => {
                    running.store(false, Ordering::SeqCst);
                    DaemonResponse::Ok {
                        message: "Stopping popwall-daemon".to_string(),
                    }
                }
                DaemonCommand::ReloadConfig => match Config::load() {
                    Ok(new_cfg) => {
                        cfg = new_cfg;
                        if let Some(path) = cfg.current_wallpaper.clone() {
                            active = None;
                            scratch_buf.clear();
                            scratch_buf.shrink_to_fit();
                            video_decode_buf.clear();
                            video_decode_buf.shrink_to_fit();
                            if let Ok(loaded) = load_media(&path, backend.as_ref(), &cfg) {
                                active = Some(loaded);
                                frame_idx = 0;
                                next_frame_at = Instant::now();
                            }
                        }
                        DaemonResponse::Ok {
                            message: "Configuration reloaded".to_string(),
                        }
                    }
                    Err(err) => DaemonResponse::Error {
                        message: format!("Failed to reload config: {err}"),
                    },
                },
                DaemonCommand::Status => {
                    let outputs = backend
                        .outputs()
                        .into_iter()
                        .map(|o| format!("{} ({}x{})", o.name, o.width, o.height))
                        .collect();
                    DaemonResponse::Status {
                        status: DaemonStatus {
                            running: true,
                            paused,
                            paused_on_battery: cfg.pause_on_battery && on_battery,
                            paused_when_occluded: cfg.pause_when_occluded && occluded,
                            backend: backend.name().to_string(),
                            media_kind: active
                                .as_ref()
                                .map(|a| a.kind_label().to_string())
                                .unwrap_or_else(|| "none".to_string()),
                            current_wallpaper: active.as_ref().map(|a| a.path().to_path_buf()),
                            scale_mode: cfg.scale_mode,
                            speed: cfg.speed,
                            max_fps: cfg.max_fps,
                            frame_count: active.as_ref().map(|a| a.frame_count()).unwrap_or(0),
                            cache_bytes: active.as_ref().map(|a| a.cache_bytes()).unwrap_or(0),
                            outputs,
                        },
                    }
                }
            };
            let _ = req.reply_tx.send(reply);
        }

        // 2. Poll display server events
        if let Err(err) = backend.poll_events() {
            warn!("Backend event poll error: {err:#}");
        }

        // 3. Periodically check battery power state & desktop occlusion
        if last_battery_check.elapsed() >= Duration::from_secs(5) {
            on_battery = is_on_battery();
            last_battery_check = Instant::now();
        }
        let battery_paused = cfg.pause_on_battery && on_battery;
        occluded = if cfg.pause_when_occluded && active.is_some() && !paused && !battery_paused {
            backend.is_occluded()
        } else {
            false
        };

        // 4. Present next frame when due
        let now = Instant::now();
        if !paused && !battery_paused && !occluded && now >= next_frame_at {
            match active.as_mut() {
                Some(ActiveMedia::GifCached {
                    frames_per_res,
                    output_to_res,
                    frame_count,
                    ..
                }) if *frame_count > 0 => {
                    let mut delay = Duration::from_millis(100);
                    for (res_idx, res_frames) in frames_per_res.iter().enumerate() {
                        if let Some(frame) = res_frames.get(frame_idx % res_frames.len()) {
                            delay = effective_delay(frame.delay, cfg.speed, cfg.max_fps);
                            match frame.decompress_into(&mut scratch_buf) {
                                Ok(()) => {
                                    for (out_idx, &mapped_res) in output_to_res.iter().enumerate() {
                                        if mapped_res == res_idx {
                                            if let Err(err) = backend.present_frame(
                                                out_idx,
                                                &scratch_buf,
                                                frame.width,
                                                frame.height,
                                            ) {
                                                warn!(
                                                    "Failed to present GIF frame on output {out_idx}: {err:#}"
                                                );
                                            }
                                        }
                                    }
                                }
                                Err(err) => warn!("{err}"),
                            }
                        }
                    }
                    frame_idx = (frame_idx + 1) % *frame_count;
                    next_frame_at = now + delay;
                }
                Some(ActiveMedia::GifStreaming {
                    stream,
                    unique_res,
                    output_to_res,
                    ..
                }) => match stream.next_rgba_frame() {
                    Ok(rgba_frame) => {
                        let delay = effective_delay(rgba_frame.delay, cfg.speed, cfg.max_fps);
                        if backend.supports_hardware_scaling() {
                            // Fast path: convert native GIF frame to BGRX once and let the GPU scale it.
                            rgba_to_bgrx_into(
                                &rgba_frame.rgba,
                                cfg.background_color,
                                &mut scratch_buf,
                            );
                            for out_idx in 0..output_to_res.len() {
                                if let Err(err) = backend.present_frame_scaled(
                                    out_idx,
                                    &scratch_buf,
                                    rgba_frame.width,
                                    rgba_frame.height,
                                    cfg.scale_mode,
                                    cfg.background_color,
                                ) {
                                    warn!(
                                        "Failed to present streamed GIF frame on output {out_idx}: {err:#}"
                                    );
                                }
                            }
                        } else {
                            for (res_idx, &(w, h)) in unique_res.iter().enumerate() {
                                stream.scale_frame_into(&rgba_frame, w, h, &mut scratch_buf);
                                for (out_idx, &mapped_res) in output_to_res.iter().enumerate() {
                                    if mapped_res == res_idx {
                                        if let Err(err) =
                                            backend.present_frame(out_idx, &scratch_buf, w, h)
                                        {
                                            warn!(
                                                "Failed to present streamed GIF frame on output {out_idx}: {err:#}"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        next_frame_at = now + delay;
                    }
                    Err(err) => {
                        warn!("GIF stream read error: {err}");
                        next_frame_at = now + Duration::from_millis(250);
                    }
                },
                Some(ActiveMedia::Video {
                    stream,
                    unique_res,
                    output_to_res,
                    frame_delay,
                    ..
                }) => {
                    let mut had_error = false;
                    match stream.read_next_frame(&mut video_decode_buf) {
                        Ok(()) => {
                            if backend.supports_hardware_scaling() {
                                // Fast path: upload 1080p-capped video frame via MIT-SHM and scale on GPU.
                                for out_idx in 0..output_to_res.len() {
                                    if let Err(err) = backend.present_frame_scaled(
                                        out_idx,
                                        &video_decode_buf,
                                        stream.width,
                                        stream.height,
                                        cfg.scale_mode,
                                        cfg.background_color,
                                    ) {
                                        warn!(
                                            "Failed to present video frame on output {out_idx}: {err:#}"
                                        );
                                    }
                                }
                            } else {
                                for (res_idx, &(w, h)) in unique_res.iter().enumerate() {
                                    let frame_slice: &[u8] =
                                        if w == stream.width && h == stream.height {
                                            &video_decode_buf
                                        } else {
                                            scale_bgrx_into(
                                                &video_decode_buf,
                                                stream.width,
                                                stream.height,
                                                w,
                                                h,
                                                cfg.scale_mode,
                                                cfg.background_color,
                                                &mut scratch_buf,
                                            );
                                            &scratch_buf
                                        };
                                    for (out_idx, &mapped_res) in output_to_res.iter().enumerate() {
                                        if mapped_res == res_idx {
                                            if let Err(err) =
                                                backend.present_frame(out_idx, frame_slice, w, h)
                                            {
                                                warn!(
                                                    "Failed to present video frame on output {out_idx}: {err:#}"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            had_error = true;
                            warn!("Video stream read error ({err}); restarting pipeline...");
                            if let Err(re_err) = stream.restart(false) {
                                warn!("Failed to restart video stream: {re_err}");
                            }
                        }
                    }
                    next_frame_at = now
                        + if had_error {
                            Duration::from_millis(250)
                        } else {
                            *frame_delay
                        };
                }
                _ => {}
            }
        }

        // Sleep briefly to keep CPU usage ultra-low while staying responsive to IPC.
        let sleep_dur = if active.is_some() && !paused && !battery_paused && !occluded {
            next_frame_at
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50))
        } else {
            Duration::from_millis(120)
        };
        if !sleep_dur.is_zero() {
            thread::sleep(sleep_dur);
        }
    }

    drop(active);
    let _ = fs::remove_file(&socket_path);
    info!("PopWall daemon exited cleanly.");
    Ok(())
}
