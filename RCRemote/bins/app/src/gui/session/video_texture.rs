use crate::client::frame_damage::{FrameStamp, Region};
use crate::client::FrameInfo;
use eframe::egui::{self, Color32, ColorImage, Context, ImageData, TextureHandle};
use std::sync::Arc;

const OPTIONS: egui::TextureOptions = egui::TextureOptions::LINEAR;
const BLOCK: usize = 64;
const MAX_VIDEO_UPLOADS: usize = 8;
const MAX_COMPARE_PIXELS: usize = 4096 * 2160;

#[derive(Default)]
pub(super) struct VideoTexture {
    pub(super) handle: Option<TextureHandle>,
    baseline: Option<FrameStamp>,
    full_image: Option<Arc<ColorImage>>,
    video_pixels: Option<Arc<Vec<u8>>>,
    #[cfg(windows)]
    interaction: Option<std::time::Instant>,
    #[cfg(windows)]
    refreshed: Option<std::time::Instant>,
}

impl VideoTexture {
    #[cfg(windows)]
    pub(super) fn note_interaction(&mut self, now: std::time::Instant) {
        if self.refreshed.is_none_or(|t| now.duration_since(t).as_secs() >= 15) {
            self.interaction.get_or_insert(now);
        }
    }

    #[cfg(windows)]
    pub(super) fn refresh_due(&mut self, now: std::time::Instant, identical: bool) -> bool {
        if !identical {
            self.interaction = None;
            return false;
        }
        let Some(at) = self.interaction else { return false };
        let elapsed = now.duration_since(at);
        if elapsed.as_millis() < 1500 { return false; }
        self.interaction = None;
        if elapsed.as_secs() >= 4 { return false; }
        self.refreshed = Some(now);
        true
    }

    pub(super) fn invalidate(&mut self) {
        self.baseline = None;
        self.full_image = None;
        self.video_pixels = None;
    }

    pub(super) fn submit(&mut self, ctx: &Context, frame: &FrameInfo) -> usize {
        let full = Region::full([frame.width, frame.height]);
        let [width, height] = full.size();
        let stamp = frame.damage.stamp();
        let compare_video = frame.hardware_video && frame.stride * height <= MAX_COMPARE_PIXELS * 4;
        let video_damage = self.baseline.zip(stamp).and_then(|(base, stamp)| {
            // H.264 produces a complete canvas. Comparing against the last presented
            // image also covers decoded frames replaced in the mailbox.
            let compatible = stamp.serial > base.serial
                && base
                    == FrameStamp {
                        serial: base.serial,
                        id: base.id,
                        ..stamp
                    };
            if compare_video && compatible {
                video_damage(self.video_pixels.as_deref()?, frame)
            } else {
                None
            }
        });
        self.video_pixels = compare_video.then(|| Arc::clone(&frame.data));
        let baseline = std::mem::replace(&mut self.baseline, stamp);

        if let Some(texture) = &mut self.handle {
            if let Some(damage) = video_damage {
                for region in &damage.regions[..damage.count] {
                    let size = [
                        region.end[0] - region.start[0],
                        region.end[1] - region.start[1],
                    ];
                    texture.set_partial(
                        region.start,
                        color_image(frame, region.start, size),
                        OPTIONS,
                    );
                }
                return damage.area * 4;
            }
            if let Some(damage) = baseline
                .filter(|_| !frame.hardware_video)
                .and_then(|base| frame.damage.since(base))
            {
                let regions = damage.upload_regions(full);
                if !regions.is_empty() {
                    self.full_image = None;
                    // Every region comes from the newest complete canvas.
                    return regions
                        .iter()
                        .map(|region| {
                            let [width, height] = region.size();
                            texture.set_partial(
                                region.origin(),
                                color_image(frame, region.origin(), region.size()),
                                OPTIONS,
                            );
                            width * height * 4
                        })
                        .sum();
                }
            }
            texture.set(full_image(&mut self.full_image, frame, full), OPTIONS);
        } else {
            let image = full_image(&mut self.full_image, frame, full);
            self.handle = Some(ctx.load_texture("remote-screen", image, OPTIONS));
        }
        width * height * 4
    }
}

