use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse config TOML: {0}")]
    Deserialize(#[from] toml::de::Error),
    #[error("failed to serialize config TOML: {0}")]
    Serialize(#[from] toml::ser::Error),
}

/// How the GIF should be scaled onto a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScaleMode {
    /// Scale while preserving aspect ratio, cropping edges so the screen is completely filled.
    #[default]
    Fill,
    /// Scale while preserving aspect ratio, letterboxing with `background_color` if needed.
    Fit,
    /// Stretch to exact monitor dimensions without preserving aspect ratio.
    Stretch,
    /// Render at native GIF resolution centered on screen.
    Center,
}

impl ScaleMode {
    pub fn all() -> &'static [ScaleMode] {
        &[
            ScaleMode::Fill,
            ScaleMode::Fit,
            ScaleMode::Stretch,
            ScaleMode::Center,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            ScaleMode::Fill => "Fill (Crop)",
            ScaleMode::Fit => "Fit (Letterbox)",
            ScaleMode::Stretch => "Stretch",
            ScaleMode::Center => "Center",
        }
    }
}

impl std::fmt::Display for ScaleMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScaleMode::Fill => write!(f, "fill"),
            ScaleMode::Fit => write!(f, "fit"),
            ScaleMode::Stretch => write!(f, "stretch"),
            ScaleMode::Center => write!(f, "center"),
        }
    }
}

impl std::str::FromStr for ScaleMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fill" | "crop" => Ok(ScaleMode::Fill),
            "fit" | "contain" => Ok(ScaleMode::Fit),
            "stretch" => Ok(ScaleMode::Stretch),
            "center" => Ok(ScaleMode::Center),
            other => Err(format!(
                "invalid scale mode '{other}' (expected: fill, fit, stretch, center)"
            )),
        }
    }
}

/// Resource / decode resolution preset for live wallpapers.
/// Lower resolutions dramatically cut CPU decode, pipe I/O, RAM, and compositor load
/// while GPU XRender bilinear scaling keeps wallpapers smooth on high-DPI displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum QualityPreset {
    /// Max 960x540 decode (~2.0 MiB/frame) — lowest CPU, GPU, and RAM usage.
    Eco,
    /// Max 1280x720 decode (~3.6 MiB/frame) — best balance of sharpness and low resource use.
    #[default]
    Balanced,
    /// Max 1920x1080 decode (~8.3 MiB/frame) — sharpest detail, higher CPU/RAM usage.
    High,
}

impl QualityPreset {
    pub fn all() -> &'static [QualityPreset] {
        &[
            QualityPreset::Eco,
            QualityPreset::Balanced,
            QualityPreset::High,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            QualityPreset::Eco => "Eco (540p — Lowest CPU/RAM)",
            QualityPreset::Balanced => "Balanced (720p — Recommended)",
            QualityPreset::High => "High (1080p)",
        }
    }

    /// Maximum `(width, height)` decoded by `ffmpeg` or cached in hardware-scaled GIF mode.
    pub fn max_decode_dims(self) -> (u32, u32) {
        match self {
            QualityPreset::Eco => (960, 540),
            QualityPreset::Balanced => (1280, 720),
            QualityPreset::High => (1920, 1080),
        }
    }
}

impl std::fmt::Display for QualityPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QualityPreset::Eco => write!(f, "eco"),
            QualityPreset::Balanced => write!(f, "balanced"),
            QualityPreset::High => write!(f, "high"),
        }
    }
}

impl std::str::FromStr for QualityPreset {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "eco" | "low" | "540p" => Ok(QualityPreset::Eco),
            "balanced" | "medium" | "med" | "720p" => Ok(QualityPreset::Balanced),
            "high" | "1080p" => Ok(QualityPreset::High),
            other => Err(format!(
                "invalid quality preset '{other}' (expected: eco, balanced, high)"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Currently active GIF wallpaper path.
    pub current_wallpaper: Option<PathBuf>,
    /// How to scale the GIF to the monitor.
    pub scale_mode: ScaleMode,
    /// Playback speed multiplier (e.g. 1.0 = normal, 0.5 = half speed, 2.0 = double speed).
    pub speed: f32,
    /// Optional FPS cap (0 = use GIF's native frame delays).
    pub max_fps: u32,
    /// Decode resolution preset controlling CPU/RAM/GPU usage.
    pub quality: QualityPreset,
    /// Automatically pause animation when running on battery power.
    pub pause_on_battery: bool,
    /// Automatically pause animation when fullscreen/maximized windows cover all monitors.
    pub pause_when_occluded: bool,
    /// Background fill color [R, G, B] used for Fit/Center modes.
    pub background_color: [u8; 3],
    /// Optional backend override: "auto", "wayland", "x11", or "headless".
    pub backend: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            current_wallpaper: None,
            scale_mode: ScaleMode::Fill,
            speed: 1.0,
            max_fps: 24,
            quality: QualityPreset::Balanced,
            pause_on_battery: true,
            pause_when_occluded: true,
            background_color: [18, 20, 24],
            backend: "auto".to_string(),
        }
    }
}

impl Config {
    pub fn config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("popwall")
    }

    pub fn config_path() -> PathBuf {
        Self::config_dir().join("config.toml")
    }

    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(&Self::config_path())
    }

    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = fs::read_to_string(path)?;
        let mut cfg: Config = toml::from_str(&content)?;
        cfg.sanitize();
        Ok(cfg)
    }

    pub fn save(&self) -> Result<(), ConfigError> {
        self.save_to(&Self::config_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut cloned = self.clone();
        cloned.sanitize();
        let serialized = toml::to_string_pretty(&cloned)?;
        fs::write(path, serialized)?;
        Ok(())
    }

    pub fn sanitize(&mut self) {
        if !self.speed.is_finite() || self.speed <= 0.05 {
            self.speed = 1.0;
        }
        self.speed = self.speed.clamp(0.1, 4.0);
        if self.max_fps > 120 {
            self.max_fps = 120;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_config() {
        let dir = std::env::temp_dir().join("popwall_test_cfg");
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");

        let cfg = Config {
            current_wallpaper: Some(PathBuf::from("/tmp/demo.gif")),
            scale_mode: ScaleMode::Fit,
            speed: 1.5,
            max_fps: 24,
            quality: QualityPreset::Eco,
            pause_on_battery: false,
            pause_when_occluded: true,
            background_color: [10, 20, 30],
            backend: "wayland".into(),
        };
        cfg.save_to(&path).unwrap();
        let loaded = Config::load_from(&path).unwrap();
        assert_eq!(loaded.current_wallpaper, cfg.current_wallpaper);
        assert_eq!(loaded.scale_mode, ScaleMode::Fit);
        assert!((loaded.speed - 1.5).abs() < f32::EPSILON);
        assert_eq!(loaded.max_fps, 24);
        assert!(!loaded.pause_on_battery);

        let _ = fs::remove_dir_all(&dir);
    }
}
