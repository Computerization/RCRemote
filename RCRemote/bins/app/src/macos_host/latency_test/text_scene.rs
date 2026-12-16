//! Single-pixel text target carried inside the usual moving loopback fixture.

const LEFT: usize = 100;
const TOP: usize = 100;
const WIDTH: usize = 444;
const HEIGHT: usize = 132;
const PAPER: [u8; 3] = [235, 237, 241];
const BLACK: [u8; 3] = [12, 15, 18];
const COLORS: [[u8; 3]; 3] = [[232, 75, 36], [24, 53, 240], [39, 155, 29]];
const HALO: usize = 4;
const GROUPS: usize = HALO + 1;
const GLYPHS: [[u8; 7]; 12] = [
    [14, 17, 17, 30, 20, 18, 17],
    [14, 17, 16, 16, 16, 17, 14],
    [31, 16, 16, 30, 16, 16, 31],
    [17, 27, 21, 21, 17, 17, 17],
    [14, 17, 17, 17, 17, 17, 14],
    [31, 4, 4, 4, 4, 4, 4],
    [17, 17, 17, 31, 17, 17, 17],
    [14, 17, 1, 2, 4, 8, 31],
    [14, 17, 1, 6, 1, 17, 14],
    [2, 6, 10, 18, 31, 2, 2],
    [4, 4, 4, 4, 4, 0, 4],
    [0, 0, 0, 0, 0, 0, 0],
];

pub(super) struct TextScene {
    pixels: Vec<[u8; 3]>,
}

impl TextScene {
    pub(super) fn new() -> Self {
        let mut pixels = vec![PAPER; WIDTH * HEIGHT];
        for row in 0..12 {
            for letter in 0..60 {
                let glyph = GLYPHS[(row + letter) % GLYPHS.len()];
                let (ink, spacing) = if row < 6 {
                    (BLACK, 7)
                } else {
                    (COLORS[(row + letter) % COLORS.len()], 5)
                };
                for (y, bits) in glyph.into_iter().enumerate() {
                    for x in 0..5 {
                        if bits & (16 >> x) != 0 {
                            pixels[(5 + row * 10 + y) * WIDTH + 5 + letter * spacing + x] = ink;
                        }
                    }
                }
            }
        }
        Self { pixels }
    }

    pub(super) fn paint_bgra(&self, plane: &mut [u8], stride: usize) {
        for (y, source) in self.pixels.chunks_exact(WIDTH).enumerate() {
            let offset = (TOP + y) * stride + LEFT * 4;
            let output = &mut plane[offset..offset + WIDTH * 4];
            for (pixel, &[b, g, r]) in output.chunks_exact_mut(4).zip(source) {
                pixel.copy_from_slice(&[b, g, r, 255]);
            }
        }
    }

    pub(super) fn paint_nv12(
        &self,
        luma: &mut [u8],
        y_stride: usize,
        chroma: &mut [u8],
        uv_stride: usize,
    ) {
        for (y, source) in self.pixels.chunks_exact(WIDTH).enumerate() {
            let offset = (TOP + y) * y_stride + LEFT;
            for (value, &[b, g, r]) in luma[offset..offset + WIDTH].iter_mut().zip(source) {
                let [b, g, r] = [b, g, r].map(i32::from);
                *value = (16 + ((1016 * b + 10064 * g + 2991 * r + 8192) >> 14)) as u8;
            }
        }
        for y in (0..HEIGHT).step_by(2) {
            let offset = ((TOP + y) / 2) * uv_stride + LEFT;
            for (x, pair) in chroma[offset..offset + WIDTH]
                .chunks_exact_mut(2)
                .enumerate()
            {
                let index = y * WIDTH + x * 2;
                let mut sum = [0; 3];
                for pixel in [index, index + 1, index + WIDTH, index + WIDTH + 1] {
                    for (out, value) in sum.iter_mut().zip(self.pixels[pixel]) {
                        *out += i32::from(value);
                    }
                }
                let [b, g, r] = sum;
                pair[0] =
                    (128 + ((7196 * b - 5547 * g - 1649 * r + 32768) >> 16)).clamp(16, 240) as u8;
                pair[1] =
                    (128 + ((-660 * b - 6536 * g + 7196 * r + 32768) >> 16)).clamp(16, 240) as u8;
            }
        }
    }
}

struct Pixel {
    x: usize,
    y: usize,
    original: [u8; 3],
    group: usize,
}

struct TextErrors {
    id: (u32, u32),
    black: f64,
    colored: f64,
}

pub(super) struct TextQuality {
    samples: Vec<Pixel>,
    channels: [usize; GROUPS],
    total: [u64; GROUPS],
    worst: [f64; GROUPS],
    colored_channels: usize,
    colored_worst: f64,
    frames: usize,
    halo_chroma: u64,
    frames_by_id: Vec<TextErrors>,
}

