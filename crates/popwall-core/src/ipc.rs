use crate::config::{QualityPreset, ScaleMode};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("popwall-daemon is not running (socket not found at {0})")]
    DaemonNotRunning(PathBuf),
    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DaemonCommand {
    SetWallpaper {
        path: PathBuf,
        scale_mode: Option<ScaleMode>,
        speed: Option<f32>,
        max_fps: Option<u32>,
        #[serde(default)]
        quality: Option<QualityPreset>,
    },
    Pause,
    Resume,
    Stop,
    ReloadConfig,
    Status,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub running: bool,
    pub paused: bool,
    pub paused_on_battery: bool,
    #[serde(default)]
    pub paused_when_occluded: bool,
    pub backend: String,
    pub media_kind: String,
    pub current_wallpaper: Option<PathBuf>,
    pub scale_mode: ScaleMode,
    pub speed: f32,
    pub max_fps: u32,
    #[serde(default)]
    pub quality: QualityPreset,
    pub frame_count: usize,
    /// Approximate frame-cache memory in bytes (LZ4-compressed for GIF, single-frame buffer for Video).
    pub cache_bytes: u64,
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonResponse {
    Ok { message: String },
    Status { status: DaemonStatus },
    Error { message: String },
}

pub fn default_socket_path() -> PathBuf {
    if let Ok(custom) = std::env::var("POPWALL_SOCKET") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime_dir).join("popwall.sock");
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    PathBuf::from(format!("/tmp/popwall-{user}.sock"))
}

pub fn send_command(cmd: &DaemonCommand) -> Result<DaemonResponse, IpcError> {
    send_command_to(&default_socket_path(), cmd)
}

pub fn send_command_to(
    socket_path: &Path,
    cmd: &DaemonCommand,
) -> Result<DaemonResponse, IpcError> {
    if !socket_path.exists() {
        return Err(IpcError::DaemonNotRunning(socket_path.to_path_buf()));
    }
    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::ConnectionRefused
            || e.kind() == std::io::ErrorKind::NotFound
        {
            IpcError::DaemonNotRunning(socket_path.to_path_buf())
        } else {
            IpcError::Io(e)
        }
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let payload = serde_json::to_string(cmd)?;
    stream.write_all(payload.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let resp: DaemonResponse = serde_json::from_str(line.trim())?;
    Ok(resp)
}