#[derive(Clone, Copy, Default)]
struct VideoRegion {
    start: [usize; 2],
    end: [usize; 2],
}

#[derive(Default)]
struct VideoDamage {
    regions: [VideoRegion; MAX_VIDEO_UPLOADS],
    count: usize,
    area: usize,
}

impl VideoDamage {
    fn add_run(&mut self, start: [usize; 2], end: [usize; 2]) -> Option<()> {
        self.area += (end[0] - start[0]) * (end[1] - start[1]);
        let above = self.regions[..self.count].iter_mut().find(|region| {
            region.start[0] == start[0] && region.end[0] == end[0] && region.end[1] == start[1]
        });
        if let Some(above) = above {
            above.end[1] = end[1];
        } else {
            *self.regions.get_mut(self.count)? = VideoRegion { start, end };
            self.count += 1;
        }
        Some(())
    }
}

fn video_damage(previous: &[u8], frame: &FrameInfo) -> Option<VideoDamage> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let max_area = width * height / 4;
    let mut damage = VideoDamage::default();
    let current = frame.data.as_slice();
    for y in (0..height).step_by(BLOCK) {
        let bottom = (y + BLOCK).min(height);
        let band = y * frame.stride..bottom * frame.stride;
        if current[band.clone()] == previous[band] {
            continue;
        }
        let mut run = None;
        for x in (0..width).step_by(BLOCK) {
            let right = (x + BLOCK).min(width);
            let changed = (y..bottom).any(|row| {
                let offset = row * frame.stride;
                let range = offset + x * 4..offset + right * 4;
                let (now, before) = (&current[range.clone()], &previous[range]);
                now != before
                    && now
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(before.as_chunks::<4>().0)
                        .any(|(now, before)| now[..3] != before[..3])
            });
            if changed {
                let start = *run.get_or_insert(x);
                // Stop early even if an entire band forms a single changed run.
                if damage.area + (right - start) * (bottom - y) > max_area {
                    return None;
                }
            } else if let Some(start) = run.take() {
                damage.add_run([start, y], [x, bottom])?;
            }
        }
        if let Some(start) = run {
            damage.add_run([start, y], [width, bottom])?;
        }
    }
    Some(damage)
}

fn full_image(cache: &mut Option<Arc<ColorImage>>, frame: &FrameInfo, full: Region) -> ImageData {
    let [width, height] = full.size();
    // An outstanding texture delta owns its pixels until the renderer finishes with it.
    if let Some(image) = cache
        .as_mut()
        .and_then(Arc::get_mut)
        .filter(|image| image.size == [width, height])
    {
        let source = &frame.data[..height * frame.stride];
        if width * 4 == frame.stride {
            for (&bgra, pixel) in source.as_chunks::<4>().0.iter().zip(&mut image.pixels) {
                *pixel = opaque_bgra(bgra);
            }
        } else if width != 0 {
            for (row, pixels) in source
                .chunks_exact(frame.stride)
                .zip(image.pixels.chunks_exact_mut(width))
            {
                for (&bgra, pixel) in row[..width * 4].as_chunks::<4>().0.iter().zip(pixels) {
                    *pixel = opaque_bgra(bgra);
                }
            }
        }
    } else {
        *cache = Some(Arc::new(color_image(frame, full.origin(), full.size())));
    }
    ImageData::Color(Arc::clone(cache.as_ref().unwrap()))
}

fn opaque_bgra(bgra: [u8; 4]) -> Color32 {
    let bgra = u32::from_le_bytes(bgra);
    // Swap the red and blue bytes, preserve green, and force opaque alpha.
    let rgba = ((bgra & 0xff) << 16) | (bgra & 0xff00) | ((bgra >> 16) & 0xff) | 0xff00_0000;
    let [r, g, b, a] = rgba.to_le_bytes();
    Color32::from_rgba_premultiplied(r, g, b, a)
}

