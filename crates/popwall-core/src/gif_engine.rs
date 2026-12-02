use crate::config::ScaleMode;
use image::codecs::gif::GifDecoder;
use image::imageops::{self, FilterType};
use image::{AnimationDecoder, Frame, ImageBuffer, Rgba, RgbaImage};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;

/// Default maximum LZ4 cache size in RAM for a single GIF (48 MiB).
/// GIFs whose compressed frames exceed this budget automatically switch to
/// 1-frame-at-a-time streaming mode (`GifStream`) so daemon RAM stays bounded.
pub const DEFAULT_GIF_CACHE_BUDGET_BYTES: usize = 48 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum GifError {
    #[error("failed to open GIF file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to decode GIF: {0}")]
    Image(#[from] image::ImageError),
    #[error("GIF contains no frames")]
    EmptyAnimation,
}

#[derive(Debug, Clone)]
pub struct GifMetadata {
    pub width: u32,
    pub height: u32,
    pub frame_count: usize,
    pub total_duration: Duration,
}

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    /// Raw RGBA8 pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
    /// Delay before advancing to the next frame.
    pub delay: Duration,
}

#[derive(Debug, Clone)]
pub struct GifAnimation {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<DecodedFrame>,
}

/// Pre-rendered lossless LZ4-compressed BGRX8888 frame.
/// Cuts daemon RAM usage by 5x–15x with zero quality loss while decompressing in <1ms
/// with zero per-frame heap allocations.
#[derive(Debug, Clone)]
pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    /// Raw LZ4-compressed little-endian BGRX8888 bytes (`[B, G, R, 0xFF]`).
    bgrx_lz4: Vec<u8>,
    pub delay: Duration,
}

impl RenderedFrame {
    pub fn from_bgrx(width: u32, height: u32, bgrx: &[u8], delay: Duration) -> Self {
        let bgrx_lz4 = lz4_flex::block::compress(bgrx);
        Self {
            width,
            height,
            bgrx_lz4,
            delay,
        }
    }

    /// Compressed size in bytes currently held in RAM.
    pub fn compressed_bytes(&self) -> usize {
        self.bgrx_lz4.len()
    }

    /// Decompress this frame losslessly directly into a reusable BGRX buffer
    /// with zero heap allocations once `dst` has sufficient capacity.
    pub fn decompress_into(&self, dst: &mut Vec<u8>) -> Result<(), String> {
        let expected = (self.width as usize) * (self.height as usize) * 4;
        dst.resize(expected, 0);
        let written = lz4_flex::block::decompress_into(&self.bgrx_lz4, dst)
            .map_err(|e| format!("LZ4 frame decompression failed: {e}"))?;
        if written != expected {
            return Err(format!(
                "LZ4 decompressed size mismatch: got {written}, expected {expected}"
            ));
        }
        Ok(())
    }
}

/// Lossless LZ4-compressed RGBA8 frame for low-RAM GUI animated previews.
#[derive(Debug, Clone)]
pub struct CompressedPreviewFrame {
    pub width: u32,
    pub height: u32,
    rgba_lz4: Vec<u8>,
    pub delay: Duration,
}

impl CompressedPreviewFrame {
    pub fn from_rgba(width: u32, height: u32, rgba: &[u8], delay: Duration) -> Self {
        Self {
            width,
            height,
            rgba_lz4: lz4_flex::block::compress(rgba),
            delay,
        }
    }

    pub fn compressed_bytes(&self) -> usize {
        self.rgba_lz4.len()
    }

    pub fn decompress_into(&self, dst: &mut Vec<u8>) -> Result<(), String> {
        let expected = (self.width as usize) * (self.height as usize) * 4;
        dst.resize(expected, 0);
        let written = lz4_flex::block::decompress_into(&self.rgba_lz4, dst)
            .map_err(|e| format!("LZ4 preview decompression failed: {e}"))?;
        if written != expected {
            return Err(format!(
                "LZ4 preview size mismatch: got {written}, expected {expected}"
            ));
        }
        Ok(())
    }
}

/// Result of streaming-loading a GIF for one or more target monitor resolutions.
pub enum GifLoadResult {
    /// All frames fit comfortably inside the LZ4 RAM budget.
    Cached {
        frames_per_target: Vec<Vec<RenderedFrame>>,
        frame_count: usize,
        cache_bytes: u64,
    },
    /// Compressed frames exceeded `max_cache_bytes`; caller should use `GifStream`
    /// to keep only a single frame in RAM at a time.
    ExceedsBudget,
}

