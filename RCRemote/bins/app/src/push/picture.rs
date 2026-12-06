use rcremote::codec;
use rcremote::rate::adaptive::Stage;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Picture {
    pub width: usize,
    pub height: usize,
    pub format: u8,
}

impl Picture {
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
        let format = if true_color
            && !stage.standard_color
            && width * height * 4 <= rcremote::assembler::MAX_FRAME_BYTES
        {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
