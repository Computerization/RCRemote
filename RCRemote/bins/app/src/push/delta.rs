use super::{PendingFrame, PreparedFrame, TileDesc};
use rcremote::codec::{FrameBegin, FrameMode};
use rcremote::quic::video::wire_bytes;
use rcremote::util;

pub(super) struct DeltaSlice {
    pub(super) end: usize,
    pub(super) begin: FrameBegin,
    pub(super) tiles: Vec<TileDesc>,
    pub(super) payload: Vec<u8>,
}

impl PendingFrame {
    pub(super) fn take_delta_slice(&mut self, end: usize, frame_id: u32, chunk_size: usize) -> DeltaSlice {
        // StreamBusy saves the slice with the same frame ID and starting tile.
        // The rate budget can change the end on the next offer.
        self.retry_slice
            .take()
            .filter(|slice| slice.end == end)
            .unwrap_or_else(|| self.frame.delta_slice(end, frame_id, chunk_size))
    }
}

impl PreparedFrame {
    pub(super) fn slice_end(&self, burst_bytes: usize, allowance: usize) -> Option<usize> {
        let remaining = &self.tiles[self.next_tile..];
        let first = remaining.first()?;
        let budget = allowance.min(burst_bytes.max(wire_bytes(1, first.len as usize)));
        let first_offset = first.off as usize;
        let count = remaining
            .iter()
            .enumerate()
            .take_while(|&(index, tile)| {
                let bytes = tile.off as usize + tile.len as usize - first_offset;
                wire_bytes(index + 1, bytes) <= budget
            })
            .count();
        (count != 0).then_some(self.next_tile + count)
    }

    fn delta_slice(&self, end: usize, frame_id: u32, chunk_size: usize) -> DeltaSlice {
        debug_assert_eq!(self.begin.mode, FrameMode::Tiles as u8);
        let tiles = &self.tiles[self.next_tile..end];
        let offset = tiles[0].off;
        let last = &tiles[tiles.len() - 1];
        let payload = self.payload[offset as usize..(last.off + last.len) as usize].to_vec();
        let mut tiles = tiles.to_vec();
        for tile in &mut tiles {
            tile.off -= offset;
        }
        let begin = FrameBegin {
            frame_id,
            chunks: payload.len().div_ceil(chunk_size) as u16,
            crc: util::crc32(&payload),
            tile_count: tiles.len() as u16,
            ..self.begin.clone()
        };
        DeltaSlice { end, begin, tiles, payload }
    }

