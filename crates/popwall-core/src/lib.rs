pub mod autostart;
pub mod config;
pub mod gif_engine;
pub mod ipc;
pub mod library;
pub mod session;
pub mod video_engine;

pub use config::{Config, ScaleMode};
pub use gif_engine::{DecodedFrame, GifAnimation, GifMetadata, RenderedFrame};
pub use ipc::{DaemonCommand, DaemonResponse, DaemonStatus};
pub use library::{LibraryEntry, MediaKind, WallpaperLibrary};
pub use session::{DesktopEnvironment, DisplayServer, SessionInfo};
pub use video_engine::{ffmpeg_available, VideoStream};
