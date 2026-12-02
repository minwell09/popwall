#!/usr/bin/env bash
set -euo pipefail

# PopWall installer for Pop!_OS 22.04 (GNOME/X11) & Pop!_OS 24.04 (COSMIC/Wayland)

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
SYSTEMD_DIR="${HOME}/.config/systemd/user"

# Load Rust/Cargo into PATH if installed via rustup
if ! command -v cargo >/dev/null 2>&1; then
    if [ -f "${HOME}/.cargo/env" ]; then
        # shellcheck source=/dev/null
        source "${HOME}/.cargo/env"
    elif [ -d "${HOME}/.cargo/bin" ]; then
        export PATH="${HOME}/.cargo/bin:${PATH}"
    fi
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "Error: 'cargo' (Rust toolchain) is not installed or not in PATH." >&2
    echo "Install Rust first with:" >&2
    echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y" >&2
    echo "  source \"\$HOME/.cargo/env\"" >&2
    exit 1
fi

echo "==> Building PopWall in release mode..."
cd "${REPO_ROOT}"
cargo build --release --workspace

echo "==> Installing binaries to ${BIN_DIR}..."
mkdir -p "${BIN_DIR}" "${APP_DIR}" "${SYSTEMD_DIR}"
install -m 755 target/release/popwall "${BIN_DIR}/popwall"
install -m 755 target/release/popwall-daemon "${BIN_DIR}/popwall-daemon"
install -m 755 target/release/popwall-gui "${BIN_DIR}/popwall-gui"

echo "==> Installing desktop entry and systemd user service..."
install -m 644 packaging/popwall.desktop "${APP_DIR}/popwall.desktop"
install -m 644 packaging/popwall-daemon.service "${SYSTEMD_DIR}/popwall-daemon.service"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${APP_DIR}" || true
fi

echo ""
echo "PopWall installed successfully!"
echo "Make sure ${BIN_DIR} is in your PATH."
echo ""
echo "Quick start:"
echo "  popwall-gui                       # Open the desktop app"
echo "  popwall set /path/to/demo.gif     # Set a GIF wallpaper via CLI"
echo "  popwall autostart enable          # Start automatically on Pop!_OS login"
