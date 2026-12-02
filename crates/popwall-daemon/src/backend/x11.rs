use super::{OutputInfo, WallpaperBackend};
use anyhow::{anyhow, Context, Result};
use memmap2::MmapMut;
use popwall_core::config::ScaleMode;
use std::fs::File;
use std::os::unix::io::OwnedFd;
use std::time::{Duration, Instant};
use tempfile::tempfile;
use tracing::{info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::render;
use x11rb::protocol::shape;
use x11rb::protocol::shm;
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

struct ShmSlot {
    _file: File,
    mmap: MmapMut,
    seg: shm::Seg,
    byte_len: usize,
}

struct RenderState {
    pict_format: render::Pictformat,
    win_pic: render::Picture,
    src_pixmap: Option<(Pixmap, render::Picture, u32, u32)>,
}

struct OcclusionAtoms {
    client_list: Atom,
    current_desktop: Atom,
    wm_desktop: Atom,
    wm_state: Atom,
    state_hidden: Atom,
    wm_window_type: Atom,
    type_desktop: Atom,
    type_dock: Atom,
}

pub struct X11Backend {
    conn: RustConnection,
    root: Window,
    window: Window,
    gc: Gcontext,
    depth: u8,
    monitors: Vec<X11Monitor>,
    /// True when MIT-SHM >= 1.2 (`AttachFd`) is supported by the X server.
    shm_fd_supported: bool,
    shm_slots: [Option<ShmSlot>; 2],
    next_shm_slot: usize,
    /// Optional XRender state for GPU-accelerated scaling.
    render: Option<RenderState>,
    /// Cached EWMH atoms for occlusion detection.
    occlusion_atoms: OcclusionAtoms,
    last_occlusion_check: Instant,
    cached_occluded: bool,
    monitor_occluded: Vec<bool>,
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

fn init_xrender(
    conn: &RustConnection,
    screen_num: usize,
    root_visual: Visualid,
    window: Window,
) -> Option<RenderState> {
    let formats = render::query_pict_formats(conn).ok()?.reply().ok()?;
    let screen = formats.screens.get(screen_num)?;
    let mut pict_format = None;
    'outer: for depth in &screen.depths {
        for visual in &depth.visuals {
            if visual.visual == root_visual {
                pict_format = Some(visual.format);
                break 'outer;
            }
        }
    }
    let pict_format = pict_format?;
    let win_pic = conn.generate_id().ok()?;
    render::create_picture(
        conn,
        win_pic,
        window,
        pict_format,
        &render::CreatePictureAux::new(),
    )
    .ok()?;
    Some(RenderState {
        pict_format,
        win_pic,
        src_pixmap: None,
    })
}

fn check_shm_fd_support(conn: &RustConnection) -> bool {
    match shm::query_version(conn).map(|c| c.reply()) {
        Ok(Ok(reply)) => {
            let ok =
                reply.major_version > 1 || (reply.major_version == 1 && reply.minor_version >= 2);
            if ok {
                info!(
                    "X11 MIT-SHM {}.{} enabled (zero-copy frame uploads)",
                    reply.major_version, reply.minor_version
                );
            }
            ok
        }
        _ => false,
    }
}

/// Compute destination rect `(ox, oy, rw, rh)` and source crop `(crop_x, crop_y, crop_w, crop_h)`
/// matching PopWall's `ScaleMode`.
fn compute_scale_layout(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    scale_mode: ScaleMode,
) -> (u32, u32, u32, u32, u32, u32, u32, u32) {
    let src_w = src_w.max(1);
    let src_h = src_h.max(1);
    let dst_w = dst_w.max(1);
    let dst_h = dst_h.max(1);

    match scale_mode {
        ScaleMode::Stretch => (0, 0, dst_w, dst_h, 0, 0, src_w, src_h),
        ScaleMode::Fill => {
            let scale = (dst_w as f64 / src_w as f64).max(dst_h as f64 / src_h as f64);
            let vis_src_w = ((dst_w as f64 / scale).round() as u32).clamp(1, src_w);
            let vis_src_h = ((dst_h as f64 / scale).round() as u32).clamp(1, src_h);
            let cx = (src_w.saturating_sub(vis_src_w)) / 2;
            let cy = (src_h.saturating_sub(vis_src_h)) / 2;
            (0, 0, dst_w, dst_h, cx, cy, vis_src_w, vis_src_h)
        }
        ScaleMode::Fit => {
            let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
            let rw = ((src_w as f64 * scale).round() as u32).clamp(1, dst_w);
            let rh = ((src_h as f64 * scale).round() as u32).clamp(1, dst_h);
            let ox = (dst_w - rw) / 2;
            let oy = (dst_h - rh) / 2;
            (ox, oy, rw, rh, 0, 0, src_w, src_h)
        }
        ScaleMode::Center => {
            let rw = src_w.min(dst_w);
            let rh = src_h.min(dst_h);
            let ox = (dst_w - rw) / 2;
            let oy = (dst_h - rh) / 2;
            let cx = (src_w - rw) / 2;
            let cy = (src_h - rh) / 2;
            (ox, oy, rw, rh, cx, cy, rw, rh)
        }
    }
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
        let root_visual = screen.root_visual;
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
            root_visual,
            &win_aux,
        )?;

        // Configure EWMH desktop window hints so GNOME / Pop Shell keeps it behind all windows.
        let intern =
            |name: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };

        let wm_type = intern(b"_NET_WM_WINDOW_TYPE")?;
        let wm_type_desktop = intern(b"_NET_WM_WINDOW_TYPE_DESKTOP")?;
        let wm_type_dock = intern(b"_NET_WM_WINDOW_TYPE_DOCK")?;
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
        let state_hidden = intern(b"_NET_WM_STATE_HIDDEN")?;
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

        let client_list = intern(b"_NET_CLIENT_LIST")?;
        let current_desktop = intern(b"_NET_CURRENT_DESKTOP")?;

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

        let shm_fd_supported = check_shm_fd_support(&conn);
        let render = init_xrender(&conn, screen_num, root_visual, window);
        if render.is_some() {
            info!("X11 XRender GPU scaling enabled");
        }

        conn.map_window(window)?;
        conn.configure_window(
            window,
            &ConfigureWindowAux::new().stack_mode(StackMode::BELOW),
        )?;
        conn.flush()?;

        let occlusion_atoms = OcclusionAtoms {
            client_list,
            current_desktop,
            wm_desktop,
            wm_state,
            state_hidden,
            wm_window_type: wm_type,
            type_desktop: wm_type_desktop,
            type_dock: wm_type_dock,
        };

        let monitor_count = monitors.len();
        Ok(Self {
            conn,
            root,
            window,
            gc,
            depth,
            monitors,
            shm_fd_supported,
            shm_slots: [None, None],
            next_shm_slot: 0,
            render,
            occlusion_atoms,
            last_occlusion_check: Instant::now() - Duration::from_secs(10),
            cached_occluded: false,
            monitor_occluded: vec![false; monitor_count],
        })
    }

    /// Upload a BGRX8888 image to `drawable` at `(dst_x, dst_y)` using MIT-SHM when available,
    /// falling back to chunked `put_image` over the X11 socket.
    fn upload_bgrx(
        &mut self,
        drawable: Drawable,
        bgrx: &[u8],
        width: u32,
        height: u32,
        dst_x: i16,
        dst_y: i16,
    ) -> Result<()> {
        let expected = (width as usize) * (height as usize) * 4;
        if bgrx.len() < expected {
            return Err(anyhow!(
                "X11 frame buffer too small: got {}, expected {expected}",
                bgrx.len()
            ));
        }

        if self.shm_fd_supported {
            match self.upload_bgrx_shm(drawable, &bgrx[..expected], width, height, dst_x, dst_y) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    warn!("MIT-SHM upload failed ({err}); falling back to socket put_image");
                    self.shm_fd_supported = false;
                }
            }
        }

        // Fallback: upload in horizontal strips over the X11 socket.
        let row_bytes = (width as usize) * 4;
        let max_rows_per_chunk = (256 * 1024 / row_bytes.max(1)).clamp(1, 64);

        let mut y = 0usize;
        while y < height as usize {
            let chunk_rows = max_rows_per_chunk.min(height as usize - y);
            let start = y * row_bytes;
            let end = (y + chunk_rows) * row_bytes;
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                self.gc,
                width as u16,
                chunk_rows as u16,
                dst_x,
                dst_y.saturating_add(y as i16),
                0,
                self.depth,
                &bgrx[start..end],
            )?;
            y += chunk_rows;
        }
        Ok(())
    }

    fn upload_bgrx_shm(
        &mut self,
        drawable: Drawable,
        bgrx: &[u8],
        width: u32,
        height: u32,
        dst_x: i16,
        dst_y: i16,
    ) -> Result<()> {
        let byte_len = bgrx.len();
        let slot_idx = self.next_shm_slot;
        self.next_shm_slot = 1 - slot_idx;

        let needs_alloc = match self.shm_slots[slot_idx].as_ref() {
            Some(slot) => slot.byte_len < byte_len || slot.byte_len > byte_len.saturating_mul(2),
            None => true,
        };

        if needs_alloc {
            if let Some(old) = self.shm_slots[slot_idx].take() {
                let _ = shm::detach(&self.conn, old.seg);
            }
            // Prefer /dev/shm (RAM tmpfs) to avoid kernel dirty-page SSD writeback on /tmp.
            let file = tempfile::tempfile_in("/dev/shm")
                .or_else(|_| tempfile())
                .context("failed to create X11 SHM tempfile")?;
            file.set_len(byte_len as u64)?;
            let mmap = unsafe { MmapMut::map_mut(&file)? };
            let seg = self.conn.generate_id()?;
            let fd: OwnedFd = file.try_clone()?.into();
            shm::attach_fd(&self.conn, seg, fd, true)?;
            self.shm_slots[slot_idx] = Some(ShmSlot {
                _file: file,
                mmap,
                seg,
                byte_len,
            });
        }

        let slot = self.shm_slots[slot_idx].as_mut().unwrap();
        slot.mmap[..byte_len].copy_from_slice(bgrx);

        shm::put_image(
            &self.conn,
            drawable,
            self.gc,
            width as u16,
            height as u16,
            0,
            0,
            width as u16,
            height as u16,
            dst_x,
            dst_y,
            self.depth,
            ImageFormat::Z_PIXMAP.into(),
            false,
            slot.seg,
            0,
        )?;
        Ok(())
    }

    fn get_cardinal_prop(&self, win: Window, atom: Atom) -> Option<u32> {
        let reply = self
            .conn
            .get_property(false, win, atom, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let val = reply.value32()?.next();
        val
    }

    fn get_atom_list_prop(&self, win: Window, atom: Atom) -> Vec<Atom> {
        self.conn
            .get_property(false, win, atom, AtomEnum::ATOM, 0, 64)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default()
    }

    fn compute_occluded(&mut self) -> bool {
        if self.monitors.is_empty() {
            return false;
        }
        let atoms = &self.occlusion_atoms;
        let current_desktop = self.get_cardinal_prop(self.root, atoms.current_desktop);

        let clients: Vec<Window> = self
            .conn
            .get_property(false, self.root, atoms.client_list, AtomEnum::WINDOW, 0, 512)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();

        if clients.is_empty() {
            self.monitor_occluded.fill(false);
            return false;
        }

        // 16x9 coarse coverage grid per monitor (144 cells in [u64; 3], zero heap allocations).
        // Detects fullscreen, maximized, Pop Shell auto-tiled windows, and overlapping normal windows.
        const GRID_W: usize = 16;
        const GRID_H: usize = 9;
        const TOTAL_CELLS: u32 = (GRID_W * GRID_H) as u32;
        const OCCLUDED_THRESHOLD: u32 = 122; // ~85% of monitor covered (leaves room for GNOME top bar)

        let mut grids: Vec<[u64; 3]> = vec![[0u64; 3]; self.monitors.len()];
        let mut covered = vec![false; self.monitors.len()];

        for win in clients {
            if win == self.window {
                continue;
            }

            if let Some(cur_desk) = current_desktop {
                if let Some(win_desk) = self.get_cardinal_prop(win, atoms.wm_desktop) {
                    if win_desk != cur_desk && win_desk != 0xFFFF_FFFF {
                        continue;
                    }
                }
            }

            let states = self.get_atom_list_prop(win, atoms.wm_state);
            if states.contains(&atoms.state_hidden) {
                continue;
            }

            let types = self.get_atom_list_prop(win, atoms.wm_window_type);
            if types.contains(&atoms.type_desktop) || types.contains(&atoms.type_dock) {
                continue;
            }

            let attrs = match self
                .conn
                .get_window_attributes(win)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                Some(a) => a,
                None => continue,
            };
            if attrs.map_state != MapState::VIEWABLE {
                continue;
            }

            let geom = match self.conn.get_geometry(win).ok().and_then(|c| c.reply().ok()) {
                Some(g) => g,
                None => continue,
            };
            if geom.width < 120 || geom.height < 120 {
                continue;
            }
            let coords = match self
                .conn
                .translate_coordinates(win, self.root, 0, 0)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                Some(c) => c,
                None => continue,
            };

            let wx0 = coords.dst_x as i64;
            let wy0 = coords.dst_y as i64;
            let wx1 = wx0 + geom.width as i64;
            let wy1 = wy0 + geom.height as i64;

            for (idx, mon) in self.monitors.iter().enumerate() {
                if covered[idx] {
                    continue;
                }
                let mx0 = mon.x as i64;
                let my0 = mon.y as i64;
                let mw = mon.width.max(1) as i64;
                let mh = mon.height.max(1) as i64;
                let mx1 = mx0 + mw;
                let my1 = my0 + mh;

                let ix0 = wx0.max(mx0);
                let iy0 = wy0.max(my0);
                let ix1 = wx1.min(mx1);
                let iy1 = wy1.min(my1);
                if ix1 <= ix0 || iy1 <= iy0 {
                    continue;
                }

                // Mark every grid cell whose center lies inside the window's intersection.
                let gx_start = (((ix0 - mx0) * GRID_W as i64) / mw).clamp(0, GRID_W as i64) as usize;
                let gx_end =
                    (((ix1 - mx0) * GRID_W as i64 + mw - 1) / mw).clamp(0, GRID_W as i64) as usize;
                let gy_start = (((iy0 - my0) * GRID_H as i64) / mh).clamp(0, GRID_H as i64) as usize;
                let gy_end =
                    (((iy1 - my0) * GRID_H as i64 + mh - 1) / mh).clamp(0, GRID_H as i64) as usize;

                let grid = &mut grids[idx];
                for gy in gy_start..gy_end {
                    let row_base = gy * GRID_W;
                    for gx in gx_start..gx_end {
                        let bit = row_base + gx;
                        grid[bit / 64] |= 1u64 << (bit % 64);
                    }
                }

                let filled = grid[0].count_ones() + grid[1].count_ones() + grid[2].count_ones();
                if filled >= OCCLUDED_THRESHOLD.min(TOTAL_CELLS) {
                    covered[idx] = true;
                }
            }

            if covered.iter().all(|&c| c) {
                break;
            }
        }

        self.monitor_occluded = covered;
        self.monitor_occluded.iter().all(|&c| c)
    }
}

