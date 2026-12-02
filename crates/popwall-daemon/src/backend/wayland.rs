use super::{OutputInfo, WallpaperBackend};
use anyhow::{anyhow, Context, Result};
use memmap2::MmapMut;
use std::fs::File;
use std::os::unix::io::AsFd;
use tempfile::tempfile;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

struct ShmSlot {
    _file: File,
    mmap: MmapMut,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    width: u32,
    height: u32,
    busy: bool,
}

struct LayerOutput {
    global_name: u32,
    wl_output: wl_output::WlOutput,
    label: String,
    width: u32,
    height: u32,
    surface: Option<wl_surface::WlSurface>,
    layer_surface: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    configured: bool,
    slots: [Option<ShmSlot>; 2],
    next_slot: usize,
}

struct WaylandState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    outputs: Vec<LayerOutput>,
}

pub struct WaylandBackend {
    conn: Connection,
    event_queue: EventQueue<WaylandState>,
    state: WaylandState,
}

impl WaylandBackend {
    pub fn connect() -> Result<Self> {
        let conn = Connection::connect_to_env()
            .context("failed to connect to Wayland display (is WAYLAND_DISPLAY set?)")?;
        let mut event_queue = conn.new_event_queue::<WaylandState>();
        let qh = event_queue.handle();

        let display = conn.display();
        let _registry = display.get_registry(&qh, ());

        let mut state = WaylandState {
            compositor: None,
            shm: None,
            layer_shell: None,
            outputs: Vec::new(),
        };

        // First roundtrip: discover globals (compositor, shm, layer_shell, wl_output).
        event_queue.roundtrip(&mut state)?;

        if state.compositor.is_none() || state.shm.is_none() {
            return Err(anyhow!(
                "Wayland compositor missing required wl_compositor or wl_shm globals"
            ));
        }
        let layer_shell = state.layer_shell.clone().ok_or_else(|| {
            anyhow!(
                "Wayland compositor does not advertise zwlr_layer_shell_v1 \
                 (supported on Pop!_OS 24.04 COSMIC, Sway, Hyprland, etc.)"
            )
        })?;
        let compositor = state.compositor.clone().unwrap();

        // Second roundtrip: receive wl_output geometry/mode events.
        event_queue.roundtrip(&mut state)?;

        if state.outputs.is_empty() {
            return Err(anyhow!("no Wayland outputs detected"));
        }

        // Create a background layer-shell surface for every connected monitor.
        for (idx, out) in state.outputs.iter_mut().enumerate() {
            let surface = compositor.create_surface(&qh, ());
            // Empty input region so desktop clicks pass straight through.
            let empty_region = compositor.create_region(&qh, ());
            surface.set_input_region(Some(&empty_region));
            empty_region.destroy();

            let layer_surface = layer_shell.get_layer_surface(
                &surface,
                Some(&out.wl_output),
                zwlr_layer_shell_v1::Layer::Background,
                "popwall".to_string(),
                &qh,
                idx,
            );
            layer_surface.set_anchor(
                zwlr_layer_surface_v1::Anchor::Top
                    | zwlr_layer_surface_v1::Anchor::Bottom
                    | zwlr_layer_surface_v1::Anchor::Left
                    | zwlr_layer_surface_v1::Anchor::Right,
            );
            layer_surface.set_exclusive_zone(-1);
            layer_surface
                .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            surface.commit();

            out.surface = Some(surface);
            out.layer_surface = Some(layer_surface);
        }

        // Third roundtrip: receive initial layer_surface configure events.
        event_queue.roundtrip(&mut state)?;

        Ok(Self {
            conn,
            event_queue,
            state,
        })
    }

    fn ensure_slot<'a>(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
        slot: &'a mut Option<ShmSlot>,
        output_idx: usize,
        slot_idx: usize,
        width: u32,
        height: u32,
    ) -> Result<&'a mut ShmSlot> {
        let needs_alloc = match slot {
            Some(existing) => existing.width != width || existing.height != height,
            None => true,
        };

        if needs_alloc {
            if let Some(old) = slot.take() {
                old.buffer.destroy();
                old.pool.destroy();
            }
            let stride = (width * 4) as i32;
            let byte_len = (width as usize) * (height as usize) * 4;
            let file = tempfile::tempfile_in("/dev/shm")
                .or_else(|_| tempfile())
                .context("failed to create wl_shm tempfile")?;
            file.set_len(byte_len as u64)?;
            let mmap = unsafe { MmapMut::map_mut(&file)? };
            let pool = shm.create_pool(file.as_fd(), byte_len as i32, qh, ());
            let buffer = pool.create_buffer(
                0,
                width as i32,
                height as i32,
                stride,
                wl_shm::Format::Xrgb8888,
                qh,
                (output_idx, slot_idx),
            );
            *slot = Some(ShmSlot {
                _file: file,
                mmap,
                pool,
                buffer,
                width,
                height,
                busy: false,
            });
        }

        Ok(slot.as_mut().unwrap())
    }
}