    pub(super) fn apply_delta_slice(&mut self, end: usize, baseline: &mut [u8]) {
        let stride = self.picture.stride();
        for tile in &self.tiles[self.next_tile..end] {
            let x = usize::from(tile.x) * 4;
            let width = usize::from(tile.w) * 4;
            let y = usize::from(tile.y);
            for row in y..y + usize::from(tile.h) {
                let start = row * stride + x;
                let range = start..start + width;
                baseline[range.clone()].copy_from_slice(&self.data[range]);
            }
        }
        self.next_tile = end;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{prepare_frame, Baseline, Picture, MAX_FRAME_BYTES};
    use super::*;
    use rcremote::assembler::FrameAssembler;
    use rcremote::codec;
    use rcremote::proto::VIDEO_CODEC_DESKTOP;
    use rcremote::rate::adaptive::{Policy, Stage};
    use std::sync::Arc;

    #[test]
    fn relay_delta_retries_busy_slices_and_reconstructs_the_complete_picture() {
        let stage = Stage::default();
        let picture = Picture::new(1024, 768, true, stage);
        let stride = picture.stride();
        let mut baseline = [0, 0, 0, 255].repeat(picture.width * picture.height);
        let original = Arc::new(baseline.clone());
        let mut source = baseline.clone();
        let mut noise = 149u32;
        for y in 0..4 * codec::TILE {
            for x in 0..6 * codec::TILE {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                let i = y * stride + x * 4;
                source[i..i + 3].copy_from_slice(&noise.to_be_bytes()[..3]);
            }
        }
        let source = Arc::new(source);
        let policy = Policy::default();
        let make_frame = |data, previous, id| {
            prepare_frame(picture, data, previous, stage, 80, &policy, 1, id, 0, 96 * 1024, MAX_FRAME_BYTES, VIDEO_CODEC_DESKTOP)
                .unwrap()
        };
        let initial = make_frame(original, None, 1);
        let update = make_frame(source.clone(), Some(Baseline {
            pixels: &baseline,
            damage: None,
            last_partial_tile: None,
        }), 2);
        let complete_bytes = wire_bytes(update.tiles.len(), update.payload.len());
        let limit_kbps = 10_000;
        let burst_bytes = limit_kbps * usize::from(policy.delta_burst_ms) / 8;
        let tick_bytes = (limit_kbps * 1000 / 8) / 60;
        assert_eq!(update.tiles.len(), 24);
        assert_eq!(update.slice_end(burst_bytes, 0), None);
        let first = update.slice_end(burst_bytes, tick_bytes).unwrap();
        assert_eq!(first, 1);
        let first_bytes = wire_bytes(first, update.tiles[first - 1].len as usize);
        let mut update = PendingFrame { frame: update, retry_slice: None, prepared_at: std::time::Instant::now() };
        // StreamBusy on the first tick, then the bucket refills before retrying.
        update.retry_slice = Some(update.take_delta_slice(first, 2, 96 * 1024));

        let mut receiver = FrameAssembler::new();
        receiver.assemble(&initial.begin, &initial.tiles, &initial.payload).unwrap().unwrap();
        let mut parts = 0;
        let mut peak = 0;
        let mut total = 0;
        while update.frame.next_tile < update.frame.tiles.len() {
            let start = update.frame.next_tile;
            let end = update.frame.slice_end(burst_bytes, burst_bytes).unwrap();
            if parts == 0 {
                assert!(end > first);
            }
            let slice = update.take_delta_slice(end, 2 + parts, 96 * 1024);
            assert_eq!(slice.tiles.len(), end - start);
            let buffers = (slice.tiles.as_ptr(), slice.payload.as_ptr());
            update.retry_slice = Some(slice);
            let DeltaSlice { begin, tiles, payload, .. } =
                update.take_delta_slice(end, 2 + parts, 96 * 1024);
            assert_eq!((tiles.as_ptr(), payload.as_ptr()), buffers);
            assert_eq!(update.frame.next_tile, start);
            assert_eq!(begin.frame_id, 2 + parts);
            assert_eq!(tiles[0].off, 0);
            let bytes = wire_bytes(tiles.len(), payload.len());
            peak = peak.max(bytes);
            total += bytes;
            assert!(bytes <= burst_bytes);
            assert_eq!(begin.crc, util::crc32(&payload));
            let received = receiver.assemble(&begin, &tiles, &payload).unwrap().unwrap();
            update.frame.apply_delta_slice(end, &mut baseline);
            assert_eq!(received.as_slice(), baseline.as_slice());
            parts += 1;
        }
        assert_eq!(baseline.as_slice(), source.as_slice());
        assert!(peak * 4 < complete_bytes);
        let old_tick = complete_bytes.div_ceil(tick_bytes);
        println!("relay_delta unsliced={complete_bytes}B peak_slice={peak}B one_tick_slice={first_bytes}B parts={parts} split_total={total}B starts_in_ticks={old_tick}->1");
    }

    #[test]
    fn superseding_a_partial_update_revisits_unsent_tiles_before_returning_to_motion() {
        let stage = Stage::default();
        let picture = Picture::new(256, 128, true, stage);
        let mut baseline = [0, 0, 0, 255].repeat(picture.width * picture.height);
        let mut source = baseline.clone();
        for x in [0, 64, 128] {
            source[x * 4] = 14;
        }
        let policy = Policy { sparse_tile_size: 0, ..Policy::default() };
        let encode = |data, pixels: &[u8], last_partial_tile| {
            prepare_frame(
                picture, data, Some(Baseline { pixels, damage: None, last_partial_tile }),
                stage, 80, &policy, 1, 2, 0, 96 * 1024, MAX_FRAME_BYTES, VIDEO_CODEC_DESKTOP,
            ).unwrap()
        };
        let mut pending = encode(Arc::new(source.clone()), &baseline, None);
        pending.apply_delta_slice(1, &mut baseline);
        source[0] = 27;
        let fresh = encode(Arc::new(source), &baseline, Some((0, 0)));
        assert_eq!(fresh.tiles.iter().map(|tile| tile.x).collect::<Vec<_>>(), [64, 128, 0]);
    }
}
