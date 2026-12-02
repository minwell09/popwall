use super::{OutputInfo, WallpaperBackend};
use anyhow::{anyhow, Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub struct X11Backend {
    conn: RustConnection,
    window: Window,
    gc: Gcontext,
    depth: u8,
    width: u32,
    height: u32,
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
            width,
            height,
        })
    }
}

impl WallpaperBackend for X11Backend {
    fn name(&self) -> &'static str {
        "x11-desktop-window (GNOME / Pop Shell)"
    }

    fn outputs(&self) -> Vec<OutputInfo> {
        vec![OutputInfo {
            name: "X11-SCREEN-0".to_string(),
            width: self.width,
            height: self.height,
        }]
    }

    fn present_frame(
        &mut self,
        output_idx: usize,
        bgrx: &[u8],
        width: u32,
        height: u32,
    ) -> Result<()> {
        if output_idx != 0 {
            return Ok(());
        }
        let expected = (width as usize) * (height as usize) * 4;
        if bgrx.len() < expected {
            return Err(anyhow!(
                "X11 frame buffer too small: got {}, expected {expected}",
                bgrx.len()
            ));
        }

        // Upload in horizontal strips to stay safely below X11 maximum request size.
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
                0,
                y as i16,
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
        while let Some(event) = self.conn.poll_for_event()? {
            if let x11rb::protocol::Event::ConfigureNotify(ev) = event {
                if ev.width > 0 && ev.height > 0 {
                    self.width = ev.width as u32;
                    self.height = ev.height as u32;
                }
            }
        }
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
