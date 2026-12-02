# Contributing to PopWall

Thank you for your interest in contributing to **PopWall**!

## Development Setup

PopWall is written in 100% pure Rust (no C `-dev` headers required for Wayland, X11, or GIF decoding):

```bash
# Run unit tests
cargo test --workspace

# Run clippy & formatter
cargo fmt --all
cargo clippy --workspace --all-targets

# Test the daemon without a display server (headless mode)
POPWALL_BACKEND=headless cargo run -p popwall-daemon
```

## Architecture Overview

- `crates/popwall-core`: GIF frame decoding & scaling (`gif_engine`), TOML config (`config`), local library (`library`), Unix-socket IPC (`ipc`), XDG autostart (`autostart`), and Pop!_OS session/battery detection (`session`).
- `crates/popwall-daemon`: Background renderer with auto-detected backends:
  - `wayland.rs`: Pure-Rust Wayland `zwlr_layer_shell_v1` (`Layer::Background`) with double-buffered `wl_shm` for **Pop!_OS 24.04+ (COSMIC)**.
  - `x11.rs`: Pure-Rust X11 `_NET_WM_WINDOW_TYPE_DESKTOP` window for **Pop!_OS 22.04 (GNOME / Pop Shell)**.
- `crates/popwall-cli`: `popwall` CLI client.
- `crates/popwall-gui`: Native desktop GUI built with `egui` / `eframe`.

## Pull Request Checklist

1. Run `cargo fmt --all`.
2. Run `cargo clippy --workspace --all-targets -- -D warnings`.
3. Run `cargo test --workspace`.
4. Keep changes focused and documented.
