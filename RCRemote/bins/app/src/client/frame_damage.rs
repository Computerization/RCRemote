//! Damage from successfully decoded frames, including frames skipped by the UI.

use rcremote::codec::TileDesc;

const HISTORY: usize = 4;
const MAX_TILE_UPLOADS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameStamp {
    pub serial: u64,
    pub session: u64,
    pub epoch: u32,
    pub id: u32,
    pub size: [u32; 2],
    pub stride: usize,
    pub monitor: u8,
    pub true_color: bool,
    pub hardware_video: bool,
}

impl FrameStamp {
    fn follows(self, base: Self, count: usize) -> bool {
        self.serial.checked_sub(count as u64) == Some(base.serial)
            && base
                == Self {
                    serial: base.serial,
                    id: self.id.wrapping_sub(count as u32),
                    ..self
                }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct DamageHistory {
    stamp: Option<FrameStamp>,
    // One summary per contiguous tile frame, oldest first. No pixel buffers.
    recent: [DamageRegions; HISTORY],
    len: usize,
}

impl DamageHistory {
    pub(super) fn record(&mut self, stamp: FrameStamp, tiles: &[TileDesc]) {
        let previous = self.stamp.replace(stamp);
        if tiles.is_empty() || !previous.is_some_and(|base| stamp.follows(base, 1)) {
            self.len = 0;
            return;
        }
        if self.len == HISTORY {
            self.recent.copy_within(1.., 0);
            self.len -= 1;
        }
        self.recent[self.len] = DamageRegions::from_tiles(tiles);
        self.len += 1;
    }

    pub(crate) fn clear(&mut self) {
        self.stamp = None;
        self.len = 0;
    }

    pub(crate) fn stamp(&self) -> Option<FrameStamp> {
        self.stamp
    }

    pub(crate) fn since(&self, base: FrameStamp) -> Option<DamageRegions> {
        let now = self.stamp?;
        let count = usize::try_from(now.serial.checked_sub(base.serial)?).ok()?;
        if count == 0 || count > self.len || !now.follows(base, count) {
            return None;
        }
        let (first, rest) = self.recent[self.len - count..self.len].split_first()?;
        let mut damage = *first;
        for update in rest {
            damage.merge(update);
        }
        Some(damage)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Region {
    min: [u32; 2],
    max: [u32; 2],
}

impl Region {
    pub(crate) fn full(size: [u32; 2]) -> Self {
        Self {
            min: [0, 0],
            max: size,
        }
    }

    fn tile(tile: &TileDesc) -> Self {
        let (x, y) = (u32::from(tile.x), u32::from(tile.y));
        Self {
            min: [x, y],
            max: [x + u32::from(tile.w), y + u32::from(tile.h)],
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            min: [self.min[0].min(other.min[0]), self.min[1].min(other.min[1])],
            max: [self.max[0].max(other.max[0]), self.max[1].max(other.max[1])],
        }
    }

    pub(crate) fn origin(self) -> [usize; 2] {
        self.min.map(|coordinate| coordinate as usize)
    }

    pub(crate) fn size(self) -> [usize; 2] {
        [
            (self.max[0] - self.min[0]) as usize,
            (self.max[1] - self.min[1]) as usize,
        ]
    }

    fn area(self) -> usize {
        let [w, h] = self.size();
        w * h
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct DamageRegions {
    bounds: Region,
    sparse_area: usize,
    // One above the limit means only the enclosing rectangle is tracked.
    sparse_count: usize,
    sparse: [Region; MAX_TILE_UPLOADS],
}

impl DamageRegions {
    fn from_tiles(tiles: &[TileDesc]) -> Self {
        let first = Region::tile(&tiles[0]);
        let mut damage = Self {
            bounds: first,
            sparse_area: first.area(),
            sparse_count: 1,
            ..Self::default()
        };
        damage.sparse[0] = first;
        for tile in &tiles[1..] {
            let region = Region::tile(tile);
            damage.bounds = damage.bounds.union(region);
            damage.add_sparse(region);
        }
        damage
    }

    fn add_sparse(&mut self, region: Region) {
        let Some(known) = self.sparse.get(..self.sparse_count) else {
            return;
        };
        if known.contains(&region) {
            return;
        }
        if let Some(slot) = self.sparse.get_mut(self.sparse_count) {
            *slot = region;
            self.sparse_area += region.area();
        }
        self.sparse_count += 1;
    }

    fn merge(&mut self, next: &Self) {
        self.bounds = self.bounds.union(next.bounds);
        let Some(regions) = next.sparse.get(..next.sparse_count) else {
            self.sparse_count = MAX_TILE_UPLOADS + 1;
            return;
        };
        for &region in regions {
            self.add_sparse(region);
        }
    }

    pub(crate) fn upload_regions(&self, full: Region) -> &[Region] {
        // Nearby tiles use one upload. Keep a few distant tiles separate.
        let max_area = full.area() / 2;
        let bounds_area = self.bounds.area();
        if self.sparse_count <= MAX_TILE_UPLOADS
            && self.sparse_area <= max_area
            && bounds_area > 2 * self.sparse_area
        {
            &self.sparse[..self.sparse_count]
        } else if bounds_area <= max_area {
            std::slice::from_ref(&self.bounds)
        } else {
            &[]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_tile_is_counted_once_and_kept_in_upload_order() {
        let first = TileDesc {
            x: 16,
            y: 8,
            w: 16,
            h: 16,
            off: 0,
            len: 0,
        };
        let distant = TileDesc { x: 240, ..first };
        let full = Region::full([320, 200]);

        let single = DamageRegions::from_tiles(std::slice::from_ref(&first));
        let uploads = single.upload_regions(full);
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].origin(), [16, 8]);
        assert_eq!(uploads[0].size(), [16, 16]);

        let damage = DamageRegions::from_tiles(&[first.clone(), first, distant]);
        let uploads = damage.upload_regions(full);
        assert_eq!(damage.sparse_area, 2 * 16 * 16);
        assert_eq!(uploads.len(), 2);
        assert_eq!(uploads[0].origin(), [16, 8]);
        assert_eq!(uploads[1].origin(), [240, 8]);
    }
}
