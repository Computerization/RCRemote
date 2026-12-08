use crate::client::FrameInfo;
use eframe::egui::{self, Color32, ColorImage, Context, TextureHandle};
use rcremote::codec::TileDesc;

const OPTIONS: egui::TextureOptions = egui::TextureOptions::LINEAR;
const MAX_TILE_UPLOADS: usize = 8;

#[derive(Default)]
pub(super) struct VideoTexture {
    pub(super) handle: Option<TextureHandle>,
    baseline: Option<PresentedFrame>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PresentedFrame {
    session: u64,
    epoch: u32,
    id: u32,
    size: [u32; 2],
    monitor: u8,
    true_color: bool,
}

impl VideoTexture {
    pub(super) fn invalidate(&mut self) {
        self.baseline = None;
    }

    pub(super) fn submit(&mut self, ctx: &Context, frame: &FrameInfo) {
        let next = PresentedFrame {
            session: frame.session,
            epoch: frame.epoch,
            id: frame.frame_id,
            size: [frame.width, frame.height],
            monitor: frame.monitor,
            true_color: frame.true_color,
        };
        let previous = PresentedFrame {
            id: next.id.wrapping_sub(1),
            ..next
        };
        let full = Region {
            min: [0, 0],
            max: [frame.width as usize, frame.height as usize],
        };
        if let Some(texture) = &mut self.handle {
            // The mailbox and UI poll can both skip frames. Damage is relative
            // to the preceding decoded canvas, which may never have been shown.
            if self.baseline != Some(previous) || !upload_damage(texture, frame, full) {
                texture.set(color_image(frame, full), OPTIONS);
            }
        } else {
            self.handle =
                Some(ctx.load_texture("remote-screen", color_image(frame, full), OPTIONS));
        }
        self.baseline = Some(next);
    }
}

#[derive(Clone, Copy)]
struct Region {
    min: [usize; 2],
    max: [usize; 2],
}

impl Region {
    fn tile(tile: &TileDesc) -> Self {
        let (x, y) = (tile.x as usize, tile.y as usize);
        Self {
            min: [x, y],
            max: [x + tile.w as usize, y + tile.h as usize],
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            min: [self.min[0].min(other.min[0]), self.min[1].min(other.min[1])],
            max: [self.max[0].max(other.max[0]), self.max[1].max(other.max[1])],
        }
    }

    fn size(self) -> [usize; 2] {
        [self.max[0] - self.min[0], self.max[1] - self.min[1]]
    }

