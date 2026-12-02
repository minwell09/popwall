use super::{OutputInfo, WallpaperBackend};
use anyhow::{anyhow, Context, Result};
use tracing::{info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::shape;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

#[derive(Debug, Clone)]
struct X11Monitor {
    name: String,
    x: i16,
    y: i16,
    width: u32,
    height: u32,
}

pub struct X11Backend {
    conn: RustConnection,
    window: Window,
    gc: Gcontext,
    depth: u8,
    monitors: Vec<X11Monitor>,
}

fn detect_x11_monitors(
    conn: &RustConnection,
    root: Window,
    fallback_w: u32,
    fallback_h: u32,
) -> Vec<X11Monitor> {
    // Prefer RandR 1.5+ GetMonitors (handles logical monitors & HiDPI cleanly)
    if let Ok(cookie) = randr::get_monitors(conn, root, true) {
        if let Ok(reply) = cookie.reply() {
            let mut monitors = Vec::new();
            for (idx, mon) in reply.monitors.into_iter().enumerate() {
                if mon.width == 0 || mon.height == 0 {
                    continue;
                }
                let name = conn
                    .get_atom_name(mon.name)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .and_then(|r| String::from_utf8(r.name).ok())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("X11-MONITOR-{idx}"));
                monitors.push(X11Monitor {
                    name,
                    x: mon.x,
                    y: mon.y,
                    width: mon.width as u32,
                    height: mon.height as u32,
                });
            }
            if !monitors.is_empty() {
                info!(
                    "Detected {} X11 RandR monitor(s): {:?}",
                    monitors.len(),
                    monitors
                        .iter()
                        .map(|m| format!("{} ({}x{}+{}+{})", m.name, m.width, m.height, m.x, m.y))
                        .collect::<Vec<_>>()
                );
                return monitors;
            }
        }
    }

    // Fallback: RandR 1.3 CRTC enumeration
    if let Ok(cookie) = randr::get_screen_resources_current(conn, root) {
        if let Ok(res) = cookie.reply() {
            let mut monitors = Vec::new();
            for (idx, crtc) in res.crtcs.into_iter().enumerate() {
                if let Ok(c) = randr::get_crtc_info(conn, crtc, res.config_timestamp) {
                    if let Ok(info) = c.reply() {
                        if info.width > 0 && info.height > 0 && !info.outputs.is_empty() {
                            monitors.push(X11Monitor {
                                name: format!("X11-CRTC-{idx}"),
                                x: info.x,
                                y: info.y,
                                width: info.width as u32,
                                height: info.height as u32,
                            });
                        }
                    }
                }
            }
            if !monitors.is_empty() {
                info!("Detected {} X11 CRTC monitor(s)", monitors.len());
                return monitors;
            }
        }
    }

    warn!(
        "RandR monitor detection unavailable; falling back to single virtual screen {}x{}",
        fallback_w, fallback_h
    );
    vec![X11Monitor {
        name: "X11-SCREEN-0".to_string(),
        x: 0,
        y: 0,
        width: fallback_w,
        height: fallback_h,
    }]
}

impl X11Backend {
    pub fn connect() -> Result<Self> {
        let (conn, screen_num) = RustConnection::connect(None)
            .context("failed to connect to X11 display (is DISPLAY set?)")?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let width = screen.width_in_pixels as u32;
        let height = screen.height_in_pixels as u32;
        let depth = screen.root_depth;
        let monitors = detect_x11_monitors(&conn, root, width, height);

        let window = conn.generate_id()?;
        let win_aux = CreateWindowAux::new()
            .background_pixel(screen.black_pixel)
            .event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY);

        conn.create_window(
            depth,
            window,
            root,
            0,
            0,
            width as u16,
            height as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &win_aux,
        )?;

