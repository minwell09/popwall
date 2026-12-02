use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayServer {
    Wayland,
    X11,
    Unknown,
}

impl std::fmt::Display for DisplayServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DisplayServer::Wayland => write!(f, "Wayland"),
            DisplayServer::X11 => write!(f, "X11"),
            DisplayServer::Unknown => write!(f, "Unknown"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesktopEnvironment {
    Cosmic,
    PopGnome,
    Other,
}

impl std::fmt::Display for DesktopEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DesktopEnvironment::Cosmic => write!(f, "COSMIC (Pop!_OS 24.04+)"),
            DesktopEnvironment::PopGnome => write!(f, "GNOME / Pop Shell (Pop!_OS 22.04)"),
            DesktopEnvironment::Other => write!(f, "Linux Desktop"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub os_pretty_name: String,
    pub display_server: DisplayServer,
    pub desktop: DesktopEnvironment,
    pub on_battery: bool,
}

impl SessionInfo {
    pub fn detect() -> Self {
        let os_pretty_name = read_os_pretty_name().unwrap_or_else(|| "Linux".to_string());
        let display_server = detect_display_server();
        let desktop = detect_desktop_environment();
        let on_battery = is_on_battery();

        Self {
            os_pretty_name,
            display_server,
            desktop,
            on_battery,
        }
    }
}

pub fn detect_display_server() -> DisplayServer {
    let session_type = std::env::var("XDG_SESSION_TYPE")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if session_type == "wayland" || std::env::var("WAYLAND_DISPLAY").is_ok() {
        return DisplayServer::Wayland;
    }
    if session_type == "x11" || std::env::var("DISPLAY").is_ok() {
        return DisplayServer::X11;
    }
    DisplayServer::Unknown
}

pub fn detect_desktop_environment() -> DesktopEnvironment {
    let current = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let session = std::env::var("DESKTOP_SESSION")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let combined = format!("{current}:{session}");

    if combined.contains("cosmic") {
        DesktopEnvironment::Cosmic
    } else if combined.contains("pop") || combined.contains("gnome") {
        DesktopEnvironment::PopGnome
    } else {
        DesktopEnvironment::Other
    }
}

pub fn read_os_pretty_name() -> Option<String> {
    let content = fs::read_to_string("/etc/os-release").ok()?;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
            return Some(rest.trim_matches('"').to_string());
        }
    }
    None
}

/// Returns true if the system is currently running on battery power (discharging).
pub fn is_on_battery() -> bool {
    let power_supply = Path::new("/sys/class/power_supply");
    let Ok(entries) = fs::read_dir(power_supply) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let kind = fs::read_to_string(path.join("type")).unwrap_or_default();
        if kind.trim().eq_ignore_ascii_case("Battery") {
            let status = fs::read_to_string(path.join("status")).unwrap_or_default();
            if status.trim().eq_ignore_ascii_case("Discharging") {
                return true;
            }
        }
    }
    false
}
