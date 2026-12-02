use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use popwall_core::autostart;
use popwall_core::config::{Config, QualityPreset, ScaleMode};
use popwall_core::ipc::{default_socket_path, send_command, DaemonCommand, DaemonResponse};
use popwall_core::library::WallpaperLibrary;
use popwall_core::session::SessionInfo;
use popwall_core::video_engine::ffmpeg_available;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(
    name = "popwall",
    version,
    about = "PopWall — Open-source live GIF & Video wallpaper manager for Pop!_OS (COSMIC & GNOME)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Set a GIF or Video as your live desktop wallpaper (starts daemon automatically if needed)
    Set {
        /// Path to a .gif/.mp4/.webm/.mkv/.mov file or a wallpaper name from your library
        target: String,
        /// Scaling mode: fill, fit, stretch, center
        #[arg(long)]
        scale: Option<ScaleMode>,
        /// Playback speed multiplier (0.1 - 4.0)
        #[arg(long)]
        speed: Option<f32>,
        /// Maximum FPS cap (0 = unlimited)
        #[arg(long)]
        fps: Option<u32>,
        /// Resource / decode quality preset: eco (540p), balanced (720p), high (1080p)
        #[arg(long)]
        quality: Option<QualityPreset>,
    },
    /// Pause live wallpaper playback
    Pause,
    /// Resume live wallpaper playback
    Resume,
    /// Stop the background wallpaper daemon
    Stop,
    /// Show live daemon status
    Status {
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage your local GIF & Video wallpaper library
    Library {
        #[command(subcommand)]
        action: LibraryAction,
    },
    /// Manage login autostart on Pop!_OS
    Autostart {
        #[command(subcommand)]
        action: AutostartAction,
    },
    /// Start the background daemon manually
    Daemon {
        /// Override backend (auto, wayland, x11, headless)
        #[arg(long)]
        backend: Option<String>,
    },
    /// Launch the PopWall desktop GUI
    Gui,
    /// Display detected Pop!_OS environment and paths
    Info,
}

#[derive(Debug, Subcommand)]
enum LibraryAction {
    /// List all GIF & Video wallpapers in the library
    List,
    /// Import a GIF or Video file into the library
    Add { path: PathBuf },
    /// Remove a wallpaper from the library
    Remove { name: String },
}

#[derive(Debug, Subcommand)]
enum AutostartAction {
    Enable,
    Disable,
    Status,
}

fn ensure_daemon_running() -> Result<()> {
    if send_command(&DaemonCommand::Status).is_ok() {
        return Ok(());
    }

    // Try launching sibling binary first, then PATH
    let daemon_bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("popwall-daemon")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("popwall-daemon"));

    Command::new(&daemon_bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| {
            format!(
                "failed to start '{}' — make sure popwall-daemon is installed",
                daemon_bin.display()
            )
        })?;

    for _ in 0..30 {
        thread::sleep(Duration::from_millis(100));
        if send_command(&DaemonCommand::Status).is_ok() {
            return Ok(());
        }
    }
    bail!("popwall-daemon did not become ready in time")
}

