# PopWall

**PopWall** is a lightweight, open-source **live GIF & Video wallpaper engine** built in pure Rust for **Pop!_OS** — supporting both **Pop!_OS 24.04+ (COSMIC Desktop / Wayland)** and **Pop!_OS 22.04 (GNOME / Pop Shell / X11)**.

---

## Features

- **GIF & Video Wallpapers**:
  - **GIF (`.gif`)**: Pure-Rust streaming decoder with **zero-allocation lossless LZ4 in-RAM caching** (cuts RAM usage by **5x–15x** with zero quality loss and <1ms decompression). Huge GIFs exceeding the 96 MiB RAM budget automatically switch to **1-frame-at-a-time streaming mode**.
  - **Video (`.mp4`, `.webm`, `.mkv`, `.mov`, `.m4v`, `.avi`, `.ogv`)**: Hardware-accelerated streaming (`ffmpeg -hwaccel auto`, with automatic software fallback) keeping only **1 frame in RAM** at any time (~8 MiB at 1080p) regardless of video length or 4K resolution.
  - **Multi-Monitor Deduplication**: Identical monitor resolutions share a single LZ4 cache or `ffmpeg` pipeline.
- **Dual Pop!_OS Display Support**:
  - **Pop!_OS 24.04+ (COSMIC / Wayland)**: Native `zwlr_layer_shell_v1` (`Layer::Background`) with double-buffered `wl_shm` and multi-monitor support.
  - **Pop!_OS 22.04 (GNOME / Pop Shell / X11)**: Native X11 `_NET_WM_WINDOW_TYPE_DESKTOP` surface pinned behind all windows across all workspaces.
- **Native Desktop GUI (`popwall-gui`)**: COSMIC-inspired dark interface with low-RAM single-texture animated GIF & video clip preview, drag-and-drop import, library management, scaling modes, speed/FPS controls, and autostart toggle.
- **CLI (`popwall`) + Background Daemon (`popwall-daemon`)**: Scriptable Unix-socket IPC (`set`, `pause`, `resume`, `stop`, `status`, `library`, `autostart`).
- **Battery Friendly**: Optional FPS cap and automatic pause when your laptop is running on battery power.

---

## Installation (Pop!_OS)

Make sure you have Rust installed (`curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`).
For **video wallpapers** (`.mp4`, `.webm`, `.mkv`, `.mov`), install `ffmpeg` (optional for GIF-only usage):

```bash
sudo apt install ffmpeg
```

Then build and install PopWall:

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

Drag and drop any `.gif`, `.mp4`, `.webm`, `.mkv`, or `.mov` file onto the window (or click **+ Import**), adjust scale mode / speed / FPS, and click **Apply Live Wallpaper**.

### CLI

```bash
# Set a GIF or Video directly (auto-starts the background daemon)
popwall set ~/Pictures/cyberpunk.gif --scale fill --fps 30 --speed 1.0
popwall set ~/Videos/neon-city.mp4 --scale fill --fps 30

# Manage your local wallpaper library
popwall library add ~/Downloads/rain.mp4
popwall library list
popwall set rain

# Control playback & inspect live RAM cache usage
popwall status
popwall pause
popwall resume
popwall stop

# Auto-start on login (works on both COSMIC and GNOME)
popwall autostart enable
popwall autostart status

# Inspect detected Pop!_OS session, ffmpeg availability & paths
popwall info
```

### Scaling Modes

| Mode | Behavior |
| --- | --- |
| `fill` (default) | Preserves aspect ratio and crops edges to fill the entire screen |
| `fit` | Preserves aspect ratio with letterbox background color |
| `stretch` | Stretches to exact monitor dimensions |
| `center` | Renders at native resolution centered on screen |

---

## Configuration & Paths

- Config file: `~/.config/popwall/config.toml`
- Media library: `~/.local/share/popwall/wallpapers/`
- Autostart entry: `~/.config/autostart/popwall-daemon.desktop`
- IPC socket: `$XDG_RUNTIME_DIR/popwall.sock`

---

## License

Licensed under the [MIT License](LICENSE-MIT).
