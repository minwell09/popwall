mod backend;

use anyhow::{bail, Context, Result};
use backend::{create_backend, WallpaperBackend};
use clap::Parser;
use popwall_core::config::Config;
use popwall_core::gif_engine::{effective_delay, GifAnimation, RenderedFrame};
use popwall_core::ipc::{default_socket_path, DaemonCommand, DaemonResponse, DaemonStatus};
use popwall_core::library::{detect_media_kind, MediaKind};
use popwall_core::session::is_on_battery;
use popwall_core::video_engine::VideoStream;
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

enum ActiveMedia {
    Gif {
        path: PathBuf,
        /// Per-output lossless LZ4-compressed frames: `frames_per_output[output_idx][frame_idx]`.
        frames_per_output: Vec<Vec<RenderedFrame>>,
        frame_count: usize,
        cache_bytes: u64,
    },
    Video {
        path: PathBuf,
        /// One streaming ffmpeg pipeline per connected monitor (1 frame in RAM at a time).
        streams: Vec<VideoStream>,
        frame_delay: Duration,
        cache_bytes: u64,
    },
}

impl ActiveMedia {
    fn path(&self) -> &Path {
        match self {
            ActiveMedia::Gif { path, .. } | ActiveMedia::Video { path, .. } => path,
        }
    }

    fn kind_label(&self) -> &'static str {
        match self {
            ActiveMedia::Gif { .. } => "gif (lz4-lossless)",
            ActiveMedia::Video { .. } => "video (ffmpeg-stream)",
        }
    }

    fn frame_count(&self) -> usize {
        match self {
            ActiveMedia::Gif { frame_count, .. } => *frame_count,
            ActiveMedia::Video { .. } => 0,
        }
    }

    fn cache_bytes(&self) -> u64 {
        match self {
            ActiveMedia::Gif { cache_bytes, .. } | ActiveMedia::Video { cache_bytes, .. } => {
                *cache_bytes
            }
        }
    }
}

fn load_media(path: &Path, backend: &dyn WallpaperBackend, cfg: &Config) -> Result<ActiveMedia> {
    let kind = detect_media_kind(path).with_context(|| {
        format!(
            "unsupported wallpaper format: {} (expected .gif, .mp4, .webm, .mkv, .mov)",
            path.display()
        )
    })?;

    match kind {
        MediaKind::Gif => load_gif(path, backend, cfg),
        MediaKind::Video => load_video(path, backend, cfg),
    }
}

fn load_gif(path: &Path, backend: &dyn WallpaperBackend, cfg: &Config) -> Result<ActiveMedia> {
    info!("Loading GIF wallpaper: {}", path.display());
    let anim = GifAnimation::from_file(path)
        .with_context(|| format!("failed to decode GIF {}", path.display()))?;
    let meta = anim.metadata();
    info!(
        "Decoded {}x{} GIF ({} frames, total {:.2}s)",
        meta.width,
        meta.height,
        meta.frame_count,
        meta.total_duration.as_secs_f32()
    );

    let outputs = backend.outputs();
    let mut frames_per_output = Vec::with_capacity(outputs.len());
    let mut cache_bytes: u64 = 0;

    for out in &outputs {
        info!(
            "Pre-scaling & LZ4-compressing {} frames for {} ({}x{}, mode={})",
            meta.frame_count, out.name, out.width, out.height, cfg.scale_mode
        );
        let frames =
            anim.render_for_target(out.width, out.height, cfg.scale_mode, cfg.background_color);
        let compressed_sum: u64 = frames.iter().map(|f| f.compressed_bytes() as u64).sum();
        let raw_sum = (out.width as u64) * (out.height as u64) * 4 * (meta.frame_count as u64);
        info!(
            "Lossless LZ4 cache for {}: {:.2} MiB (down from {:.2} MiB raw)",
            out.name,
            compressed_sum as f64 / (1024.0 * 1024.0),
            raw_sum as f64 / (1024.0 * 1024.0)
        );
        cache_bytes += compressed_sum;
        frames_per_output.push(frames);
    }

    Ok(ActiveMedia::Gif {
        path: path.to_path_buf(),
        frames_per_output,
        frame_count: meta.frame_count,
        cache_bytes,
    })
}