impl WallpaperBackend for X11Backend {
    fn name(&self) -> &'static str {
        match (self.shm_fd_supported, self.render.is_some()) {
            (true, true) => "x11-desktop-window (MIT-SHM + XRender GPU)",
            (true, false) => "x11-desktop-window (MIT-SHM)",
            (false, true) => "x11-desktop-window (XRender GPU)",
            (false, false) => "x11-desktop-window (GNOME / Pop Shell)",
        }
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

    fn supports_hardware_scaling(&self) -> bool {
        self.render.is_some()
    }

    fn present_frame(
        &mut self,
        output_idx: usize,
        bgrx: &[u8],
        width: u32,
        height: u32,
    ) -> Result<()> {
        if self.monitor_occluded.get(output_idx).copied().unwrap_or(false) {
            return Ok(());
        }
        let Some(mon) = self.monitors.get(output_idx).cloned() else {
            return Ok(());
        };
        self.upload_bgrx(self.window, bgrx, width, height, mon.x, mon.y)?;
        self.conn.flush()?;
        Ok(())
    }

    fn present_frame_scaled_all(
        &mut self,
        bgrx: &[u8],
        width: u32,
        height: u32,
        scale_mode: ScaleMode,
        bg_rgb: [u8; 3],
    ) -> Result<()> {
        let visible_indices: Vec<usize> = (0..self.monitors.len())
            .filter(|&i| !self.monitor_occluded.get(i).copied().unwrap_or(false))
            .collect();
        if visible_indices.is_empty() {
            return Ok(());
        }

        // Single visible monitor with exact 1:1 dimensions: upload directly to desktop window.
        if visible_indices.len() == 1 {
            let mon = &self.monitors[visible_indices[0]];
            if width == mon.width && height == mon.height {
                let (mx, my) = (mon.x, mon.y);
                self.upload_bgrx(self.window, bgrx, width, height, mx, my)?;
                self.conn.flush()?;
                return Ok(());
            }
        }

        // GPU XRender path: upload source frame via MIT-SHM ONCE, then composite onto every
        // visible monitor in a single X11 batch + single flush.
        if self.render.is_some() {
            let (src_pm, src_pic, win_pic) = {
                let render_state = self.render.as_mut().unwrap();
                let needs_pixmap = match render_state.src_pixmap {
                    Some((_, _, pw, ph)) => pw != width || ph != height,
                    None => true,
                };
                if needs_pixmap {
                    if let Some((old_pm, old_pic, _, _)) = render_state.src_pixmap.take() {
                        let _ = render::free_picture(&self.conn, old_pic);
                        let _ = self.conn.free_pixmap(old_pm);
                    }
                    let pm = self.conn.generate_id()?;
                    self.conn.create_pixmap(
                        self.depth,
                        pm,
                        self.window,
                        width as u16,
                        height as u16,
                    )?;
                    let pic = self.conn.generate_id()?;
                    render::create_picture(
                        &self.conn,
                        pic,
                        pm,
                        render_state.pict_format,
                        &render::CreatePictureAux::new(),
                    )?;
                    let _ = render::set_picture_filter(&self.conn, pic, b"bilinear", &[]);
                    render_state.src_pixmap = Some((pm, pic, width, height));
                }
                let (pm, pic, _, _) = render_state.src_pixmap.unwrap();
                (pm, pic, render_state.win_pic)
            };

            self.upload_bgrx(src_pm, bgrx, width, height, 0, 0)?;

            for idx in visible_indices {
                let mon = self.monitors[idx].clone();
                let (ox, oy, rw, rh, crop_x, crop_y, crop_w, crop_h) =
                    compute_scale_layout(width, height, mon.width, mon.height, scale_mode);

                if ox > 0 || oy > 0 || rw < mon.width || rh < mon.height {
                    let color = render::Color {
                        red: (bg_rgb[0] as u16) * 257,
                        green: (bg_rgb[1] as u16) * 257,
                        blue: (bg_rgb[2] as u16) * 257,
                        alpha: 0xFFFF,
                    };
                    render::fill_rectangles(
                        &self.conn,
                        render::PictOp::SRC,
                        win_pic,
                        color,
                        &[Rectangle {
                            x: mon.x,
                            y: mon.y,
                            width: mon.width as u16,
                            height: mon.height as u16,
                        }],
                    )?;
                }

                let sx = ((crop_w as f64 / rw.max(1) as f64) * 65536.0).round() as i32;
                let sy = ((crop_h as f64 / rh.max(1) as f64) * 65536.0).round() as i32;
                let tx = ((crop_x as f64) * 65536.0).round() as i32;
                let ty = ((crop_y as f64) * 65536.0).round() as i32;
                let transform = render::Transform {
                    matrix11: sx,
                    matrix12: 0,
                    matrix13: tx,
                    matrix21: 0,
                    matrix22: sy,
                    matrix23: ty,
                    matrix31: 0,
                    matrix32: 0,
                    matrix33: 65536,
                };
                render::set_picture_transform(&self.conn, src_pic, transform)?;
                render::composite(
                    &self.conn,
                    render::PictOp::SRC,
                    src_pic,
                    x11rb::NONE,
                    win_pic,
                    0,
                    0,
                    0,
                    0,
                    mon.x.saturating_add(ox as i16),
                    mon.y.saturating_add(oy as i16),
                    rw as u16,
                    rh as u16,
                )?;
            }
            self.conn.flush()?;
            return Ok(());
        }

        // Fallback if XRender is unavailable.
        for idx in visible_indices {
            self.present_frame_scaled(idx, bgrx, width, height, scale_mode, bg_rgb)?;
        }
        Ok(())
    }

