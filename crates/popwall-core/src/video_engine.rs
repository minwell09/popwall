use crate::config::ScaleMode;
use crate::gif_engine::CompressedPreviewFrame;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VideoError {
    #[error("ffmpeg is not installed or not in PATH (install via: sudo apt install ffmpeg)")]
    FfmpegNotFound,
    #[error("failed to start ffmpeg process: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to decode video thumbnail: {0}")]
    ThumbnailDecode(String),
}

/// Returns true if `ffmpeg` is available in `PATH`.
pub fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Probe a video's native `(width, height)` via `ffprobe` (~5ms) so we never waste CPU
/// upscaling small videos in software when the backend supports GPU scaling.
pub fn probe_video_dimensions(path: &Path) -> Option<(u32, u32)> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0:s=x",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    let (w_str, h_str) = line.split_once('x')?;
    let w: u32 = w_str.trim().parse().ok()?;
    let h: u32 = h_str.trim().parse().ok()?;
    if w >= 2 && h >= 2 {
        Some((w, h))
    } else {
        None
    }
}

/// Build the ffmpeg `-vf` filtergraph matching PopWall's `ScaleMode`, `speed`, and `fps`.
pub fn build_video_filter(
    target_w: u32,
    target_h: u32,
    scale_mode: ScaleMode,
    bg_rgb: [u8; 3],
    speed: f32,
    fps: u32,
) -> String {
    build_video_filter_with_options(target_w, target_h, scale_mode, bg_rgb, speed, fps, false)
}

/// Build the ffmpeg `-vf` filtergraph. When `passthrough_aspect` is true (GPU scaling enabled
/// and target dimensions already match source aspect ratio), skips software crop/pad so XRender
/// performs Fill/Fit/Stretch/Center on the GPU.
pub fn build_video_filter_with_options(
    target_w: u32,
    target_h: u32,
    scale_mode: ScaleMode,
    bg_rgb: [u8; 3],
    speed: f32,
    fps: u32,
    passthrough_aspect: bool,
) -> String {
    let hex_bg = format!("0x{:02X}{:02X}{:02X}", bg_rgb[0], bg_rgb[1], bg_rgb[2]);
    let scale_filter = if passthrough_aspect {
        format!("scale={target_w}:{target_h}:flags=fast_bilinear")
    } else {
        match scale_mode {
            ScaleMode::Fill => format!(
                "scale={target_w}:{target_h}:force_original_aspect_ratio=increase:flags=fast_bilinear,crop={target_w}:{target_h}"
            ),
            ScaleMode::Fit => format!(
                "scale={target_w}:{target_h}:force_original_aspect_ratio=decrease:flags=fast_bilinear,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2:color={hex_bg}"
            ),
            ScaleMode::Stretch => format!("scale={target_w}:{target_h}:flags=fast_bilinear"),
            ScaleMode::Center => format!(
                "scale='min({target_w},iw)':'min({target_h},ih)':force_original_aspect_ratio=decrease:flags=fast_bilinear,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2:color={hex_bg}"
            ),
        }
    };

    let speed = speed.clamp(0.1, 4.0);
    let mut filters = Vec::new();
    if (speed - 1.0).abs() > 0.01 {
        filters.push(format!("setpts=PTS/{speed:.3}"));
    }
    filters.push(format!("fps={fps}"));
    filters.push(scale_filter);
    filters.join(",")
}

/// Maximum decode resolution for the single shared `ffmpeg` video stream (High preset).
pub const MAX_VIDEO_DECODE_WIDTH: u32 = 1920;
pub const MAX_VIDEO_DECODE_HEIGHT: u32 = 1080;

/// Compute the even `(width, height)` for a single shared `ffmpeg` video stream
/// covering all connected monitors, capped at `MAX_VIDEO_DECODE_WIDTH x MAX_VIDEO_DECODE_HEIGHT`.
pub fn compute_decode_dimensions(targets: &[(u32, u32)]) -> (u32, u32) {
    compute_decode_dimensions_capped(
        targets,
        (MAX_VIDEO_DECODE_WIDTH, MAX_VIDEO_DECODE_HEIGHT),
        None,
        false,
    )
    .0
}