fn frame_delay_duration(frame: &Frame) -> Duration {
    let (numer, denom) = frame.delay().numer_denom_ms();
    let ms = if denom == 0 {
        100
    } else {
        let raw_ms = (numer as u64) / (denom as u64);
        // Standard browser/GIF behavior: 0ms or <=10ms delays default to 100ms
        if raw_ms <= 10 {
            100
        } else {
            raw_ms
        }
    };
    Duration::from_millis(ms)
}

/// Stream-decode a GIF file one frame at a time and build LZ4-compressed frames for each
/// unique target resolution `(width, height)`.
///
/// Unlike `GifAnimation::from_file` + `render_for_target`, this NEVER holds all uncompressed
/// RGBA frames in memory at once, eliminating the multi-hundred-MB peak RAM spike on load.
/// If the compressed cache exceeds `max_cache_bytes` (when > 0), it aborts early and returns
/// `GifLoadResult::ExceedsBudget`.
pub fn render_gif_file_for_targets(
    path: &Path,
    targets: &[(u32, u32)],
    scale_mode: ScaleMode,
    bg_rgb: [u8; 3],
    max_cache_bytes: usize,
) -> Result<GifLoadResult, GifError> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let decoder = GifDecoder::new(reader)?;
    let frames_iter = decoder.into_frames();

    let mut frames_per_target: Vec<Vec<RenderedFrame>> =
        targets.iter().map(|_| Vec::new()).collect();
    let mut frame_count: usize = 0;
    let mut cache_bytes: usize = 0;
    let mut bgrx_scratch: Vec<u8> = Vec::new();

    for frame_res in frames_iter {
        let frame = frame_res?;
        let delay = frame_delay_duration(&frame);
        let buffer = frame.into_buffer();
        let src_w = buffer.width();
        let src_h = buffer.height();
        let src_raw = buffer.into_raw();

        for (target_idx, &(tw, th)) in targets.iter().enumerate() {
            let tw = tw.max(1);
            let th = th.max(1);
            scale_rgba_to_bgrx_into(
                &src_raw,
                src_w,
                src_h,
                tw,
                th,
                scale_mode,
                bg_rgb,
                &mut bgrx_scratch,
            );
            let rendered = RenderedFrame::from_bgrx(tw, th, &bgrx_scratch, delay);
            cache_bytes += rendered.compressed_bytes();
            frames_per_target[target_idx].push(rendered);
        }

        frame_count += 1;
        if max_cache_bytes > 0 && cache_bytes > max_cache_bytes {
            return Ok(GifLoadResult::ExceedsBudget);
        }
    }

    if frame_count == 0 {
        return Err(GifError::EmptyAnimation);
    }

    Ok(GifLoadResult::Cached {
        frames_per_target,
        frame_count,
        cache_bytes: cache_bytes as u64,
    })
}

/// Stream-decode a GIF at its native resolution (capped at `max_dims`, NEVER upscaling) into a
/// single shared LZ4 frame list for GPU-scaled backends (X11 XRender).
///
/// Compared to pre-upscaling to 1080p/4K monitor dimensions, this cuts GIF RAM usage and
/// per-frame LZ4 decompression + SHM upload bandwidth by 5x–20x.
pub fn render_gif_file_native_capped(
    path: &Path,
    max_dims: (u32, u32),
    bg_rgb: [u8; 3],
    max_cache_bytes: usize,
) -> Result<GifLoadResult, GifError> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let decoder = GifDecoder::new(reader)?;
    let frames_iter = decoder.into_frames();

    let mut frames: Vec<RenderedFrame> = Vec::new();
    let mut frame_count: usize = 0;
    let mut cache_bytes: usize = 0;
    let mut bgrx_scratch: Vec<u8> = Vec::new();
    let max_w = max_dims.0.max(2);
    let max_h = max_dims.1.max(2);

    for frame_res in frames_iter {
        let frame = frame_res?;
        let delay = frame_delay_duration(&frame);
        let buffer = frame.into_buffer();
        let src_w = buffer.width().max(1);
        let src_h = buffer.height().max(1);

        let (out_w, out_h) = if src_w <= max_w && src_h <= max_h {
            rgba_to_bgrx_into(buffer.as_raw(), bg_rgb, &mut bgrx_scratch);
            (src_w, src_h)
        } else {
            let scale = (max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64);
            let nw = ((src_w as f64 * scale).round() as u32).max(1);
            let nh = ((src_h as f64 * scale).round() as u32).max(1);
            let resized = imageops::resize(&buffer, nw, nh, FilterType::Triangle);
            rgba_to_bgrx_into(resized.as_raw(), bg_rgb, &mut bgrx_scratch);
            (nw, nh)
        };

        let rendered = RenderedFrame::from_bgrx(out_w, out_h, &bgrx_scratch, delay);
        cache_bytes += rendered.compressed_bytes();
        frames.push(rendered);

        frame_count += 1;
        if max_cache_bytes > 0 && cache_bytes > max_cache_bytes {
            return Ok(GifLoadResult::ExceedsBudget);
        }
    }

    if frame_count == 0 {
        return Err(GifError::EmptyAnimation);
    }

    Ok(GifLoadResult::Cached {
        frames_per_target: vec![frames],
        frame_count,
        cache_bytes: cache_bytes as u64,
    })
}