fn load_video(path: &Path, backend: &dyn WallpaperBackend, cfg: &Config) -> Result<ActiveMedia> {
    info!("Starting streaming video wallpaper: {}", path.display());
    let outputs = backend.outputs();
    if outputs.is_empty() {
        bail!("no display outputs available");
    }

    let mut streams = Vec::with_capacity(outputs.len());
    let mut cache_bytes: u64 = 0;
    let mut frame_delay = Duration::from_millis(33);

    for out in &outputs {
        let stream = VideoStream::spawn(
            path,
            out.width,
            out.height,
            cfg.scale_mode,
            cfg.background_color,
            cfg.speed,
            cfg.max_fps,
        )
        .with_context(|| format!("failed to start video stream for {}", path.display()))?;
        frame_delay = stream.frame_delay;
        cache_bytes += (stream.width as u64) * (stream.height as u64) * 4;
        streams.push(stream);
    }

    info!(
        "Streaming video on {} output(s) (single-frame buffer: {:.2} MiB)",
        streams.len(),
        cache_bytes as f64 / (1024.0 * 1024.0)
    );

    Ok(ActiveMedia::Video {
        path: path.to_path_buf(),
        streams,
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
                    thread::sleep(Duration::from_millis(25));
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
                    .recv_timeout(Duration::from_secs(10))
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
    // Single reusable scratch buffer for LZ4 GIF decompression or Video frame reads.
    let mut scratch_buf: Vec<u8> = Vec::new();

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

                    // Drop previous active media first (cleanly terminates any previous ffmpeg child)
                    active = None;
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

        // 3. Periodically check battery power state
        if last_battery_check.elapsed() >= Duration::from_secs(5) {
            on_battery = is_on_battery();
            last_battery_check = Instant::now();
        }
        let battery_paused = cfg.pause_on_battery && on_battery;

        // 4. Present next frame when due
        let now = Instant::now();
        if !paused && !battery_paused && now >= next_frame_at {
            match active.as_mut() {
                Some(ActiveMedia::Gif {
                    frames_per_output,
                    frame_count,
                    ..
                }) if *frame_count > 0 => {
                    let mut delay = Duration::from_millis(100);
                    for (out_idx, out_frames) in frames_per_output.iter().enumerate() {
                        if let Some(frame) = out_frames.get(frame_idx % out_frames.len()) {
                            delay = effective_delay(frame.delay, cfg.speed, cfg.max_fps);
                            match frame.decompress_into(&mut scratch_buf) {
                                Ok(()) => {
                                    if let Err(err) = backend.present_frame(
                                        out_idx,
                                        &scratch_buf,
                                        frame.width,
                                        frame.height,
                                    ) {
                                        warn!("Failed to present GIF frame on output {out_idx}: {err:#}");
                                    }
                                }
                                Err(err) => warn!("{err}"),
                            }
                        }
                    }
                    frame_idx = (frame_idx + 1) % *frame_count;
                    next_frame_at = now + delay;
                }
                Some(ActiveMedia::Video {
                    streams,
                    frame_delay,
                    ..
                }) => {
                    for (out_idx, stream) in streams.iter_mut().enumerate() {
                        match stream.read_next_frame(&mut scratch_buf) {
                            Ok(()) => {
                                if let Err(err) = backend.present_frame(
                                    out_idx,
                                    &scratch_buf,
                                    stream.width,
                                    stream.height,
                                ) {
                                    warn!("Failed to present video frame on output {out_idx}: {err:#}");
                                }
                            }
                            Err(err) => {
                                warn!("Video stream read error on output {out_idx}: {err}");
                            }
                        }
                    }
                    next_frame_at = now + *frame_delay;
                }
                _ => {}
            }
        }

        // Sleep briefly to keep CPU usage ultra-low while staying responsive to IPC.
        let sleep_dur = if active.is_some() && !paused && !battery_paused {
            next_frame_at
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(16))
        } else {
            Duration::from_millis(40)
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
