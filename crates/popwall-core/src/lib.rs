pub mod autostart;
pub mod config;
pub mod gif_engine;
pub mod ipc;
pub mod library;
pub mod session;

pub use config::{Config, ScaleMode};
pub use gif_engine::{DecodedFrame, GifAnimation, GifMetadata};
pub use ipc::{DaemonCommand, DaemonResponse, DaemonStatus};
pub use library::{LibraryEntry, WallpaperLibrary};
pub use session::{DesktopEnvironment, DisplayServer, SessionInfo};
