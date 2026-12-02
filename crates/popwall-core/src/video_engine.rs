use crate::config::ScaleMode;
use std::io::Read;
use std::path::Path;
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

/// Build the ffmpeg `-vf` filtergraph matching PopWall's `ScaleMode`, `speed`, and `fps`.
pub fn build_video_filter(
    target_w: u32,
    target_h: u32,
    scale_mode: ScaleMode,
    bg_rgb: [u8; 3],
    speed: f32,
    fps: u32,
) -> String {
    let hex_bg = format!("0x{:02X}{:02X}{:02X}", bg_rgb[0], bg_rgb[1], bg_rgb[2]);
    let scale_filter = match scale_mode {
        ScaleMode::Fill => format!(
            "scale={target_w}:{target_h}:force_original_aspect_ratio=increase,crop={target_w}:{target_h}"
        ),
        ScaleMode::Fit => format!(
            "scale={target_w}:{target_h}:force_original_aspect_ratio=decrease,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2:color={hex_bg}"
        ),
        ScaleMode::Stretch => format!("scale={target_w}:{target_h}"),
        ScaleMode::Center => format!(
            "scale='min({target_w},iw)':'min({target_h},ih)':force_original_aspect_ratio=decrease,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2:color={hex_bg}"
        ),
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

/// Streaming video decoder backed by `ffmpeg` outputting raw BGRX8888 (`bgr0`) frames.
/// Keeps only a single frame in memory at any time regardless of video length or resolution.
pub struct VideoStream {
    child: Child,
    stdout: ChildStdout,
    pub width: u32,
    pub height: u32,
    pub frame_delay: Duration,
    frame_bytes: usize,
}

impl VideoStream {
    pub fn spawn(
        path: &Path,
        target_w: u32,
        target_h: u32,
        scale_mode: ScaleMode,
        bg_rgb: [u8; 3],
        speed: f32,
        max_fps: u32,
    ) -> Result<Self, VideoError> {
        if !ffmpeg_available() {
            return Err(VideoError::FfmpegNotFound);
        }

        let target_w = target_w.max(2) & !1; // Ensure even dimensions for video filters
        let target_h = target_h.max(2) & !1;
        let fps = if max_fps == 0 {
            30
        } else {
            max_fps.clamp(1, 60)
        };
        let vf = build_video_filter(target_w, target_h, scale_mode, bg_rgb, speed, fps);

        let mut child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-hwaccel",
                "auto",
                "-stream_loop",
                "-1",
                "-i",
            ])
            .arg(path)
            .args([
                "-an", "-sn", "-dn", "-vf", &vf, "-pix_fmt", "bgr0", "-f", "rawvideo", "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("failed to capture ffmpeg stdout"))?;

        let frame_bytes = (target_w as usize) * (target_h as usize) * 4;
        let frame_delay = Duration::from_secs_f64(1.0 / (fps as f64));

        Ok(Self {
            child,
            stdout,
            width: target_w,
            height: target_h,
            frame_delay,
            frame_bytes,
        })
    }

    /// Read the next full BGRX8888 frame directly into `buf`.
    pub fn read_next_frame(&mut self, buf: &mut Vec<u8>) -> Result<(), VideoError> {
        buf.resize(self.frame_bytes, 0);
        self.stdout.read_exact(buf)?;
        Ok(())
    }
}

impl Drop for VideoStream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
        .args(["-hide_banner", "-loglevel", "error", "-i"])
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
}