    fn area(self) -> usize {
        let [w, h] = self.size();
        w * h
    }
}

fn upload_damage(texture: &mut TextureHandle, frame: &FrameInfo, full: Region) -> bool {
    let Some(first) = frame.tiles.first() else {
        return false;
    };
    let mut bounds = Region::tile(first);
    let mut tile_area = bounds.area();
    for tile in &frame.tiles[1..] {
        let region = Region::tile(tile);
        bounds = bounds.union(region);
        tile_area += region.area();
    }

    // Nearby tiles use one upload. For a few distant tiles, avoid copying
    // the large unchanged area between them while capping the upload count.
    let max_area = full.area() / 2;
    if frame.tiles.len() <= MAX_TILE_UPLOADS
        && tile_area <= max_area
        && bounds.area() > 2 * tile_area
    {
        for tile in &frame.tiles {
            let region = Region::tile(tile);
            texture.set_partial(region.min, color_image(frame, region), OPTIONS);
        }
    } else if bounds.area() <= max_area {
        texture.set_partial(bounds.min, color_image(frame, bounds), OPTIONS);
    } else {
        return false;
    }
    true
}

fn color_image(frame: &FrameInfo, region: Region) -> ColorImage {
    let [x, y] = region.min;
    let [width, height] = region.size();
    let rows = &frame.data[y * frame.stride..(y + height) * frame.stride];
    let line = width * 4;
    let opaque_rgb = |p: &[u8]| Color32::from_rgb(p[2], p[1], p[0]);
    let pixels = if line == frame.stride {
        let (pixels, _) = rows.as_chunks::<4>();
        pixels
            .iter()
            .map(|&bgra| {
                let bgra = u32::from_le_bytes(bgra);
                // Swap the red and blue bytes, preserve green, and force opaque alpha.
                let rgba =
                    ((bgra & 0xff) << 16) | (bgra & 0xff00) | ((bgra >> 16) & 0xff) | 0xff00_0000;
                let [r, g, b, a] = rgba.to_le_bytes();
                Color32::from_rgba_premultiplied(r, g, b, a)
            })
            .collect()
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
    use std::{sync::Arc, time::Instant};

    fn frame(width: u32, height: u32) -> FrameInfo {
        FrameInfo {
            width,
            height,
            stride: width as usize * 4,
            data: Arc::new([1, 2, 3, 4].repeat((width * height) as usize)),
            monitor: 0,
            true_color: true,
            hardware_video: false,
            session: 1,
            epoch: 1,
            frame_id: 1,
            tiles: Vec::new(),
            ready_at: Instant::now(),
        }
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
            .chunks_exact(4)
            .map(|p| Color32::from_rgb(p[2], p[1], p[0]))
            .collect();
        assert_eq!(*canvas, rgba);
    }

    #[test]
    fn sparse_texture_updates_match_full_canvas_and_skips_refresh_it() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(8, 6);
        let mut canvas = Vec::new();
        frame.frame_id = u32::MAX - 1;
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [8, 6])]);

        frame.frame_id = u32::MAX;
        tile(&mut frame, [1, 2, 2, 2], [5, 6, 7, 8]);
        tile(&mut frame, [3, 2, 2, 2], [9, 10, 11, 12]);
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
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[(Some([0, 0]), [1, 2]), (Some([7, 5]), [1, 1])],
        );

        // The first changed tile was decoded but its frame was never presented.
        frame.tiles.clear();
        tile(&mut frame, [0, 5, 1, 1], [21, 22, 23, 24]);
        frame.frame_id = 2;
        frame.tiles.clear();
        tile(&mut frame, [7, 0, 1, 1], [25, 26, 27, 28]);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [8, 6])]);

        frame.frame_id += 1;
        frame.tiles.clear();
        tile(&mut frame, [0, 0, 7, 4], [29, 30, 31, 32]);
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [8, 6])]);
    }

    #[test]
    fn texture_requires_full_canvas_after_stream_or_size_changes() {
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut frame = frame(8, 6);
        let mut canvas = Vec::new();
        check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, [8, 6])]);
        let id = video.handle.as_ref().unwrap().id();
        for change in ["epoch", "session", "size", "monitor", "color", "invalidate"] {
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
                "invalidate" => video.invalidate(),
                _ => unreachable!(),
            }
            frame.tiles.clear();
            tile(&mut frame, [1, 1, 1, 1], [1, 1, 1, 1]);
            let size = [frame.width as usize, frame.height as usize];
            check_upload(&mut video, &ctx, &frame, &mut canvas, &[(None, size)]);
            assert_eq!(video.handle.as_ref().unwrap().id(), id);
        }

        frame.frame_id += 1;
        frame.tiles.clear();
        tile(&mut frame, [3, 11, 1, 1], [2, 3, 4, 5]);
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
        video.submit(&ctx, &frame);

        frame.frame_id += 1;
        tile(&mut frame, [1, 1, 2, 1], [5, 6, 7, 8]);
        video.submit(&ctx, &frame);
        frame.frame_id += 1;
        frame.tiles.clear();
        tile(&mut frame, [2, 1, 1, 1], [9, 10, 11, 12]);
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
        video.submit(&ctx, &frame);

        frame.frame_id += 1;
        frame.tiles.clear();
        Arc::make_mut(&mut frame.data).fill(17);
        video.submit(&ctx, &frame);
        frame.frame_id += 1;
        tile(&mut frame, [1, 1, 1, 1], [18, 19, 20, 21]);
        check_upload(
            &mut video,
            &ctx,
            &frame,
            &mut canvas,
            &[(None, [8, 6]), (Some([1, 1]), [1, 1])],
        );
    }
}