    fn present_frame_scaled(
        &mut self,
        output_idx: usize,
        bgrx: &[u8],
        width: u32,
        height: u32,
        scale_mode: ScaleMode,
        bg_rgb: [u8; 3],
    ) -> Result<()> {
        let Some(mon) = self.monitors.get(output_idx).cloned() else {
            return Ok(());
        };

        // Fast 1:1 path: no scaling needed, upload directly to the desktop window.
        if width == mon.width && height == mon.height {
            self.upload_bgrx(self.window, bgrx, width, height, mon.x, mon.y)?;
            self.conn.flush()?;
            return Ok(());
        }

        // GPU XRender scaling path: upload smaller source frame to a pixmap via MIT-SHM,
        // then scale onto the desktop window on the GPU.
        if let Some(ref mut render_state) = self.render {
            let needs_pixmap = match render_state.src_pixmap {
                Some((_, _, pw, ph)) => pw != width || ph != height,
                None => true,
            };

            if needs_pixmap {
                if let Some((old_pm, old_pic, _, _)) = render_state.src_pixmap.take() {
                    let _ = render::free_picture(&self.conn, old_pic);
                    let _ = self.conn.free_pixmap(old_pm);
                }
                let pm = self.conn.generate_id()?;
                self.conn.create_pixmap(
                    self.depth,
                    pm,
                    self.window,
                    width as u16,
                    height as u16,
                )?;
                let pic = self.conn.generate_id()?;
                render::create_picture(
                    &self.conn,
                    pic,
                    pm,
                    render_state.pict_format,
                    &render::CreatePictureAux::new(),
                )?;
                let _ = render::set_picture_filter(&self.conn, pic, b"bilinear", &[]);
                render_state.src_pixmap = Some((pm, pic, width, height));
            }

            let (src_pm, src_pic, _, _) = render_state.src_pixmap.unwrap();
            let win_pic = render_state.win_pic;

            self.upload_bgrx(src_pm, bgrx, width, height, 0, 0)?;

            let (ox, oy, rw, rh, crop_x, crop_y, crop_w, crop_h) =
                compute_scale_layout(width, height, mon.width, mon.height, scale_mode);

            if ox > 0 || oy > 0 || rw < mon.width || rh < mon.height {
                let color = render::Color {
                    red: (bg_rgb[0] as u16) * 257,
                    green: (bg_rgb[1] as u16) * 257,
                    blue: (bg_rgb[2] as u16) * 257,
                    alpha: 0xFFFF,
                };
                render::fill_rectangles(
                    &self.conn,
                    render::PictOp::SRC,
                    win_pic,
                    color,
                    &[Rectangle {
                        x: mon.x,
                        y: mon.y,
                        width: mon.width as u16,
                        height: mon.height as u16,
                    }],
                )?;
            }

            let sx = ((crop_w as f64 / rw.max(1) as f64) * 65536.0).round() as i32;
            let sy = ((crop_h as f64 / rh.max(1) as f64) * 65536.0).round() as i32;
            let tx = ((crop_x as f64) * 65536.0).round() as i32;
            let ty = ((crop_y as f64) * 65536.0).round() as i32;
            let transform = render::Transform {
                matrix11: sx,
                matrix12: 0,
                matrix13: tx,
                matrix21: 0,
                matrix22: sy,
                matrix23: ty,
                matrix31: 0,
                matrix32: 0,
                matrix33: 65536,
            };
            render::set_picture_transform(&self.conn, src_pic, transform)?;
            render::composite(
                &self.conn,
                render::PictOp::SRC,
                src_pic,
                x11rb::NONE,
                win_pic,
                0,
                0,
                0,
                0,
                mon.x.saturating_add(ox as i16),
                mon.y.saturating_add(oy as i16),
                rw as u16,
                rh as u16,
            )?;
            self.conn.flush()?;
            return Ok(());
        }

        // Fallback if XRender is unavailable: CPU-scale and upload.
        let mut scaled = Vec::new();
        popwall_core::video_engine::scale_bgrx_into(
            bgrx,
            width,
            height,
            mon.width,
            mon.height,
            scale_mode,
            bg_rgb,
            &mut scaled,
        );
        self.upload_bgrx(self.window, &scaled, mon.width, mon.height, mon.x, mon.y)?;
        self.conn.flush()?;
        Ok(())
    }

    fn is_occluded(&mut self) -> bool {
        let interval = if self.cached_occluded {
            Duration::from_millis(500)
        } else {
            Duration::from_millis(1000)
        };
        if self.last_occlusion_check.elapsed() >= interval {
            self.cached_occluded = self.compute_occluded();
            self.last_occlusion_check = Instant::now();
        }
        self.cached_occluded
    }

    fn poll_events(&mut self) -> Result<()> {
        while self.conn.poll_for_event()?.is_some() {}
        Ok(())
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        for slot in self.shm_slots.iter_mut() {
            if let Some(s) = slot.take() {
                let _ = shm::detach(&self.conn, s.seg);
            }
        }
        if let Some(mut r) = self.render.take() {
            if let Some((pm, pic, _, _)) = r.src_pixmap.take() {
                let _ = render::free_picture(&self.conn, pic);
                let _ = self.conn.free_pixmap(pm);
            }
            let _ = render::free_picture(&self.conn, r.win_pic);
        }
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.flush();
    }
}