/// Low-RAM streaming GIF decoder that decodes and scales one frame at a time from disk,
/// looping seamlessly forever. Ideal for very large or high-resolution GIFs.
pub struct GifStream {
    path: PathBuf,
    frames: Option<image::Frames<'static>>,
    scale_mode: ScaleMode,
    bg_rgb: [u8; 3],
}

impl GifStream {
    pub fn open(path: &Path, scale_mode: ScaleMode, bg_rgb: [u8; 3]) -> Result<Self, GifError> {
        let mut stream = Self {
            path: path.to_path_buf(),
            frames: None,
            scale_mode,
            bg_rgb,
        };
        stream.reopen()?;
        Ok(stream)
    }

    fn reopen(&mut self) -> Result<(), GifError> {
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let decoder = GifDecoder::new(reader)?;
        self.frames = Some(decoder.into_frames());
        Ok(())
    }

    /// Decode the next raw RGBA frame from the GIF, looping back to frame 0 at EOF.
    pub fn next_rgba_frame(&mut self) -> Result<DecodedFrame, GifError> {
        for _attempt in 0..2 {
            if self.frames.is_none() {
                self.reopen()?;
            }
            if let Some(iter) = self.frames.as_mut() {
                match iter.next() {
                    Some(Ok(frame)) => {
                        let delay = frame_delay_duration(&frame);
                        let buffer = frame.into_buffer();
                        return Ok(DecodedFrame {
                            width: buffer.width(),
                            height: buffer.height(),
                            rgba: buffer.into_raw(),
                            delay,
                        });
                    }
                    Some(Err(err)) => return Err(GifError::Image(err)),
                    None => {
                        // End of GIF loop; reopen from frame 0
                        self.frames = None;
                    }
                }
            }
        }
        Err(GifError::EmptyAnimation)
    }

    /// Scale a decoded RGBA frame into `dst` as BGRX8888 for `(target_w, target_h)`.
    pub fn scale_frame_into(
        &self,
        frame: &DecodedFrame,
        target_w: u32,
        target_h: u32,
        dst: &mut Vec<u8>,
    ) {
        scale_rgba_to_bgrx_into(
            &frame.rgba,
            frame.width,
            frame.height,
            target_w.max(1),
            target_h.max(1),
            self.scale_mode,
            self.bg_rgb,
            dst,
        );
    }
}

