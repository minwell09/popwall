pub mod wayland;
pub mod x11;

use anyhow::{bail, Result};
use popwall_core::config::ScaleMode;
use popwall_core::session::{detect_display_server, DisplayServer};

#[derive(Debug, Clone)]
pub struct OutputInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

/// Common interface implemented by Wayland (COSMIC), X11 (GNOME), and Headless backends.
pub trait WallpaperBackend {
    fn name(&self) -> &'static str;
    fn outputs(&self) -> Vec<OutputInfo>;
    /// Present a BGRX8888 frame matching the dimensions of the output at `output_idx`.
    fn present_frame(
        &mut self,
        output_idx: usize,
        bgrx: &[u8],
        width: u32,
        height: u32,
    ) -> Result<()>;
    /// Whether this backend can scale arbitrary source frame dimensions on the GPU
    /// (avoiding expensive CPU upscaling in the daemon).
    fn supports_hardware_scaling(&self) -> bool {
        false
    }
    /// Present a BGRX8888 frame of arbitrary `(width, height)`, scaling on the GPU
    /// according to `scale_mode` and `bg_rgb` when supported.
    fn present_frame_scaled(
        &mut self,
        output_idx: usize,
        bgrx: &[u8],
        width: u32,
        height: u32,
        _scale_mode: ScaleMode,
        _bg_rgb: [u8; 3],
    ) -> Result<()> {
        self.present_frame(output_idx, bgrx, width, height)
    }
    /// Present a single BGRX8888 frame across ALL non-occluded outputs, uploading the
    /// source buffer once and scaling on the GPU for every visible monitor.
    fn present_frame_scaled_all(
        &mut self,
        bgrx: &[u8],
        width: u32,
        height: u32,
        scale_mode: ScaleMode,
        bg_rgb: [u8; 3],
    ) -> Result<()> {
        let count = self.outputs().len();
        for out_idx in 0..count {
            self.present_frame_scaled(out_idx, bgrx, width, height, scale_mode, bg_rgb)?;
        }
        Ok(())
    }
    /// Returns true if all outputs are currently occluded by fullscreen or maximized windows.
    fn is_occluded(&mut self) -> bool {
        false
    }
    /// Process pending display server events without blocking.
    fn poll_events(&mut self) -> Result<()>;
}

/// Headless no-op backend useful for CI, automated testing, and dry runs.
pub struct HeadlessBackend {
    outputs: Vec<OutputInfo>,
    frames_presented: u64,
}

impl HeadlessBackend {
    pub fn new() -> Self {
        Self {
            outputs: vec![OutputInfo {
                name: "HEADLESS-1".to_string(),
                width: 640,
                height: 360,
            }],
            frames_presented: 0,
        }
    }
}

impl WallpaperBackend for HeadlessBackend {
    fn name(&self) -> &'static str {
        "headless"
    }

    fn outputs(&self) -> Vec<OutputInfo> {
        self.outputs.clone()
    }

    fn present_frame(&mut self, _output_idx: usize, _bgrx: &[u8], _w: u32, _h: u32) -> Result<()> {
        self.frames_presented += 1;
        Ok(())
    }

    fn poll_events(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Auto-select or explicitly instantiate the requested display backend.
pub fn create_backend(preference: &str) -> Result<Box<dyn WallpaperBackend>> {
    let pref = std::env::var("POPWALL_BACKEND")
        .unwrap_or_else(|_| preference.to_string())
        .to_ascii_lowercase();

    match pref.as_str() {
        "headless" => Ok(Box::new(HeadlessBackend::new())),
        "wayland" => Ok(Box::new(wayland::WaylandBackend::connect()?)),
        "x11" => Ok(Box::new(x11::X11Backend::connect()?)),
        "auto" | "" => match detect_display_server() {
            DisplayServer::Wayland => match wayland::WaylandBackend::connect() {
                Ok(b) => Ok(Box::new(b)),
                Err(wl_err) => {
                    tracing::warn!(
                        "Wayland layer-shell backend unavailable ({wl_err}); falling back to X11"
                    );
                    Ok(Box::new(x11::X11Backend::connect()?))
                }
            },
            DisplayServer::X11 => Ok(Box::new(x11::X11Backend::connect()?)),
            DisplayServer::Unknown => {
                bail!(
                    "No Wayland or X11 display server detected. \
                     Set POPWALL_BACKEND=headless for dry-run testing."
                )
            }
        },
        other => bail!("Unknown backend '{other}' (expected: auto, wayland, x11, headless)"),
    }
}