fn print_response(resp: DaemonResponse) -> Result<()> {
    match resp {
        DaemonResponse::Ok { message } => {
            println!("{message}");
            Ok(())
        }
        DaemonResponse::Error { message } => bail!("{message}"),
        DaemonResponse::Status { status } => {
            println!("Daemon:   running");
            println!("Backend:  {}", status.backend);
            println!(
                "State:    {}",
                if status.paused {
                    "paused"
                } else if status.paused_on_battery {
                    "paused (on battery)"
                } else if status.paused_when_occluded {
                    "paused (desktop covered)"
                } else {
                    "playing"
                }
            );
            println!("Engine:   {}", status.media_kind);
            println!(
                "Media:    {}",
                status
                    .current_wallpaper
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(none)".to_string())
            );
            let cache_mib = status.cache_bytes as f64 / (1024.0 * 1024.0);
            println!(
                "Playback: mode={}, quality={}, speed={:.2}x, max_fps={}, frames={}, cache={:.2} MiB",
                status.scale_mode,
                status.quality,
                status.speed,
                status.max_fps,
                status.frame_count,
                cache_mib
            );
            println!("Outputs:  {}", status.outputs.join(", "));
            Ok(())
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Set {
            target,
            scale,
            speed,
            fps,
            quality,
        } => {
            let lib = WallpaperLibrary::open_default()?;
            let path = lib.resolve(&target)?;
            ensure_daemon_running()?;
            let resp = send_command(&DaemonCommand::SetWallpaper {
                path,
                scale_mode: scale,
                speed,
                max_fps: fps,
                quality,
            })?;
            print_response(resp)?;
        }
        Commands::Pause => {
            let resp = send_command(&DaemonCommand::Pause)?;
            print_response(resp)?;
        }
        Commands::Resume => {
            let resp = send_command(&DaemonCommand::Resume)?;
            print_response(resp)?;
        }
        Commands::Stop => {
            let resp = send_command(&DaemonCommand::Stop)?;
            print_response(resp)?;
        }
        Commands::Status { json } => {
            let resp = send_command(&DaemonCommand::Status)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                print_response(resp)?;
            }
        }
        Commands::Library { action } => {
            let lib = WallpaperLibrary::open_default()?;
            match action {
                LibraryAction::List => {
                    let entries = lib.list()?;
                    if entries.is_empty() {
                        println!(
                            "Library is empty. Import a GIF with:\n  popwall library add /path/to/wallpaper.gif"
                        );
                    } else {
                        println!("Wallpapers in {}:", lib.root().display());
                        for e in entries {
                            let kb = e.size_bytes as f64 / 1024.0;
                            println!("  - [{:<5}] {:<32} ({:.1} KiB)", e.kind, e.name, kb);
                        }
                    }
                }
                LibraryAction::Add { path } => {
                    let entry = lib.import(&path)?;
                    println!("Imported '{}' -> {}", entry.name, entry.path.display());
                }
                LibraryAction::Remove { name } => {
                    lib.remove(&name)?;
                    println!("Removed '{name}' from library.");
                }
            }
        }
        Commands::Autostart { action } => match action {
            AutostartAction::Enable => {
                let p = autostart::enable(None)?;
                println!("Autostart enabled: {}", p.display());
            }
            AutostartAction::Disable => {
                if autostart::disable()? {
                    println!("Autostart disabled.");
                } else {
                    println!("Autostart was not enabled.");
                }
            }
            AutostartAction::Status => {
                println!(
                    "Autostart: {} ({})",
                    if autostart::is_enabled() {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    autostart::autostart_file_path().display()
                );
            }
        },
        Commands::Daemon { backend } => {
            let mut cmd = Command::new("popwall-daemon");
            if let Some(b) = backend {
                cmd.arg("--backend").arg(b);
            }
            let status = cmd.status().context("failed to execute popwall-daemon")?;
            if !status.success() {
                bail!("popwall-daemon exited with {status}");
            }
        }
        Commands::Gui => {
            let gui_bin = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("popwall-gui")))
                .filter(|p| p.exists())
                .unwrap_or_else(|| PathBuf::from("popwall-gui"));
            Command::new(&gui_bin)
                .spawn()
                .with_context(|| format!("failed to launch '{}'", gui_bin.display()))?;
        }
        Commands::Info => {
            let session = SessionInfo::detect();
            println!("OS:          {}", session.os_pretty_name);
            println!("Desktop:     {}", session.desktop);
            println!("Display:     {}", session.display_server);
            println!(
                "Video/FFmpeg:{}",
                if ffmpeg_available() {
                    " available (.mp4, .webm, .mkv, .mov, .m4v, .avi, .ogv)"
                } else {
                    " not installed (install with: sudo apt install ffmpeg)"
                }
            );
            println!("On Battery:  {}", session.on_battery);
            println!("Config:      {}", Config::config_path().display());
            println!("Library:     {}", WallpaperLibrary::default_dir().display());
            println!("IPC Socket:  {}", default_socket_path().display());
            println!(
                "Autostart:   {}",
                if autostart::is_enabled() {
                    "enabled"
                } else {
                    "disabled"
                }
            );
        }
    }

    Ok(())
}