/// Stream-decode a GIF into downscaled, LZ4-compressed preview frames for the GUI.
/// Keeps GUI RAM & GPU VRAM usage tiny even for large 1080p/4K GIFs.
pub fn load_gif_preview(
    path: &Path,
    max_width: u32,
    max_frames: usize,
) -> Result<(u32, u32, usize, Vec<CompressedPreviewFrame>), GifError> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let decoder = GifDecoder::new(reader)?;
    let iter = decoder.into_frames();

    let mut orig_w = 0u32;
    let mut orig_h = 0u32;
    let mut total_frames = 0usize;
    let mut frames = Vec::new();
    let max_width = max_width.max(64);
    let max_frames = max_frames.max(1);

    for frame_res in iter {
        let frame = frame_res?;
        let delay = frame_delay_duration(&frame);
        let buffer = frame.into_buffer();
        if total_frames == 0 {
            orig_w = buffer.width();
            orig_h = buffer.height();
        }
        total_frames += 1;

        if frames.len() < max_frames {
            let (pw, ph, rgba) = if buffer.width() > max_width {
                let scale = max_width as f64 / buffer.width().max(1) as f64;
                let new_w = max_width;
                let new_h = ((buffer.height() as f64 * scale).round() as u32).max(1);
                let resized = imageops::resize(&buffer, new_w, new_h, FilterType::Triangle);
                (new_w, new_h, resized.into_raw())
            } else {
                let w = buffer.width();
                let h = buffer.height();
                (w, h, buffer.into_raw())
            };
            frames.push(CompressedPreviewFrame::from_rgba(pw, ph, &rgba, delay));
        }
    }

    if total_frames == 0 {
        return Err(GifError::EmptyAnimation);
    }

    Ok((orig_w, orig_h, total_frames, frames))
}

impl GifAnimation {
    /// Load and decode all frames of an animated GIF from disk.
    pub fn from_file(path: &Path) -> Result<Self, GifError> {
        let file = File::open(path)?;
        let reader = BufReader::new(file);
        Self::from_reader(reader)
    }

    /// Decode an animated GIF from any `Read + Seek` stream.
    pub fn from_reader<R: std::io::BufRead + std::io::Seek>(reader: R) -> Result<Self, GifError> {
        let decoder = GifDecoder::new(reader)?;
        let raw_frames = decoder.into_frames().collect_frames()?;
        if raw_frames.is_empty() {
            return Err(GifError::EmptyAnimation);
        }

        let width = raw_frames[0].buffer().width();
        let height = raw_frames[0].buffer().height();

        let frames = raw_frames
            .into_iter()
            .map(|frame| {
                let delay = frame_delay_duration(&frame);
                let buffer = frame.into_buffer();
                DecodedFrame {
                    width: buffer.width(),
                    height: buffer.height(),
                    rgba: buffer.into_raw(),
                    delay,
                }
            })
            .collect();

        Ok(Self {
            width,
            height,
            frames,
        })
    }

    pub fn metadata(&self) -> GifMetadata {
        let total_duration = self.frames.iter().map(|f| f.delay).sum();
        GifMetadata {
            width: self.width,
            height: self.height,
            frame_count: self.frames.len(),
            total_duration,
        }
    }

    /// Pre-scale and convert every frame to target monitor dimensions in BGRX8888 format.
    pub fn render_for_target(
        &self,
        target_w: u32,
        target_h: u32,
        scale_mode: ScaleMode,
        bg_rgb: [u8; 3],
    ) -> Vec<RenderedFrame> {
        let target_w = target_w.max(1);
        let target_h = target_h.max(1);
        let mut scratch = Vec::with_capacity((target_w as usize) * (target_h as usize) * 4);

        self.frames
            .iter()
            .map(|frame| {
                scale_rgba_to_bgrx_into(
                    &frame.rgba,
                    frame.width,
                    frame.height,
                    target_w,
                    target_h,
                    scale_mode,
                    bg_rgb,
                    &mut scratch,
                );
                RenderedFrame::from_bgrx(target_w, target_h, &scratch, frame.delay)
            })
            .collect()
    }
}

/// Compute effective delay taking playback `speed` and `max_fps` into account.
pub fn effective_delay(base_delay: Duration, speed: f32, max_fps: u32) -> Duration {
    let speed = speed.clamp(0.1, 4.0);
    let scaled_ms = (base_delay.as_secs_f64() * 1000.0 / (speed as f64)).max(16.0);
    let min_ms = if max_fps > 0 {
        1000.0 / (max_fps as f64)
    } else {
        16.0
    };
    Duration::from_millis(scaled_ms.max(min_ms).round() as u64)
}

/// Scale an RGBA8 source frame into a newly allocated `target_w x target_h` BGRX8888 buffer.
pub fn scale_rgba_to_bgrx(
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
    scale_mode: ScaleMode,
    bg_rgb: [u8; 3],
) -> Vec<u8> {
    let mut out = Vec::with_capacity((target_w as usize) * (target_h as usize) * 4);
    scale_rgba_to_bgrx_into(
        src_rgba, src_w, src_h, target_w, target_h, scale_mode, bg_rgb, &mut out,
    );
    out
}

