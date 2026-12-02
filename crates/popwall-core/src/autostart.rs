use std::fs;
use std::path::PathBuf;

const DESKTOP_FILENAME: &str = "popwall-daemon.desktop";

pub fn autostart_file_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("autostart")
        .join(DESKTOP_FILENAME)
}

pub fn is_enabled() -> bool {
    autostart_file_path().exists()
}

pub fn enable(daemon_exec: Option<&str>) -> std::io::Result<PathBuf> {
    let path = autostart_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let exec = daemon_exec.unwrap_or("popwall-daemon");
    let content = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=PopWall Live Wallpaper Daemon\n\
         Comment=Render animated GIF wallpapers on Pop!_OS (COSMIC & GNOME)\n\
         Exec={exec}\n\
         Terminal=false\n\
         NoDisplay=true\n\
         X-GNOME-Autostart-enabled=true\n"
    );
    fs::write(&path, content)?;
    Ok(path)
}

pub fn disable() -> std::io::Result<bool> {
    let path = autostart_file_path();
    if path.exists() {
        fs::remove_file(&path)?;
        Ok(true)
    } else {
        Ok(false)
    }
}