impl TextQuality {
    pub(super) fn new() -> Self {
        let scene = TextScene::new();
        let mut halo = vec![false; scene.pixels.len()];
        for (index, color) in scene.pixels.iter().copied().enumerate() {
            if !COLORS.contains(&color) {
                continue;
            }
            let (x, y) = (index % WIDTH, index / WIDTH);
            for row in y.saturating_sub(2)..=(y + 2).min(HEIGHT - 1) {
                for col in x.saturating_sub(2)..=(x + 2).min(WIDTH - 1) {
                    halo[row * WIDTH + col] = true;
                }
            }
        }
        let mut channels = [0; GROUPS];
        let samples = scene
            .pixels
            .into_iter()
            .enumerate()
            .filter_map(|(index, original)| {
                let group = if original == BLACK {
                    0
                } else if let Some(hue) = COLORS.iter().position(|ink| *ink == original) {
                    hue + 1
                } else if halo[index] {
                    HALO
                } else {
                    return None;
                };
                channels[group] += 3;
                Some(Pixel {
                    x: LEFT + index % WIDTH,
                    y: TOP + index / WIDTH,
                    original,
                    group,
                })
            })
            .collect();
        assert!(channels.iter().all(|&count| count > 0));
        Self {
            samples,
            channels,
            total: [0; GROUPS],
            worst: [0.; GROUPS],
            colored_channels: channels[1..HALO].iter().sum(),
            colored_worst: 0.,
            frames: 0,
            halo_chroma: 0,
            frames_by_id: Vec::new(),
        }
    }

    pub(super) fn observe(&mut self, bgra: &[u8], stride: usize, id: (u32, u32)) {
        let mut errors = [0; GROUPS];
        for sample in &self.samples {
            let offset = sample.y * stride + sample.x * 4;
            let [b, g, r] = std::array::from_fn::<_, 3, _>(|c| {
                i16::from(bgra[offset + c]) - i16::from(sample.original[c])
            });
            errors[sample.group] +=
                u64::from(b.unsigned_abs() + g.unsigned_abs() + r.unsigned_abs());
            if sample.group == HALO {
                self.halo_chroma += u64::from((b - g).unsigned_abs() + (r - g).unsigned_abs());
            }
        }
        let means = std::array::from_fn::<_, GROUPS, _>(|group| {
            errors[group] as f64 / self.channels[group] as f64
        });
        for group in 0..GROUPS {
            self.total[group] += errors[group];
            self.worst[group] = self.worst[group].max(means[group]);
        }
        let colored = errors[1..HALO].iter().sum::<u64>() as f64 / self.colored_channels as f64;
        self.colored_worst = self.colored_worst.max(colored);
        self.frames_by_id.push(TextErrors {
            id,
            black: means[0],
            colored,
        });
        self.frames += 1;
    }

    pub(super) fn report(&self, route: &str, codec: &str) {
        assert_ne!(self.frames, 0, "expected decoded text samples");
        let mean =
            |group: usize| self.total[group] as f64 / (self.channels[group] * self.frames) as f64;
        let halo_chroma = self.halo_chroma as f64 / (self.channels[HALO] / 3 * 2 * self.frames) as f64;
        let colored = self.total[1..HALO].iter().sum::<u64>() as f64
            / (self.colored_channels * self.frames) as f64;
        eprintln!(
            "Mac decoded-text route={route} codec={codec} samples={} black_mae={:.3} colored_mae={:.3} black_worst={:.3} colored_worst={:.3} halo_rgb_mae={:.3} halo_chroma_mae={halo_chroma:.3}",
            self.frames, mean(0), colored, self.worst[0], self.colored_worst, mean(HALO),
        );
        eprintln!(
            "Mac decoded-text-hues route={route} codec={codec} blue_worst={:.6} red_worst={:.6} green_worst={:.6} black_worst={:.6}",
            self.worst[1], self.worst[2], self.worst[3], self.worst[0],
        );
    }

    pub(super) fn report_frame_types(
        &self,
        route: &str,
        sent: &std::collections::HashMap<(u32, u32), (bool, u64)>,
    ) {
        let mut counts = [0; 2];
        let mut worst_black = [0.0_f64; 2];
        let mut worst_colored = [0.0_f64; 2];
        let trace = std::env::var_os("RCR_LATENCY_TRACE_PREDICTIVE_BUDGET").is_some();
        for frame in &self.frames_by_id {
            let Some(&(keyframe, sequence)) = sent.get(&frame.id) else { continue };
            let group = usize::from(keyframe);
            counts[group] += 1;
            worst_black[group] = worst_black[group].max(frame.black);
            worst_colored[group] = worst_colored[group].max(frame.colored);
            if trace {
                eprintln!(
                    "Mac decoded-text-frame route={route} epoch={} frame={} sequence={sequence} key={group} black={:.6} colored={:.6}",
                    frame.id.0, frame.id.1, frame.black, frame.colored,
                );
            }
        }
        let unmatched = self.frames_by_id.len() - counts.iter().sum::<usize>();
        for (group, frame_type) in ["predicted", "keyframe"].into_iter().enumerate() {
            if counts[group] > 0 {
                eprintln!(
                    "Mac decoded-text-frame-type route={route} type={frame_type} samples={} unmatched={unmatched} black_worst={:.3} colored_worst={:.3}",
                    counts[group], worst_black[group], worst_colored[group],
                );
            }
        }
    }
}