/// Compute the optimal even `(width, height)` for `ffmpeg` decode and whether `passthrough_aspect`
/// (skipping software crop/pad) can be used.
///
/// When `hw_scale` is true and `source_dims` is known, we NEVER upscale in software:
/// small videos stay at their native resolution, and large videos are downscaled to fit within
/// `min(cap, largest_monitor)` while preserving aspect ratio for GPU XRender scaling.
pub fn compute_decode_dimensions_capped(
    targets: &[(u32, u32)],
    cap: (u32, u32),
    source_dims: Option<(u32, u32)>,
    hw_scale: bool,
) -> ((u32, u32), bool) {
    let (primary_w, primary_h) = targets
        .iter()
        .copied()
        .max_by_key(|&(w, h)| (w as u64) * (h as u64))
        .unwrap_or((1920, 1080));
    let cap_w = cap.0.max(2).min(primary_w.max(2));
    let cap_h = cap.1.max(2).min(primary_h.max(2));

    if hw_scale {
        if let Some((src_w, src_h)) = source_dims {
            let src_w = src_w.max(2);
            let src_h = src_h.max(2);
            let scale = (cap_w as f64 / src_w as f64)
                .min(cap_h as f64 / src_h as f64)
                .min(1.0);
            let w = (((src_w as f64 * scale).round() as u32).max(2)) & !1;
            let h = (((src_h as f64 * scale).round() as u32).max(2)) & !1;
            return ((w, h), true);
        }
    }

    let primary_w = primary_w.max(2);
    let primary_h = primary_h.max(2);
    let scale = (cap.0.max(2) as f64 / primary_w as f64)
        .min(cap.1.max(2) as f64 / primary_h as f64)
        .min(1.0);

    let w = (((primary_w as f64 * scale).round() as u32).max(2)) & !1;
    let h = (((primary_h as f64 * scale).round() as u32).max(2)) & !1;
    ((w, h), false)
}

/// Fast, low-overhead BGRX8888 scaler from `(src_w, src_h)` into `(dst_w, dst_h)`
/// reusing `dst` so a single `ffmpeg` stream can drive multiple monitors of any resolution.
#[allow(clippy::too_many_arguments)]
pub fn scale_bgrx_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    scale_mode: ScaleMode,
    bg_rgb: [u8; 3],
    dst: &mut Vec<u8>,
) {
    let dst_w = dst_w.max(1) as usize;
    let dst_h = dst_h.max(1) as usize;
    let src_w = src_w.max(1) as usize;
    let src_h = src_h.max(1) as usize;
    let out_len = dst_w * dst_h * 4;

    if src_w == dst_w && src_h == dst_h && src.len() >= out_len {
        dst.resize(out_len, 0);
        dst.copy_from_slice(&src[..out_len]);
        return;
    }

    dst.resize(out_len, 0);
    let bg_px = [bg_rgb[2], bg_rgb[1], bg_rgb[0], 0xFF];

    // Compute source/dest rectangles according to ScaleMode
    let (ox, oy, rw, rh, crop_x, crop_y, crop_w, crop_h) = match scale_mode {
        ScaleMode::Stretch => (0usize, 0usize, dst_w, dst_h, 0usize, 0usize, src_w, src_h),
        ScaleMode::Fill => {
            let scale = (dst_w as f64 / src_w as f64).max(dst_h as f64 / src_h as f64);
            let vis_src_w = ((dst_w as f64 / scale).round() as usize).clamp(1, src_w);
            let vis_src_h = ((dst_h as f64 / scale).round() as usize).clamp(1, src_h);
            let cx = (src_w.saturating_sub(vis_src_w)) / 2;
            let cy = (src_h.saturating_sub(vis_src_h)) / 2;
            (0, 0, dst_w, dst_h, cx, cy, vis_src_w, vis_src_h)
        }
        ScaleMode::Fit => {
            let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
            let rw = ((src_w as f64 * scale).round() as usize).clamp(1, dst_w);
            let rh = ((src_h as f64 * scale).round() as usize).clamp(1, dst_h);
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
    };

    // Fill letterbox/pillarbox background only when the drawn region doesn't cover the full frame
    if ox > 0 || oy > 0 || rw < dst_w || rh < dst_h {
        for px in dst.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&bg_px);
        }
    }

    // Precompute source X byte offsets for each destination column in [0..rw)
    let mut x_offsets = Vec::with_capacity(rw);
    for dx in 0..rw {
        let sx = crop_x + (dx * crop_w) / rw;
        x_offsets.push(sx * 4);
    }

    let src_stride = src_w * 4;
    let dst_stride = dst_w * 4;
    let mut prev_sy: Option<usize> = None;
    let mut prev_dst_row_off: usize = 0;

    for dy in 0..rh {
        let sy = crop_y + (dy * crop_h) / rh;
        let dst_row_off = (oy + dy) * dst_stride + ox * 4;

        // When upscaling, consecutive destination rows often map to the same source row;
        // copying the previous destination row via memcpy avoids repeating the per-pixel loop.
        if prev_sy == Some(sy) {
            dst.copy_within(prev_dst_row_off..prev_dst_row_off + rw * 4, dst_row_off);
            continue;
        }

        let src_row_off = sy * src_stride;
        if src_row_off + src_stride > src.len() {
            continue;
        }
        let src_row = &src[src_row_off..src_row_off + src_stride];
        let dst_row = &mut dst[dst_row_off..dst_row_off + rw * 4];
        for (dst_px, &sx_off) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(x_offsets.iter()) {
            dst_px.copy_from_slice(&src_row[sx_off..sx_off + 4]);
        }
        prev_sy = Some(sy);
        prev_dst_row_off = dst_row_off;
    }
}

