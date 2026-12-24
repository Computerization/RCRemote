use rcremote::assembler::MAX_FRAME_BYTES;
use rcremote::codec;
use rcremote::rate::adaptive::Stage;
use std::borrow::Cow;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Picture {
    pub width: usize,
    pub height: usize,
    pub format: u8,
}

impl Picture {
    pub fn hardware_window(width: usize, height: usize) -> Self {
        // Keep ScreenInfo and hit testing at the actual window size. The
        // encoder needs even dimensions and has an independent pixel limit.
        let width = width as f64;
        let height = height as f64;
        let scale = (4096.0 / width.max(height))
            .min((f64::from(4096 * 2304) / (width * height)).sqrt())
            .min(1.0);
        Self {
            width: ((width * scale) as usize & !1).max(1),
            height: ((height * scale) as usize & !1).max(1),
            format: codec::FMT_BGRA,
        }
    }

    pub fn new(width: usize, height: usize, true_color: bool, stage: Stage) -> Self {
        let longest = width.max(height);
        let edge = usize::from(stage.max_edge);
        let (width, height) = if edge != 0 && longest > edge {
            (
                (width * edge / longest).max(1),
                (height * edge / longest).max(1),
            )
        } else {
            (width, height)
        };
        let format = if true_color && !stage.standard_color {
            codec::FMT_BGRA
        } else {
            codec::FMT_RGB565
        };
        Self {
            width,
            height,
            format,
        }
    }

    pub fn stride(self) -> usize {
        self.width * 4
    }

    /// Keep a delivered RGB565 baseline when its full-size BGRA alternative
    /// needs compression to fit. Retry the preferred format on a keyframe or settings change.
    pub fn for_update(
        self,
        previous: Option<Self>,
        retry_true_color: bool,
        max_payload_bytes: usize,
    ) -> Self {
        let fallback = Self {
            format: codec::FMT_RGB565,
            ..self
        };
        if self.format == codec::FMT_BGRA
            && !retry_true_color
            && self.stride() * self.height > max_payload_bytes.min(MAX_FRAME_BYTES)
            && previous == Some(fallback)
        {
            fallback
        } else {
            self
        }
    }

    /// Encode a complete frame and return the format actually sent on the wire.
    pub fn encode_full(
        self,
        bgra: &[u8],
        level: u32,
        max_payload_bytes: usize,
    ) -> Option<(Self, Vec<u8>)> {
        let pixels = self.width * self.height;
        if bgra.len() != pixels * 4 {
            return None;
        }
        let limit = max_payload_bytes.min(MAX_FRAME_BYTES);
        if self.format == codec::FMT_BGRA {
            if let Some(payload) = full_payload(Cow::Borrowed(bgra), level, limit) {
                return Some((self, payload));
            }
        }
        let mut rgb565 = Vec::new();
        codec::bgra_to_rgb565(bgra, pixels, &mut rgb565);
        let picture = Self {
            format: codec::FMT_RGB565,
            ..self
        };
        full_payload(Cow::Owned(rgb565), level, limit).map(|payload| (picture, payload))
    }

    pub fn pixels(
        self,
        source: &Arc<Vec<u8>>,
        width: usize,
        height: usize,
        stride: usize,
    ) -> Arc<Vec<u8>> {
        if (self.width, self.height, self.stride()) == (width, height, stride) {
            return source.clone();
        }
        // Average each covered rectangle once. The full source remains available
        // for a new keyframe even when DXGI reports that the screen is static.
        let mut output = Vec::with_capacity(self.stride() * self.height);
        for y in 0..self.height {
            let rows = y * height / self.height..(y + 1) * height / self.height;
            for x in 0..self.width {
                let left = x * width / self.width;
                let right = (x + 1) * width / self.width;
                let mut sum = [0u64; 3];
                for row in rows.clone() {
                    for pixel in
                        source[row * stride + left * 4..row * stride + right * 4].chunks_exact(4)
                    {
                        sum[0] += u64::from(pixel[0]);
                        sum[1] += u64::from(pixel[1]);
                        sum[2] += u64::from(pixel[2]);
                    }
                }
                let count = (rows.len() * (right - left)) as u64;
                output.extend(sum.map(|value| (value / count) as u8));
                output.push(255);
            }
        }
        Arc::new(output)
    }

    pub fn window_hardware_pixels(
        self,
        source: &Arc<Vec<u8>>,
        width: usize,
        height: usize,
        stride: usize,
    ) -> Arc<Vec<u8>> {
        if (self.width, self.height, self.stride()) == (width, height, stride) {
            return source.clone();
        }
        if !(self.width..=self.width + 1).contains(&width)
            || !(self.height..=self.height + 1).contains(&height)
        {
            return self.pixels(source, width, height, stride);
        }
        let row_bytes = self.stride();
        let mut cropped = Vec::with_capacity(row_bytes * self.height);
        for row in source.chunks_exact(stride).take(self.height) {
            cropped.extend_from_slice(&row[..row_bytes]);
        }
        Arc::new(cropped)
    }