impl WallpaperBackend for WaylandBackend {
    fn name(&self) -> &'static str {
        "wayland-layer-shell (COSMIC)"
    }

    fn outputs(&self) -> Vec<OutputInfo> {
        self.state
            .outputs
            .iter()
            .map(|o| OutputInfo {
                name: o.label.clone(),
                width: o.width.max(1),
                height: o.height.max(1),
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
        let shm = self
            .state
            .shm
            .clone()
            .ok_or_else(|| anyhow!("wl_shm not available"))?;
        let qh = self.event_queue.handle();

        let out = self
            .state
            .outputs
            .get_mut(output_idx)
            .ok_or_else(|| anyhow!("invalid Wayland output index {output_idx}"))?;

        if !out.configured {
            return Ok(());
        }

        let Some(surface) = out.surface.as_ref() else {
            return Ok(());
        };

        // Pick a non-busy double-buffer slot if available.
        let slot_idx = if out.slots[out.next_slot]
            .as_ref()
            .map(|s| !s.busy)
            .unwrap_or(true)
        {
            out.next_slot
        } else {
            1 - out.next_slot
        };
        out.next_slot = 1 - slot_idx;

        let slot = Self::ensure_slot(
            &shm,
            &qh,
            &mut out.slots[slot_idx],
            output_idx,
            slot_idx,
            width,
            height,
        )?;

        let expected = (width as usize) * (height as usize) * 4;
        if bgrx.len() < expected {
            return Err(anyhow!(
                "frame buffer too small: got {}, expected {expected}",
                bgrx.len()
            ));
        }

        slot.mmap[..expected].copy_from_slice(&bgrx[..expected]);
        slot.busy = true;

        surface.attach(Some(&slot.buffer), 0, 0);
        surface.damage_buffer(0, 0, width as i32, height as i32);
        surface.commit();
        self.conn.flush()?;
        Ok(())
    }

    fn poll_events(&mut self) -> Result<()> {
        self.event_queue.dispatch_pending(&mut self.state)?;
        if let Some(guard) = self.conn.prepare_read() {
            let _ = guard.read();
            self.event_queue.dispatch_pending(&mut self.state)?;
        }
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(5), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_output" => {
                    let output: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
                    let idx = state.outputs.len() + 1;
                    state.outputs.push(LayerOutput {
                        global_name: name,
                        wl_output: output,
                        label: format!("WL-OUTPUT-{idx}"),
                        width: 1920,
                        height: 1080,
                        surface: None,
                        layer_surface: None,
                        configured: false,
                        slots: [None, None],
                        next_slot: 0,
                    });
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(out) = state
            .outputs
            .iter_mut()
            .find(|o| o.global_name == *global_name)
        {
            match event {
                wl_output::Event::Mode { width, height, .. } => {
                    if width > 0 && height > 0 {
                        out.width = width as u32;
                        out.height = height as u32;
                    }
                }
                wl_output::Event::Name { name } if !name.is_empty() => {
                    out.label = name;
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, usize> for WaylandState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        output_idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            layer_surface.ack_configure(serial);
            if let Some(out) = state.outputs.get_mut(*output_idx) {
                if width > 0 && height > 0 {
                    out.width = width;
                    out.height = height;
                }
                out.configured = true;
            }
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, (usize, usize)> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        &(output_idx, slot_idx): &(usize, usize),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            if let Some(out) = state.outputs.get_mut(output_idx) {
                if let Some(slot) = out.slots.get_mut(slot_idx).and_then(|s| s.as_mut()) {
                    slot.busy = false;
                }
            }
        }
    }
}

wayland_client::delegate_noop!(WaylandState: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(WaylandState: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(WaylandState: ignore wl_region::WlRegion);
wayland_client::delegate_noop!(WaylandState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(WaylandState: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(WaylandState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