/// Scale an RGBA8 source frame directly into a reusable `target_w x target_h` BGRX8888 buffer
/// without cloning the source slice.
#[allow(clippy::too_many_arguments)]
pub fn scale_rgba_to_bgrx_into(
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
    scale_mode: ScaleMode,
    bg_rgb: [u8; 3],
    dst: &mut Vec<u8>,
) {
    let fallback;
    let src_view: ImageBuffer<Rgba<u8>, &[u8]> =
        match ImageBuffer::<Rgba<u8>, &[u8]>::from_raw(src_w, src_h, src_rgba) {
            Some(v) => v,
            None => {
                fallback = RgbaImage::new(src_w.max(1), src_h.max(1));
                ImageBuffer::<Rgba<u8>, &[u8]>::from_raw(
                    fallback.width(),
                    fallback.height(),
                    fallback.as_raw(),
                )
                .unwrap()
            }
        };

    // Fast path: source already matches target dimensions (no resize needed)
    if src_w == target_w && src_h == target_h {
        rgba_to_bgrx_into(src_view.as_raw(), bg_rgb, dst);
        return;
    }

    let canvas: RgbaImage = match scale_mode {
        ScaleMode::Stretch => imageops::resize(&src_view, target_w, target_h, FilterType::Triangle),
        ScaleMode::Fill => {
            let scale_x = target_w as f64 / src_w.max(1) as f64;
            let scale_y = target_h as f64 / src_h.max(1) as f64;
            let scale = scale_x.max(scale_y);
            let new_w = ((src_w as f64 * scale).round() as u32).max(target_w);
            let new_h = ((src_h as f64 * scale).round() as u32).max(target_h);
            let resized = imageops::resize(&src_view, new_w, new_h, FilterType::Triangle);
            let crop_x = (new_w - target_w) / 2;
            let crop_y = (new_h - target_h) / 2;
            imageops::crop_imm(&resized, crop_x, crop_y, target_w, target_h).to_image()
        }
        ScaleMode::Fit => {
            let scale_x = target_w as f64 / src_w.max(1) as f64;
            let scale_y = target_h as f64 / src_h.max(1) as f64;
            let scale = scale_x.min(scale_y);
            let new_w = ((src_w as f64 * scale).round() as u32).clamp(1, target_w);
            let new_h = ((src_h as f64 * scale).round() as u32).clamp(1, target_h);
            let resized = imageops::resize(&src_view, new_w, new_h, FilterType::Triangle);
            let mut bg = RgbaImage::from_pixel(
                target_w,
                target_h,
                Rgba([bg_rgb[0], bg_rgb[1], bg_rgb[2], 255]),
            );
            let offset_x = ((target_w - new_w) / 2) as i64;
            let offset_y = ((target_h - new_h) / 2) as i64;
            imageops::overlay(&mut bg, &resized, offset_x, offset_y);
            bg
        }
        ScaleMode::Center => {
            let mut bg = RgbaImage::from_pixel(
                target_w,
                target_h,
                Rgba([bg_rgb[0], bg_rgb[1], bg_rgb[2], 255]),
            );
            let offset_x = (target_w as i64 - src_w as i64) / 2;
            let offset_y = (target_h as i64 - src_h as i64) / 2;
            imageops::overlay(&mut bg, &src_view, offset_x, offset_y);
            bg
        }
    };

    rgba_to_bgrx_into(canvas.as_raw(), bg_rgb, dst);
}

/// Convert RGBA8 bytes into BGRX8888 (alpha-blended against `bg_rgb`).
pub fn rgba_to_bgrx(rgba: &[u8], bg_rgb: [u8; 3]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    rgba_to_bgrx_into(rgba, bg_rgb, &mut out);
    out
}