    pub fn encode_lossless(
        self,
        bgra: &[u8],
        level: u32,
        max_payload_bytes: usize,
    ) -> Option<Vec<u8>> {
        if self.format != codec::FMT_BGRA || bgra.len() != self.stride() * self.height {
            return None;
        }
        full_payload(Cow::Borrowed(bgra), level, max_payload_bytes.min(MAX_FRAME_BYTES))
    }
}

fn full_payload(source: Cow<'_, [u8]>, level: u32, limit: usize) -> Option<Vec<u8>> {
    if source.len() > limit {
        let mut compressed = codec::compress_frame_bounded(&source, level, limit)?;
        compressed.shrink_to_fit();
        return Some(compressed);
    }
    // The wire format uses raw pixels if compression saves at most 128 bytes.
    let budget = source.len().saturating_sub(129);
    Some(codec::compress_frame_bounded(&source, level, budget).unwrap_or_else(|| source.into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_encoder_aligns_odd_bounds_and_copies_whole_pixels() {
        let picture = Picture::hardware_window(2461, 1900);
        assert_eq!((picture.width, picture.height), (2460, 1900));
        let picture = Picture::hardware_window(5, 3);
        let source = Arc::new((0..60).collect());
        let pixels = picture.window_hardware_pixels(&source, 5, 3, 20);
        assert_eq!(pixels[..16], source[..16]);
        assert_eq!(pixels[16..], source[20..36]);
    }

    #[test]
    fn box_scaling_keeps_aspect_ratio_and_respects_capture_stride() {
        let picture = Picture::new(
            4,
            2,
            true,
            Stage {
                max_edge: 2,
                ..Stage::default()
            },
        );
        let row = [
            0, 20, 40, 255, 100, 120, 140, 255, 20, 40, 60, 255, 20, 40, 60, 255, 255, 255, 255,
            255,
        ];
        let source = Arc::new(row.repeat(2));
        assert_eq!(
            picture,
            Picture {
                width: 2,
                height: 1,
                format: codec::FMT_BGRA
            }
        );
        assert_eq!(
            picture.pixels(&source, 4, 2, 20).as_slice(),
            &[50, 70, 90, 255, 20, 40, 60, 255]
        );
    }

    #[test]
    fn full_frame_accepts_the_exact_compressed_limit() {
        let source = [17u8; 4096];
        let payload = full_payload(Cow::Borrowed(&source), 1, 512).unwrap();
        assert_eq!(
            full_payload(Cow::Borrowed(&source), 1, payload.len()).unwrap(),
            payload
        );
        assert!(full_payload(Cow::Borrowed(&source), 1, payload.len() - 1).is_none());
        let picture = Picture::new(32, 32, true, Stage::default());
        assert!(picture.encode_full(&source, 1, 1).is_none());
    }

    #[test]
    fn native_8k_full_frames_choose_the_format_that_fits() {
        let (width, height) = (7680, 4320);
        let picture = Picture::new(width, height, true, Stage::default());
        assert_eq!(picture.format, codec::FMT_BGRA);
        let mut pixels =
            [3u8, 6, 5, 255, 4, 5, 6, 255, 5, 4, 7, 255, 6, 7, 4, 255].repeat(width * height / 4);
        assert!(pixels.len() > MAX_FRAME_BYTES);
        {
            let start = std::time::Instant::now();
            let (sent, payload) = picture.encode_full(&pixels, 1, MAX_FRAME_BYTES).unwrap();
            let elapsed = start.elapsed();
            assert_eq!(sent, picture);
            assert!(payload.len() <= MAX_FRAME_BYTES);
            assert!(codec::decompress(&payload, pixels.len()).unwrap() == pixels);
            eprintln!(
                "native 8K BGRA: raw={} wire={} encode_ms={}",
                pixels.len(),
                payload.len(),
                elapsed.as_millis(),
            );
        }

        let mut noise = 0xfc6a_9e43_e2f8_510du64;
        for pixel in pixels.chunks_exact_mut(4) {
            noise ^= noise << 13;
            noise ^= noise >> 7;
            noise ^= noise << 17;
            pixel[..3].copy_from_slice(&noise.to_le_bytes()[..3]);
            pixel[3] = 255;
        }
        let start = std::time::Instant::now();
        let (sent, payload) = picture.encode_full(&pixels, 1, MAX_FRAME_BYTES).unwrap();
        let elapsed = start.elapsed();
        assert_eq!((sent.width, sent.height), (width, height));
        assert_eq!(sent.format, codec::FMT_RGB565);
        assert_eq!(payload.len(), width * height * 2);
        let mut expected = Vec::new();
        codec::bgra_to_rgb565(&pixels[..64], 16, &mut expected);
        assert!(payload.starts_with(&expected));
        assert_eq!(picture.for_update(Some(sent), false, MAX_FRAME_BYTES), sent);
        assert_eq!(
            picture.for_update(Some(sent), true, MAX_FRAME_BYTES),
            picture
        );
        eprintln!(
            "native 8K noise: raw={} RGB565_wire={} encode_ms={}",
            pixels.len(),
            payload.len(),
            elapsed.as_millis(),
        );
    }
}