/// Streaming video decoder backed by `ffmpeg` outputting raw BGRX8888 (`bgr0`) frames.
/// Uses single-threaded software decoding without CUDA/VAAPI context bloat to keep
/// `ffmpeg` RSS RAM minimal (~50–90 MiB) while keeping only 1 frame in daemon RAM.
pub struct VideoStream {
    path: PathBuf,
    scale_mode: ScaleMode,
    bg_rgb: [u8; 3],
    speed: f32,
    fps: u32,
    passthrough_aspect: bool,
    hwaccel: bool,
    suspended: bool,
    frames_read: u64,
    child: Child,
    stdout: ChildStdout,
    pub width: u32,
    pub height: u32,
    pub frame_delay: Duration,
    frame_bytes: usize,
}

impl VideoStream {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        path: &Path,
        target_w: u32,
        target_h: u32,
        scale_mode: ScaleMode,
        bg_rgb: [u8; 3],
        speed: f32,
        max_fps: u32,
        passthrough_aspect: bool,
    ) -> Result<Self, VideoError> {
        if !ffmpeg_available() {
            return Err(VideoError::FfmpegNotFound);
        }

        let target_w = target_w.max(2) & !1; // Ensure even dimensions for video filters
        let target_h = target_h.max(2) & !1;
        let fps = if max_fps == 0 {
            24
        } else {
            max_fps.clamp(1, 60)
        };

        // Software decode with `-threads 1` avoids 300–450 MiB CUDA/NVDEC context bloat
        // per process on NVIDIA systems (since rawvideo must live in CPU RAM anyway).
        let (child, stdout) = Self::spawn_process(
            path,
            target_w,
            target_h,
            scale_mode,
            bg_rgb,
            speed,
            fps,
            passthrough_aspect,
            false,
        )?;

        let frame_bytes = (target_w as usize) * (target_h as usize) * 4;
        let frame_delay = Duration::from_secs_f64(1.0 / (fps as f64));

        Ok(Self {
            path: path.to_path_buf(),
            scale_mode,
            bg_rgb,
            speed,
            fps,
            passthrough_aspect,
            hwaccel: false,
            suspended: false,
            frames_read: 0,
            child,
            stdout,
            width: target_w,
            height: target_h,
            frame_delay,
            frame_bytes,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_process(
        path: &Path,
        target_w: u32,
        target_h: u32,
        scale_mode: ScaleMode,
        bg_rgb: [u8; 3],
        speed: f32,
        fps: u32,
        passthrough_aspect: bool,
        hwaccel: bool,
    ) -> Result<(Child, ChildStdout), VideoError> {
        let vf = build_video_filter_with_options(
            target_w,
            target_h,
            scale_mode,
            bg_rgb,
            speed,
            fps,
            passthrough_aspect,
        );

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            // Minimize decoder/filter thread pools & input buffering to keep ffmpeg RSS low
            "-threads",
            "1",
            "-filter_threads",
            "1",
            "-filter_complex_threads",
            "1",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-flags2",
            "fast",
            "-probesize",
            "65536",
            "-analyzeduration",
            "100000",
        ]);
        if hwaccel {
            cmd.args(["-hwaccel", "auto"]);
        }
        cmd.args(["-stream_loop", "-1", "-i"]).arg(path).args([
            "-an",
            "-sn",
            "-dn",
            "-sws_flags",
            "fast_bilinear",
            "-vf",
            &vf,
            "-pix_fmt",
            "bgr0",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);

        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("failed to capture ffmpeg stdout"))?;

        Ok((child, stdout))
    }

    /// Suspend (`SIGSTOP`) or resume (`SIGCONT`) the underlying `ffmpeg` child process
    /// so paused / battery-paused / occluded states consume 0.0% CPU immediately.
    pub fn set_suspended(&mut self, suspend: bool) {
        if self.suspended == suspend {
            return;
        }
        let pid = self.child.id() as libc::pid_t;
        if pid > 0 {
            let sig = if suspend { libc::SIGSTOP } else { libc::SIGCONT };
            unsafe {
                libc::kill(pid, sig);
            }
            self.suspended = suspend;
        }
    }

    fn kill_child(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.suspended = false;
    }

    /// Restart the underlying `ffmpeg` pipeline (optionally disabling hwaccel).
    pub fn restart(&mut self, hwaccel: bool) -> Result<(), VideoError> {
        self.kill_child();
        let (child, stdout) = Self::spawn_process(
            &self.path,
            self.width,
            self.height,
            self.scale_mode,
            self.bg_rgb,
            self.speed,
            self.fps,
            self.passthrough_aspect,
            hwaccel,
        )?;
        self.hwaccel = hwaccel;
        self.child = child;
        self.stdout = stdout;
        Ok(())
    }

    /// Read the next full BGRX8888 frame directly into `buf`.
    /// If hardware-accelerated decoding fails before producing a single frame,
    /// transparently falls back to software decoding.
    pub fn read_next_frame(&mut self, buf: &mut Vec<u8>) -> Result<(), VideoError> {
        buf.resize(self.frame_bytes, 0);
        match self.stdout.read_exact(buf) {
            Ok(()) => {
                self.frames_read += 1;
                Ok(())
            }
            Err(_err) if self.hwaccel && self.frames_read == 0 => {
                // Hardware acceleration failed on first frame; retry in software mode
                self.restart(false)?;
                self.stdout.read_exact(buf)?;
                self.frames_read += 1;
                Ok(())
            }
            Err(err) => Err(VideoError::Io(err)),
        }
    }
}

