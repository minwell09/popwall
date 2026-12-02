# PopWall

**PopWall** is a lightweight, open-source **live GIF wallpaper engine** built in pure Rust for **Pop!_OS** — supporting both **Pop!_OS 24.04+ (COSMIC Desktop / Wayland)** and **Pop!_OS 22.04 (GNOME / Pop Shell / X11)**.

---

## Features

- **Dual Pop!_OS Display Support**:
  - **Pop!_OS 24.04+ (COSMIC / Wayland)**: Native `zwlr_layer_shell_v1` (`Layer::Background`) with double-buffered `wl_shm` and multi-monitor support.
  - **Pop!_OS 22.04 (GNOME / Pop Shell / X11)**: Native X11 `_NET_WM_WINDOW_TYPE_DESKTOP` surface pinned behind all windows across all workspaces.
- **Native Desktop GUI (`popwall-gui`)**: COSMIC-inspired dark interface with live animated GIF preview, drag-and-drop import, library management, scaling modes, speed/FPS controls, and autostart toggle.
- **CLI (`popwall`) + Background Daemon (`popwall-daemon`)**: Scriptable Unix-socket IPC (`set`, `pause`, `resume`, `stop`, `status`, `library`, `autostart`).
- **Battery Friendly**: Optional FPS cap and automatic pause when your laptop is running on battery power.
- **Zero C `-dev` Dependencies**: Pure Rust GIF decoding, Wayland client, X11 client, and GUI.

---

## Installation (Pop!_OS)

Make sure you have Rust installed (`curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`), then run:

```bash
git clone https://github.com/minwell09/popwall.git
cd popwall
chmod +x packaging/install.sh
./packaging/install.sh
```

This installs `popwall`, `popwall-daemon`, and `popwall-gui` to `~/.local/bin`, adds a launcher icon to your Applications menu, and installs a `systemd --user` unit.

---

## Usage

### Desktop GUI

Launch **PopWall** from the Pop!_OS Launcher (`Super` -> `PopWall`) or run:

```bash
popwall-gui
```

Drag and drop any `.gif` onto the window (or click **+ Import GIF**), adjust scale mode / speed / FPS, and click **Apply Live Wallpaper**.

### CLI

```bash
# Set a GIF directly (auto-starts the background daemon)
popwall set ~/Pictures/cyberpunk.gif --scale fill --fps 30 --speed 1.0

# Manage your local GIF library
popwall library add ~/Downloads/rain.gif
popwall library list
popwall set rain

# Control playback
popwall pause
popwall resume
popwall status
popwall stop

# Auto-start on login (works on both COSMIC and GNOME)
popwall autostart enable
popwall autostart status

# Inspect detected Pop!_OS session & paths
popwall info
```

### Scaling Modes

| Mode | Behavior |
| --- | --- |
| `fill` (default) | Preserves aspect ratio and crops edges to fill the entire screen |
| `fit` | Preserves aspect ratio with letterbox background color |
| `stretch` | Stretches to exact monitor dimensions |
| `center` | Renders at native GIF resolution centered on screen |

---

## Configuration & Paths

- Config file: `~/.config/popwall/config.toml`
- GIF library: `~/.local/share/popwall/wallpapers/`
- Autostart entry: `~/.config/autostart/popwall-daemon.desktop`
- IPC socket: `$XDG_RUNTIME_DIR/popwall.sock`

---

## License

Licensed under the [MIT License](LICENSE-MIT).