fn color_image(frame: &FrameInfo, [x, y]: [usize; 2], [width, height]: [usize; 2]) -> ColorImage {
    let rows = &frame.data[y * frame.stride..(y + height) * frame.stride];
    let line = width * 4;
    let opaque_rgb = |p: &[u8]| Color32::from_rgb(p[2], p[1], p[0]);
    let pixels = if line == frame.stride {
        let (pixels, _) = rows.as_chunks::<4>();
        pixels.iter().copied().map(opaque_bgra).collect()
    } else {
        let mut pixels = Vec::with_capacity(width * height);
        for row in rows.chunks_exact(frame.stride) {
            pixels.extend(row[x * 4..][..line].chunks_exact(4).map(opaque_rgb));
        }
        pixels
    };
    ColorImage {
        size: [width, height],
        pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::codec::TileDesc;
    use std::time::Instant;

    fn frame(width: u32, height: u32) -> FrameInfo {
        FrameInfo {
            #[cfg(windows)]
            gpu_texture: None,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            gpu_surface: None,
            width,
            height,
            stride: width as usize * 4,
            data: Arc::new([1, 2, 3, 4].repeat((width * height) as usize)),
            monitor: 0,
            true_color: true,
            hardware_video: false,
            codec_label: "desktop",
            session: 1,
            epoch: 1,
            frame_id: 1,
            tiles: Vec::new(),
            damage: Default::default(),
            ready_at: Instant::now(),
        }
    }

    fn decoded(frame: &mut FrameInfo) {
        let serial = frame.damage.stamp().map_or(1, |stamp| stamp.serial + 1);
        frame.record_damage(serial);
    }

    fn tile(frame: &mut FrameInfo, [x, y, w, h]: [u16; 4], bgra: [u8; 4]) {
        let canvas = Arc::make_mut(&mut frame.data);
        for row in y..y + h {
            let start = row as usize * frame.stride + x as usize * 4;
            for pixel in canvas[start..start + w as usize * 4].chunks_exact_mut(4) {
                pixel.copy_from_slice(&bgra);
            }
        }
        frame.tiles.push(TileDesc {
            x,
            y,
            w,
            h,
            off: 0,
            len: 0,
        });
    }

    fn check_upload(
        video: &mut VideoTexture,
        ctx: &Context,
        frame: &FrameInfo,
        canvas: &mut Vec<Color32>,
        expected: &[(Option<[usize; 2]>, [usize; 2])],
    ) {
        video.submit(ctx, frame);
        let id = video.handle.as_ref().unwrap().id();
        let deltas: Vec<_> = ctx
            .tex_manager()
            .write()
            .take_delta()
            .set
            .into_iter()
            .filter_map(|(texture, delta)| (texture == id).then_some(delta))
            .collect();
        assert_eq!(deltas.len(), expected.len());
        for (delta, &(pos, size)) in deltas.into_iter().zip(expected) {
            assert_eq!(delta.pos, pos);
            assert_eq!(delta.options, OPTIONS);
            let egui::ImageData::Color(image) = delta.image else {
                panic!("expected color pixels")
            };
            assert_eq!(image.size, size);
            if let Some([x, y]) = pos {
                let [w, h] = size;
                assert_eq!(image.pixels.len(), w * h);
                for (dy, row) in image.pixels.chunks_exact(w).enumerate() {
                    let at = (y + dy) * frame.width as usize + x;
                    canvas[at..at + w].copy_from_slice(row);
                }
            } else {
                canvas.clone_from(&image.pixels);
            }
        }
        let rgba: Vec<_> = frame
            .data
            .chunks_exact(frame.stride)
            .flat_map(|row| row[..frame.width as usize * 4].chunks_exact(4))
            .map(|pixel| Color32::from_rgb(pixel[2], pixel[1], pixel[0]))
            .collect();
        assert_eq!(*canvas, rgba);
    }

    #[test]
    #[cfg(windows)]
    fn static_recovery_requires_input_cancels_on_change_and_has_a_cooldown() {
        use std::time::{Instant, Duration};
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let mut video = VideoTexture::default();
        assert!(!video.refresh_due(t, true));
        video.note_interaction(t);
        assert!(!video.refresh_due(at(500), false));
        assert!(!video.refresh_due(at(1600), true));
        video.note_interaction(at(1700));
        video.note_interaction(at(2100));
        assert!(!video.refresh_due(at(3199), true));
        assert!(video.refresh_due(at(3200), true));
        video.note_interaction(at(3500));
        assert!(!video.refresh_due(at(6000), true));
        video.note_interaction(at(22000));
        assert!(!video.refresh_due(at(29000), true));
    }

    #[test]
    fn full_upload_reuses_pixels_after_the_previous_delta_is_released() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(8, 6);
        let upload = |video: &mut VideoTexture, frame: &FrameInfo| {
            video.submit(&ctx, frame);
            let id = video.handle.as_ref().unwrap().id();
            let (_, delta) = ctx
                .tex_manager()
                .write()
                .take_delta()
                .set
                .into_iter()
                .find(|(texture, _)| *texture == id)
                .unwrap();
            assert_eq!(delta.pos, None);
            let ImageData::Color(image) = delta.image else {
                panic!("expected color pixels");
            };
            image
        };

        let first = upload(&mut video, &frame);
        Arc::make_mut(&mut frame.data).fill(17);
        let second = upload(&mut video, &frame);
        assert_eq!(first.pixels, [Color32::from_rgb(3, 2, 1); 48]);
        assert_eq!(second.pixels, [Color32::from_rgb(17, 17, 17); 48]);
        let buffer = second.pixels.as_ptr();
        drop(second);

        Arc::make_mut(&mut frame.data).fill(42);
        let third = upload(&mut video, &frame);
        assert_eq!(third.pixels.as_ptr(), buffer);
        assert_eq!(third.pixels, [Color32::from_rgb(42, 42, 42); 48]);
        assert_eq!(first.pixels, [Color32::from_rgb(3, 2, 1); 48]);
    }

    #[test]
    fn full_upload_reuses_padded_pixels_without_copying_row_padding() {
        let mut frame = frame(2, 2);
        let full = Region::full([frame.width, frame.height]);
        let mut cache = None;
        drop(full_image(&mut cache, &frame, full));
        let pixels = cache.as_ref().unwrap().pixels.as_ptr();

        frame.stride = 12;
        frame.data = Arc::new(vec![
            1, 2, 3, 0, 4, 5, 6, 0, 99, 99, 99, 99, 7, 8, 9, 0, 10, 11, 12, 0, 99, 99, 99, 99,
        ]);
        let ImageData::Color(image) = full_image(&mut cache, &frame, full) else {
            panic!("expected color pixels");
        };
        assert_eq!(image.pixels.as_ptr(), pixels);
        assert_eq!(
            image.pixels,
            [
                Color32::from_rgb(3, 2, 1),
                Color32::from_rgb(6, 5, 4),
                Color32::from_rgb(9, 8, 7),
                Color32::from_rgb(12, 11, 10),
            ]
        );
    }

    #[test]
    fn sparse_texture_updates_match_full_canvas_after_skipped_decodes() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(8, 6);
        let mut canvas = Vec::new();
        frame.frame_id = u32::MAX - 1;
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [8, 6])]);

        frame.frame_id = u32::MAX;
        tile(&mut frame, [1, 2, 2, 2], [5, 6, 7, 8]);
        tile(&mut frame, [3, 2, 2, 2], [9, 10, 11, 12]);
        decoded(&mut frame);
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[(Some([1, 2]), [4, 2])],
        );

        frame.frame_id = 0;
        frame.tiles.clear();
        tile(&mut frame, [0, 0, 1, 2], [13, 14, 15, 16]);
        tile(&mut frame, [7, 5, 1, 1], [17, 18, 19, 20]);
        decoded(&mut frame);
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[(Some([0, 0]), [1, 2]), (Some([7, 5]), [1, 1])],
        );

        // The first changed tile was decoded but its frame was never presented.
        frame.frame_id = 1;
        frame.tiles.clear();
        tile(&mut frame, [0, 5, 1, 1], [21, 22, 23, 24]);
        decoded(&mut frame);
        frame.frame_id = 2;
        frame.tiles.clear();
        tile(&mut frame, [7, 0, 1, 1], [25, 26, 27, 28]);
        decoded(&mut frame);
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[(Some([0, 5]), [1, 1]), (Some([7, 0]), [1, 1])],
        );

        frame.frame_id += 1;
        frame.tiles.clear();
        tile(&mut frame, [0, 0, 7, 4], [29, 30, 31, 32]);
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [8, 6])]);
    }

    #[test]
    fn repeated_sparse_tiles_stay_partial_even_when_history_exceeds_the_upload_limit() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(1920, 1080);
        let mut canvas = Vec::new();
        decoded(&mut frame);
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[(None, [1920, 1080])],
        );

        for index in 0..4 {
            frame.frame_id += 1;
            frame.tiles.clear();
            let shade = frame.frame_id as u8;
            tile(&mut frame, [64, 64, 64, 64], [shade, 20, 30, 0]);
            if index < 3 {
                // This tile must still be updated even though the latest frame omits it.
                tile(&mut frame, [1792, 960, 64, 64], [40, shade, 60, 0]);
            }
            tile(&mut frame, [1792, 64, 64, 64], [70, 80, shade, 0]);
            decoded(&mut frame);
        }

        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[
                (Some([64, 64]), [64, 64]),
                (Some([1792, 960]), [64, 64]),
                (Some([1792, 64]), [64, 64]),
            ],
        );
    }

    #[test]
    fn texture_catch_up_requires_complete_recent_history() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(8, 6);
        let mut canvas = Vec::new();
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [8, 6])]);

        for (y, count) in [(1, 4), (2, 5)] {
            for x in 0..count {
                frame.frame_id += 1;
                frame.tiles.clear();
                tile(&mut frame, [x, y, 1, 1], [x as u8, y as u8, 30, 0]);
                decoded(&mut frame);
            }
            let expected = if count == 4 {
                (Some([0, 1]), [4, 1])
            } else {
                (None, [8, 6])
            };
            check_upload(&mut video, &ctx, &frame, &mut canvas, &[expected]);
        }

        // A complete frame or a discontinuity can change pixels outside every tile.
        for barrier in ["full frame", "wire gap", "decoder reset"] {
            let serial = frame.damage.stamp().unwrap().serial + 1;
            frame.frame_id += if barrier == "wire gap" { 2 } else { 1 };
            frame.tiles.clear();
            Arc::make_mut(&mut frame.data).fill(serial as u8);
            if barrier == "decoder reset" {
                frame.damage.clear();
            }
            if barrier != "full frame" {
                tile(&mut frame, [2, 4, 1, 1], [4, 5, 6, 0]);
            }
            frame.record_damage(serial);
            frame.frame_id += 1;
            frame.tiles.clear();
            tile(&mut frame, [5, 3, 1, 1], [7, 8, 9, 0]);
            decoded(&mut frame);
            check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [8, 6])]);
        }
    }

    #[test]
    fn texture_requires_full_canvas_after_stream_or_size_changes() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(8, 6);
        let mut canvas = Vec::new();
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [8, 6])]);
        let id = video.handle.as_ref().unwrap().id();
        for change in [
            "epoch",
            "session",
            "size",
            "monitor",
            "color",
            "codec",
            "invalidate",
        ] {
            frame.frame_id += 1;
            match change {
                "epoch" => frame.epoch += 1,
                "session" => frame.session += 1,
                "size" => {
                    frame.width = 4;
                    frame.height = 12;
                    frame.stride = 16;
                }
                "monitor" => frame.monitor += 1,
                "color" => frame.true_color = false,
                "codec" => frame.hardware_video = true,
                "invalidate" => {
                    frame.hardware_video = false;
                    video.invalidate();
                }
                _ => unreachable!(),
            }
            frame.tiles.clear();
            tile(&mut frame, [1, 1, 1, 1], [1, 1, 1, 1]);
            decoded(&mut frame);
            let size = [frame.width as usize, frame.height as usize];
            check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, size)]);
            assert_eq!(video.handle.as_ref().unwrap().id(), id);
        }

        frame.frame_id += 1;
        frame.tiles.clear();
        tile(&mut frame, [3, 11, 1, 1], [2, 3, 4, 5]);
        decoded(&mut frame);
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[(Some([3, 11]), [1, 1])],
        );
    }

    #[test]
    fn queued_texture_deltas_keep_order_across_full_uploads() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(8, 6);
        let mut canvas = Vec::new();
        decoded(&mut frame);
        video.submit(&ctx, &frame);

        frame.frame_id += 1;
        tile(&mut frame, [1, 1, 2, 1], [5, 6, 7, 8]);
        decoded(&mut frame);
        video.submit(&ctx, &frame);
        frame.frame_id += 1;
        frame.tiles.clear();
        tile(&mut frame, [2, 1, 1, 1], [9, 10, 11, 12]);
        decoded(&mut frame);
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[
                (None, [8, 6]),
                (Some([1, 1]), [2, 1]),
                (Some([2, 1]), [1, 1]),
            ],
        );

        frame.frame_id += 1;
        frame.tiles.clear();
        tile(&mut frame, [7, 5, 1, 1], [13, 14, 15, 16]);
        decoded(&mut frame);
        video.submit(&ctx, &frame);

        frame.frame_id += 1;
        frame.tiles.clear();
        Arc::make_mut(&mut frame.data).fill(17);
        decoded(&mut frame);
        video.submit(&ctx, &frame);
        frame.frame_id += 1;
        tile(&mut frame, [1, 1, 1, 1], [18, 19, 20, 21]);
        decoded(&mut frame);
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[(None, [8, 6]), (Some([1, 1]), [1, 1])],
        );
    }

    #[test]
    fn h264_uses_the_last_presented_canvas_across_skips_and_joins_adjacent_blocks() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(321, 257);
        frame.hardware_video = true;
        let mut canvas = Vec::new();
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [321, 257])]);

        // The change in the skipped decode still needs to reach the texture.
        frame.frame_id += 1;
        tile(&mut frame, [70, 70, 1, 1], [5, 6, 7, 0]);
        frame.tiles.clear();
        decoded(&mut frame);
        frame.frame_id += 1;
        tile(&mut frame, [70, 135, 1, 1], [8, 9, 10, 0]);
        tile(&mut frame, [320, 256, 1, 1], [11, 12, 13, 0]);
        frame.tiles.clear();
        decoded(&mut frame);
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[(Some([64, 64]), [64, 128]), (Some([320, 256]), [1, 1])],
        );

        frame.frame_id += 1;
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[]);

        frame.frame_id += 1;
        frame.epoch += 1;
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [321, 257])]);
    }

    #[test]
    fn h264_ignores_alpha_and_padding_and_falls_back_for_dense_or_fragmented_frames() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(640, 383);
        frame.hardware_video = true;
        frame.stride += 16;
        frame.data = Arc::new(vec![0; frame.stride * frame.height as usize]);
        let mut canvas = Vec::new();
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [640, 383])]);

        for row in Arc::make_mut(&mut frame.data).chunks_exact_mut(frame.stride) {
            let (pixels, padding) = row.split_at_mut(640 * 4);
            padding.fill(128);
            for pixel in pixels.chunks_exact_mut(4) {
                pixel[3] = 128;
            }
        }
        frame.frame_id += 1;
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[]);

        // Nine isolated blocks exceed the upload count while staying under the area cap.
        for y in [0, 128] {
            for x in [0, 128, 256, 384, 512] {
                if x != 512 || y != 128 {
                    tile(&mut frame, [x, y, 1, 1], [1, 0, 0, 0]);
                }
            }
        }
        frame.tiles.clear();
        frame.frame_id += 1;
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [640, 383])]);

        Arc::make_mut(&mut frame.data).fill(42);
        frame.frame_id += 1;
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [640, 383])]);

        frame.frame_id += 1;
        decoded(&mut frame);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[]);
    }
}