impl Drop for VideoStream {
    fn drop(&mut self) {
        self.kill_child();
    }
}

/// Extract the first frame of a video as `(width, height, rgba_bytes)` for GUI preview.
pub fn extract_video_thumbnail(
    path: &Path,
    max_width: u32,
) -> Result<(u32, u32, Vec<u8>), VideoError> {
    if !ffmpeg_available() {
        return Err(VideoError::FfmpegNotFound);
    }

    let vf = format!("scale='min({max_width},iw)':-1");
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-threads", "2", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &vf,
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;

    if !output.status.success() || output.stdout.is_empty() {
        return Err(VideoError::ThumbnailDecode(
            "ffmpeg returned no thumbnail data".to_string(),
        ));
    }

    let img = image::load_from_memory(&output.stdout)
        .map_err(|e| VideoError::ThumbnailDecode(e.to_string()))?
        .to_rgba8();
    Ok((img.width(), img.height(), img.into_raw()))
}

/// Extract a lightweight, LZ4-compressed animated preview clip (up to `max_frames` frames at 6 fps)
/// so videos can play smoothly inside `popwall-gui` while using < 2 MiB RAM.
pub fn extract_video_preview_frames(
    path: &Path,
    max_width: u32,
    max_frames: usize,
) -> Result<(u32, u32, Vec<CompressedPreviewFrame>), VideoError> {
    if !ffmpeg_available() {
        return Err(VideoError::FfmpegNotFound);
    }

    let preview_fps = 6u32;
    let max_frames = max_frames.clamp(1, 24);
    let max_width = max_width.max(64) & !1;

    // First extract 1 frame to determine exact scaled dimensions reliably
    let (w, h, first_rgba) = extract_video_thumbnail(path, max_width)?;
    let even_w = (w.max(2)) & !1;
    let even_h = (h.max(2)) & !1;

    let vf = format!("fps={preview_fps},scale={even_w}:{even_h}");
    let mut child = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-threads", "2", "-i"])
        .arg(path)
        .args([
            "-an",
            "-sn",
            "-dn",
            "-frames:v",
            &max_frames.to_string(),
            "-vf",
            &vf,
            "-pix_fmt",
            "rgba",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let mut frames = Vec::with_capacity(max_frames);
    let frame_bytes = (even_w as usize) * (even_h as usize) * 4;
    let frame_delay = Duration::from_millis(1000 / preview_fps as u64);

    if let Some(mut stdout) = child.stdout.take() {
        let mut buf = vec![0u8; frame_bytes];
        for _ in 0..max_frames {
            if stdout.read_exact(&mut buf).is_ok() {
                frames.push(CompressedPreviewFrame::from_rgba(
                    even_w,
                    even_h,
                    &buf,
                    frame_delay,
                ));
            } else {
                break;
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();

    if frames.is_empty() {
        frames.push(CompressedPreviewFrame::from_rgba(
            w,
            h,
            &first_rgba,
            Duration::from_secs(1),
        ));
        return Ok((w, h, frames));
    }

    Ok((even_w, even_h, frames))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_ffmpeg_filters() {
        let f = build_video_filter(1920, 1080, ScaleMode::Fill, [18, 20, 24], 1.5, 30);
        assert!(f.contains("setpts=PTS/1.500"));
        assert!(f.contains("fps=30"));
        assert!(f.contains("crop=1920:1080"));

        let fit = build_video_filter(1920, 1080, ScaleMode::Fit, [18, 20, 24], 1.0, 24);
        assert!(!fit.contains("setpts"));
        assert!(fit.contains("pad=1920:1080"));
        assert!(fit.contains("0x121418"));
    }

    #[test]
    fn decode_dimensions_cap_4k_to_1080p() {
        assert_eq!(
            compute_decode_dimensions(&[(3840, 2160), (3072, 1920)]),
            (1920, 1080)
        );
        assert_eq!(compute_decode_dimensions(&[(1920, 1080)]), (1920, 1080));
        assert_eq!(compute_decode_dimensions(&[(1366, 768)]), (1366, 768));

        // Never upscale a 480p video when GPU scaling is enabled
        assert_eq!(
            compute_decode_dimensions_capped(&[(1920, 1080)], (1280, 720), Some((854, 480)), true),
            ((854, 480), true)
        );
        // Downscale 4K video to Eco 540p cap when GPU scaling is enabled
        assert_eq!(
            compute_decode_dimensions_capped(&[(3840, 2160)], (960, 540), Some((3840, 2160)), true),
            ((960, 540), true)
        );
    }

    #[test]
    fn scale_bgrx_preserves_pixels_and_letterboxes() {
        let src = vec![
            10, 20, 30, 255, 40, 50, 60, 255, // row 0
            70, 80, 90, 255, 100, 110, 120, 255, // row 1
        ];
        let mut dst = Vec::new();
        scale_bgrx_into(&src, 2, 2, 4, 4, ScaleMode::Stretch, [0, 0, 0], &mut dst);
        assert_eq!(dst.len(), 4 * 4 * 4);
        assert_eq!(&dst[0..4], &[10, 20, 30, 255]);
        assert_eq!(&dst[12..16], &[40, 50, 60, 255]);

        // Fit 2x2 into 4x2 should pillarbox left/right with bg_rgb=[1,2,3] -> BGRX [3,2,1,255]
        scale_bgrx_into(&src, 2, 2, 4, 2, ScaleMode::Fit, [1, 2, 3], &mut dst);
        assert_eq!(dst.len(), 4 * 2 * 4);
        assert_eq!(&dst[0..4], &[3, 2, 1, 255]);
        assert_eq!(&dst[4..8], &[10, 20, 30, 255]);
    }
}