        // Configure EWMH desktop window hints so GNOME / Pop Shell keeps it behind all windows.
        let intern =
            |name: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };

        let wm_type = intern(b"_NET_WM_WINDOW_TYPE")?;
        let wm_type_desktop = intern(b"_NET_WM_WINDOW_TYPE_DESKTOP")?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            wm_type,
            AtomEnum::ATOM,
            &[wm_type_desktop],
        )?;

        let wm_state = intern(b"_NET_WM_STATE")?;
        let state_below = intern(b"_NET_WM_STATE_BELOW")?;
        let state_skip_taskbar = intern(b"_NET_WM_STATE_SKIP_TASKBAR")?;
        let state_skip_pager = intern(b"_NET_WM_STATE_SKIP_PAGER")?;
        let state_sticky = intern(b"_NET_WM_STATE_STICKY")?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            wm_state,
            AtomEnum::ATOM,
            &[
                state_below,
                state_skip_taskbar,
                state_skip_pager,
                state_sticky,
            ],
        )?;

        // Visible on all workspaces (0xFFFF_FFFF)
        let wm_desktop = intern(b"_NET_WM_DESKTOP")?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            wm_desktop,
            AtomEnum::CARDINAL,
            &[0xFFFF_FFFF],
        )?;

        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"PopWall Live Wallpaper",
        )?;

        // Never accept keyboard focus (ICCCM WM_HINTS: InputHint = 1, input = 0)
        conn.change_property32(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &[1, 0, 0, 0, 0, 0, 0, 0, 0],
        )?;

        // Set an empty XShape INPUT region so all mouse clicks (left/right/drag) pass
        // straight through to GNOME Shell / Desktop Icons underneath.
        if let Err(err) = shape::rectangles(
            &conn,
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        ) {
            warn!("XShape input pass-through unavailable: {err}");
        }

        let gc = conn.generate_id()?;
        conn.create_gc(gc, window, &CreateGCAux::new())?;

        conn.map_window(window)?;
        conn.configure_window(
            window,
            &ConfigureWindowAux::new().stack_mode(StackMode::BELOW),
        )?;
        conn.flush()?;

        Ok(Self {
            conn,
            window,
            gc,
            depth,
            monitors,
        })
    }
}

impl WallpaperBackend for X11Backend {
    fn name(&self) -> &'static str {
        "x11-desktop-window (GNOME / Pop Shell)"
    }

    fn outputs(&self) -> Vec<OutputInfo> {
        self.monitors
            .iter()
            .map(|m| OutputInfo {
                name: m.name.clone(),
                width: m.width,
                height: m.height,
            })
            .collect()
    }

    fn present_frame(
        &mut self,
        output_idx: usize,
        bgrx: &[u8],
        width: u32,
        height: u32,
    ) -> Result<()> {
        let Some(mon) = self.monitors.get(output_idx) else {
            return Ok(());
        };
        let expected = (width as usize) * (height as usize) * 4;
        if bgrx.len() < expected {
            return Err(anyhow!(
                "X11 frame buffer too small: got {}, expected {expected}",
                bgrx.len()
            ));
        }

        // Upload in horizontal strips at this monitor's (x, y) offset on the virtual desktop.
        let row_bytes = (width as usize) * 4;
        let max_rows_per_chunk = (256 * 1024 / row_bytes.max(1)).clamp(1, 64);

        let mut y = 0usize;
        while y < height as usize {
            let chunk_rows = max_rows_per_chunk.min(height as usize - y);
            let start = y * row_bytes;
            let end = (y + chunk_rows) * row_bytes;
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                self.gc,
                width as u16,
                chunk_rows as u16,
                mon.x,
                mon.y.saturating_add(y as i16),
                0,
                self.depth,
                &bgrx[start..end],
            )?;
            y += chunk_rows;
        }
        self.conn.flush()?;
        Ok(())
    }

    fn poll_events(&mut self) -> Result<()> {
        while self.conn.poll_for_event()?.is_some() {}
        Ok(())
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.flush();
    }
}