/// Convert RGBA8 bytes into a reusable BGRX8888 buffer (alpha-blended against `bg_rgb`).
pub fn rgba_to_bgrx_into(rgba: &[u8], bg_rgb: [u8; 3], out: &mut Vec<u8>) {
    let pixel_bytes = rgba.len() & !3;
    out.resize(pixel_bytes, 0);
    for (px, dst) in rgba[..pixel_bytes]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<4>().0.iter_mut())
    {
        let a = px[3] as u16;
        let (r, g, b) = if a == 255 {
            (px[0], px[1], px[2])
        } else if a == 0 {
            (bg_rgb[0], bg_rgb[1], bg_rgb[2])
        } else {
            let inv = 255 - a;
            let r = ((px[0] as u16 * a + bg_rgb[0] as u16 * inv) / 255) as u8;
            let g = ((px[1] as u16 * a + bg_rgb[1] as u16 * inv) / 255) as u8;
            let b = ((px[2] as u16 * a + bg_rgb[2] as u16 * inv) / 255) as u8;
            (r, g, b)
        };
        dst[0] = b;
        dst[1] = g;
        dst[2] = r;
        dst[3] = 0xFF;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::GifEncoder;
    use image::{Delay, Frame};
    use std::io::Cursor;

    fn make_synthetic_gif_bytes() -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut buf);
            let f1 = Frame::from_parts(
                RgbaImage::from_pixel(4, 4, Rgba([255, 0, 0, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(100, 1),
            );
            let f2 = Frame::from_parts(
                RgbaImage::from_pixel(4, 4, Rgba([0, 0, 255, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(200, 1),
            );
            encoder.encode_frames([f1, f2]).unwrap();
        }
        buf
    }

    #[test]
    fn decode_and_scale_synthetic_gif() {
        let buf = make_synthetic_gif_bytes();
        let anim = GifAnimation::from_reader(Cursor::new(buf)).unwrap();
        assert_eq!(anim.frames.len(), 2);
        assert_eq!(anim.width, 4);
        assert_eq!(anim.height, 4);

        let rendered = anim.render_for_target(8, 6, ScaleMode::Fill, [0, 0, 0]);
        assert_eq!(rendered.len(), 2);
        let mut buf0 = Vec::new();
        rendered[0].decompress_into(&mut buf0).unwrap();
        assert_eq!(buf0.len(), 8 * 6 * 4);
        // Frame 1 is pure red => in BGRX: B=0, G=0, R=255, X=255
        assert_eq!(&buf0[0..4], &[0, 0, 255, 255]);

        // Reuse the same buffer (zero-alloc path)
        let cap_before = buf0.capacity();
        rendered[1].decompress_into(&mut buf0).unwrap();
        assert_eq!(buf0.capacity(), cap_before);
        // Frame 2 is pure blue => in BGRX: B=255, G=0, R=0, X=255
        assert_eq!(&buf0[0..4], &[255, 0, 0, 255]);
        assert!(rendered[0].compressed_bytes() < buf0.len());
    }

    #[test]
    fn streaming_loader_respects_budget_and_loops() {
        let dir = std::env::temp_dir().join("popwall_test_gif_stream");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test.gif");
        std::fs::write(&path, make_synthetic_gif_bytes()).unwrap();

        // Large budget -> cached
        let res =
            render_gif_file_for_targets(&path, &[(8, 6)], ScaleMode::Fill, [0, 0, 0], 1024 * 1024)
                .unwrap();
        match res {
            GifLoadResult::Cached {
                frames_per_target,
                frame_count,
                ..
            } => {
                assert_eq!(frame_count, 2);
                assert_eq!(frames_per_target[0].len(), 2);
            }
            GifLoadResult::ExceedsBudget => panic!("expected cached result"),
        }

        // Tiny budget (1 byte) -> ExceedsBudget
        let res_small =
            render_gif_file_for_targets(&path, &[(8, 6)], ScaleMode::Fill, [0, 0, 0], 1).unwrap();
        assert!(matches!(res_small, GifLoadResult::ExceedsBudget));

        // GifStream loops seamlessly past frame count
        let mut stream = GifStream::open(&path, ScaleMode::Fill, [0, 0, 0]).unwrap();
        let f1 = stream.next_rgba_frame().unwrap();
        let f2 = stream.next_rgba_frame().unwrap();
        let f3 = stream.next_rgba_frame().unwrap();
        assert_eq!(f1.rgba[0..4], [255, 0, 0, 255]);
        assert_eq!(f2.rgba[0..4], [0, 0, 255, 255]);
        assert_eq!(f3.rgba[0..4], [255, 0, 0, 255]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delay_respects_fps_cap_and_speed() {
        let d = effective_delay(Duration::from_millis(50), 2.0, 30);
        // 50ms / 2.0 = 25ms, capped by 30fps (~33ms)
        assert_eq!(d, Duration::from_millis(33));
    }
}
