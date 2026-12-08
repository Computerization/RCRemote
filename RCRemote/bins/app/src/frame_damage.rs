//! A decoded frame always includes the entire canvas. Only patch a texture if
//! we can account for every decoded frame since it was last displayed.
use eframe::egui::{Color32, ColorImage};
use rcremote::codec::{FrameMode, TileDesc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Region {
    pub origin: [usize; 2],
    end: [usize; 2], // exclusive
}

impl Region {
    pub fn full(size: [usize; 2]) -> Self {
        Self { origin: [0, 0], end: size }
    }

    /// One bounding rectangle, one upload. Distant changes may cover most of
    /// the screen, but never enqueue dozens of tiny GPU updates.
    pub fn from_tiles(mode: u8, tiles: &[TileDesc]) -> Option<Self> {
        if mode != FrameMode::Tiles as u8 || tiles.is_empty() {
            return None;
        }
        let mut region = Self { origin: [usize::MAX; 2], end: [0; 2] };
        for tile in tiles {
            let (x, y) = (usize::from(tile.x), usize::from(tile.y));
            region.origin[0] = region.origin[0].min(x);
            region.origin[1] = region.origin[1].min(y);
            region.end[0] = region.end[0].max(x + usize::from(tile.w));
            region.end[1] = region.end[1].max(y + usize::from(tile.h));
        }
        Some(region)
    }

    fn fits(self, size: [usize; 2]) -> bool {
        (0..2).all(|i| self.origin[i] < self.end[i] && self.end[i] <= size[i])
    }

    fn union(self, other: Self) -> Self {
        Self {
            origin: std::array::from_fn(|i| self.origin[i].min(other.origin[i])),
            end: std::array::from_fn(|i| self.end[i].max(other.end[i])),
        }
    }

    pub fn image(self, data: &[u8], stride: usize) -> ColorImage {
        // Coordinates and canvas length have already been validated by FrameAssembler.
        let [x, y] = self.origin;
        let size = [self.end[0] - x, self.end[1] - y];
        let rows = &data[y * stride..self.end[1] * stride];
        let pixels = if x == 0 && size[0] * 4 == stride {
            // No crop or padding: one contiguous conversion for the whole band.
            opaque_pixels(rows).collect()
        } else {
            let mut pixels = Vec::with_capacity(size[0] * size[1]);
            for row in rows.chunks_exact(stride) {
                pixels.extend(opaque_pixels(&row[x * 4..self.end[0] * 4]));
            }
            pixels
        };
        ColorImage { size, pixels }
    }
}

#[inline]
fn opaque_pixels(bytes: &[u8]) -> impl ExactSizeIterator<Item = Color32> + '_ {
    bytes.as_chunks::<4>().0.iter().map(|p| {
        // 0xBBGGRRAA -> 0xFFBBGGRR -> [R, G, B, 255], on either endianness.
        // Expressed as one word operation; no aligned loads or unsafe casts.
        let [r, g, b, a] = ((u32::from_be_bytes(*p) >> 8) | 0xff00_0000).to_le_bytes();
        Color32::from_rgba_premultiplied(r, g, b, a)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub session: u64,
    /// Local sequence of successfully decoded canvases. Unlike the wire ID it
    /// does not restart at a keyframe, a monitor change or a ScreenInfo event.
    pub serial: u64,
    pub id: u32,
    pub monitor: u8,
    pub size: [usize; 2],
    pub true_color: bool,
}

const HISTORY: usize = 4;

#[derive(Clone, Copy)]
pub(crate) struct Damage {
    pub stamp: Stamp,
    recent: [Region; HISTORY], // newest first; no previous pixel buffers retained
    len: usize,
}

impl Damage {
    pub fn next(last: Option<Self>, stamp: Stamp, hint: Option<Region>) -> Self {
        let mut d = Self { stamp, recent: [Region::full(stamp.size); HISTORY], len: 0 };
        if let (Some(last), Some(hint)) = (last, hint.filter(|r| r.fits(stamp.size))) {
            if d.matches_base(last.stamp, 1) {
                let n = last.len.min(HISTORY - 1);
                d.recent[0] = hint;
                d.recent[1..1 + n].copy_from_slice(&last.recent[..n]);
                d.len = 1 + n;
            }
        }
        d
    }

    fn matches_base(&self, base: Stamp, n: usize) -> bool {
        let now = self.stamp;
        now.serial.checked_sub(n as u64) == Some(base.serial)
            && base == Stamp { serial: base.serial, id: now.id.wrapping_sub(n as u32), ..now }
    }

    pub fn update(&self, displayed: Option<Stamp>) -> Region {
        if let Some(base) = displayed {
            if let Some(n) = self.stamp.serial.checked_sub(base.serial) {
                if n > 0 && n <= self.len as u64 && self.matches_base(base, n as usize) {
                    return self.recent[1..n as usize].iter().copied()
                        .fold(self.recent[0], Region::union);
                }
            }
        }
        Region::full(self.stamp.size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile(x: u16, y: u16, w: u16, h: u16) -> TileDesc {
        TileDesc { x, y, w, h, off: 0, len: 0 }
    }

    #[test]
    fn dirty_bounds_pack_bgra_subrows_without_padding_or_source_alpha() {
        let r = Region::from_tiles(1, &[tile(2, 0, 1, 1), tile(1, 1, 1, 1)]).unwrap();
        let bytes = (0..8).flat_map(|n| [n, n+10, n+20, 0]).collect::<Vec<_>>();
        let image = r.image(&bytes, 16);
        assert_eq!(r, Region { origin: [1,0], end: [3,2] });
        assert_eq!(image.size, [2,2]);
        assert_eq!(image.pixels, [1,2,5,6].map(|n| Color32::from_rgb(n+20,n+10,n)));
        assert!(Region::from_tiles(0, &[tile(0,0,1,1)]).is_none());
        assert!(Region::from_tiles(1, &[]).is_none());
    }

    #[test]
    fn conversion_matches_rgb_reference_for_unaligned_crops_and_odd_strides() {
        for w in [1usize, 3, 17, 63, 128] {
            for padding in [0, 1, 7] {
                let stride = w * 4 + padding;
                let mut seed = 0x5b1277acu32;
                let buf = (0..stride * 8 + 1).map(|_| {
                    seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; seed as u8
                }).collect::<Vec<_>>();
                let data = &buf[1..];
                for (x, end) in [(0, w), (w/2, w), (0, (w+1)/2)] {
                    let r = Region { origin: [x, 1], end: [end, 7] };
                    let image = r.image(data, stride);
                    let reference = (1..7).flat_map(|y| (x..end).map(move |px| {
                        let p = y*stride + px*4;
                        Color32::from_rgb(data[p+2], data[p+1], data[p])
                    })).collect::<Vec<_>>();
                    assert_eq!(image.size, [end - x, 6]);
                    assert_eq!(image.pixels, reference);
                }
            }
        }
    }

    #[test]
    fn only_patch_a_proven_displayed_base_including_id_wraparound() {
        let now = Stamp { session: 42, serial: 51, id: 0, monitor: 1, size: [3840,2160], true_color: true };
        let prev = Stamp { serial: 50, id: u32::MAX, ..now };
        let base = Damage::next(None, prev, None);
        let small = Region::from_tiles(1, &[tile(64,64,64,64)]).unwrap();
        let next = |hint| Damage::next(Some(base), now, hint);
        let d = next(Some(small));
        assert_eq!(d.update(Some(prev)), small);
        let full = Region::full(now.size);
        for bad in [None, Some(Stamp { id: 7, ..prev }), Some(Stamp { monitor: 0, ..prev }),
            Some(Stamp { session: 1, ..prev }), Some(Stamp { size: [640,480], ..prev }),
            Some(Stamp { true_color: false, ..prev }), Some(Stamp { serial: 48, ..prev })] {
            assert_eq!(d.update(bad), full);
        }
        assert_eq!(next(None).update(Some(prev)), full);
        assert_eq!(next(Region::from_tiles(1,&[tile(3840,0,1,1)])).update(Some(prev)), full);
    }

    #[test]
    fn catchup_only_unions_the_missing_changes_and_never_crosses_a_reset() {
        let stamp = |i: u32| Stamp { session: 2, serial: 100 + u64::from(i), id: i.wrapping_sub(2),
            monitor: 0, size: [60, 10], true_color: true };
        let full = Region::full(stamp(0).size);
        let mut d = Damage::next(None, stamp(0), None);
        for i in 1..=5 {
            let r = Region { origin: [3*i as usize,2], end: [3*i as usize+1,4] };
            d = Damage::next(Some(d), stamp(i), Some(r));
        }
        assert_eq!(d.update(Some(stamp(0))), full); // more than HISTORY changes
        for base in 1..5 {
            assert_eq!(d.update(Some(stamp(base))), Region { origin: [3*(base as usize+1),2], end: [16,4] });
        }
        let key = Damage::next(Some(d), stamp(6), None);
        let tile = Region { origin: [1,1], end: [2,2] };
        let after = Damage::next(Some(key), stamp(7), Some(tile));
        assert_eq!(after.update(Some(stamp(5))), full); // skipped a full frame
        assert_eq!(after.update(Some(stamp(6))), tile);
        let gap = Damage::next(Some(d), stamp(7), Some(tile));
        assert_eq!(gap.update(Some(stamp(6))), full); // not actually decoded
        let reset = Damage::next(None, stamp(6), Some(tile));
        assert_eq!(reset.update(Some(stamp(5))), full); // epoch reset, sequential IDs
    }

    /// Manual microbenchmark: run in an optimized build with --ignored --nocapture.
    /// Times only controller-side pixel preparation, not decode, GPU, network or FPS.
    #[test]
    #[ignore = "4K pixel-preparation microbenchmark"]
    fn compare_4k_full_and_one_dirty_tile() {
        use std::{hint::black_box, time::{Duration, Instant}};
        let size = [3840, 2160];
        let stride = size[0] * 4;
        let canvas: Vec<u8> = (0..stride * size[1]).map(|n| n as u8).collect();
        let full = Region::full(size);
        let small = Region::from_tiles(1, &[tile(64, 64, 64, 64)]).unwrap();
        let measure = |region: Region| {
            let mut samples = Vec::<Duration>::new();
            for _ in 0..2 {
                black_box(region.image(black_box(&canvas), stride));
            }
            for _ in 0..21 {
                let start = Instant::now();
                let image = black_box(region.image(black_box(&canvas), stride));
                samples.push(start.elapsed());
                drop(image);
            }
            samples.sort_unstable();
            samples[samples.len()/2].as_secs_f64() * 1000.0
        };
        println!("4K BGRA pixel preparation (median of 21): full={:.4} ms ({} bytes); one 64x64 tile={:.4} ms ({} bytes)",
            measure(full), stride * size[1], measure(small), 64*64*4);
    }
}
