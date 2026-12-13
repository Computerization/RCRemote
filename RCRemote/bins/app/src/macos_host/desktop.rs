use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::{quic, util};
use std::borrow::Cow;
use std::thread;
use zlib_rs::adler32::{adler32, adler32_combine};
use zlib_rs::{Deflate, DeflateFlush, Status};

const MAX_TILES_TO_TIGHTEN: usize = 8;
const COMPRESSION_SAMPLE: usize = 64 * 1024;
const COMPRESSION_WORKERS: usize = 4;

pub(super) struct Update<'a> {
    pub(super) begin: FrameBegin,
    pub(super) tiles: Vec<TileDesc>,
    pub(super) payload: Cow<'a, [u8]>,
}

/// Encode tightly packed BGRA against the last delivered BGRA capture. Force
/// a keyframe when changing format or when the receiver loses its baseline.
/// Raw takes precedence over lossless compression.
pub(super) fn encode<'a>(
    pixels: &'a [u8],
    previous: &[u8],
    width: u16,
    height: u16,
    frame_id: u32,
    force_key: bool,
    raw: bool,
    lossless: bool,
) -> Option<Update<'a>> {
    let (w, h) = (usize::from(width), usize::from(height));
    let capture_stride = w * 4;
    let capture_bytes = capture_stride.checked_mul(h)?;
    if capture_bytes == 0 || capture_bytes > u32::MAX as usize || pixels.len() != capture_bytes {
        return None;
    }

    let force_key = force_key || previous.len() != capture_bytes;
    if lossless && !raw {
        return encode_lossless(pixels, previous, width, height, frame_id, force_key);
    }
    let dirty = if force_key {
        Vec::new()
    } else {
        codec::detect_dirty_tiles(previous, pixels, capture_stride, w, h, codec::TILE)
    };
    if !force_key && dirty.is_empty() {
        return None;
    }

    let dirty_bytes = dirty.iter().map(|&(_, _, w, h)| w * h * 4).sum();
    let full = force_key
        || dirty.len() > u16::MAX as usize
        || if raw {
            quic::video::wire_bytes(dirty.len(), dirty_bytes)
                >= quic::video::wire_bytes(0, capture_bytes)
        } else {
            dirty.len() * 2 > w.div_ceil(codec::TILE) * h.div_ceil(codec::TILE)
        };
    let mut tiles = Vec::new();
    let bgra = raw;
    let format = if bgra {
        codec::FMT_BGRA
    } else {
        codec::FMT_RGB565
    };
    let payload = match (raw, full) {
        (true, true) => Cow::Borrowed(pixels),
        (false, true) => {
            let mut packed = Vec::new();
            codec::bgra_to_rgb565(pixels, w * h, &mut packed);
            Cow::Owned(
                codec::compress_frame_bounded(&packed, 1, packed.len() - 1).unwrap_or(packed),
            )
        }
        (true, false) => {
            tiles.reserve(dirty.len());
            let mut bytes = Vec::with_capacity(dirty_bytes);
            for (x, y, w, h) in dirty {
                let row_bytes = w * 4;
                tiles.push(TileDesc {
                    x: x as u16,
                    y: y as u16,
                    w: w as u16,
                    h: h as u16,
                    off: bytes.len() as u32,
                    len: (row_bytes * h) as u32,
                });
                for row in y..y + h {
                    let start = row * capture_stride + x * 4;
                    bytes.extend_from_slice(&pixels[start..start + row_bytes]);
                }
            }
            Cow::Owned(bytes)
        }
        (false, false) => {
            tiles.reserve(dirty.len());
            let bodies =
                codec::compress_desktop_tiles(pixels, capture_stride, &dirty, format, 2, 1);
            let mut bytes = Vec::new();
            for ((x, y, w, h), body) in dirty.into_iter().zip(bodies) {
                tiles.push(TileDesc {
                    x: x as u16,
                    y: y as u16,
                    w: w as u16,
                    h: h as u16,
                    off: bytes.len() as u32,
                    len: body.len() as u32,
                });
                bytes.extend_from_slice(&body);
            }
            Cow::Owned(bytes)
        }
    };
    let begin = FrameBegin {
        frame_id,
        width,
        height,
        stride: u32::from(width) * if bgra { 4 } else { 2 },
        fmt: format,
        chunks: 1,
        comp: u8::from(!raw),
        crc: util::crc32(&payload),
        monitor: 0,
        ts_ms: util::now_ms(),
        mode: if full {
            FrameMode::Full
        } else {
            FrameMode::Tiles
        } as u8,
        tile: codec::TILE as u16,
        tile_count: tiles.len() as u16,
    };
    Some(Update {
        begin,
        tiles,
        payload,
    })
}

fn encode_lossless<'a>(
    pixels: &'a [u8],
    previous: &[u8],
    width_px: u16,
    height: u16,
    frame_id: u32,
    force_key: bool,
) -> Option<Update<'a>> {
    let width = usize::from(width_px);
    let stride = width * 4;
    let mut dirty = if force_key {
        Vec::new()
    } else {
        dirty_tiles(previous, pixels, stride, width)
    };
    if !force_key && dirty.is_empty() {
        return None;
    }

    // Tile descriptors already carry exact rectangle dimensions. Tighten
    // sparse updates within their original grid cells to keep them disjoint.
    if dirty.len() <= MAX_TILES_TO_TIGHTEN {
        for tile in &mut dirty {
            *tile = tight_tile(previous, pixels, stride, *tile);
        }
    }
    let dirty_bytes = dirty.iter().map(|&(_, _, w, h)| w * h * 4).sum();
    let raw_wire_bytes = quic::video::wire_bytes(0, pixels.len());
    let delta_wire_bytes = quic::video::wire_bytes(dirty.len(), dirty_bytes);
    let raw_full = force_key || delta_wire_bytes >= raw_wire_bytes;
    let compressed = if raw_full || dirty_bytes >= pixels.len() / 2 {
        let alternative = if raw_full {
            raw_wire_bytes
        } else {
            delta_wire_bytes
        };
        compress_full(pixels, alternative - quic::video::wire_bytes(0, 0))
    } else {
        None
    };
    let full = raw_full || compressed.is_some();
    let tile_bodies = if !full && (12..pixels.len() / 2).contains(&dirty_bytes) {
        let bodies = codec::compress_desktop_tiles(
            pixels,
            stride,
            &dirty,
            codec::FMT_BGRA,
            COMPRESSION_WORKERS,
            1,
        );
        let bytes: usize = bodies.iter().map(Vec::len).sum();
        (bytes <= dirty_bytes * 7 / 8).then_some((bodies, bytes))
    } else {
        None
    };
    let comp = u8::from(compressed.is_some() || tile_bodies.is_some());
    let mut tiles = Vec::new();
    let payload = if let Some(compressed) = compressed {
        Cow::Owned(compressed)
    } else if full {
        Cow::Borrowed(pixels)
    } else {
        let (bodies, bytes) = tile_bodies.unwrap_or_else(|| (Vec::new(), dirty_bytes));
        tiles.reserve(dirty.len());
        let mut payload = Vec::with_capacity(bytes);
        for (index, (x, y, w, h)) in dirty.into_iter().enumerate() {
            let off = payload.len();
            if let Some(body) = bodies.get(index) {
                payload.extend_from_slice(body);
            } else {
                let row_bytes = w * 4;
                for row in y..y + h {
                    let start = row * stride + x * 4;
                    payload.extend_from_slice(&pixels[start..start + row_bytes]);
                }
            }
            tiles.push(TileDesc {
                x: x as u16,
                y: y as u16,
                w: w as u16,
                h: h as u16,
                off: off as u32,
                len: (payload.len() - off) as u32,
            });
        }
        Cow::Owned(payload)
    };
    let begin = FrameBegin {
        frame_id,
        width: width_px,
        height,
        stride: stride as u32,
        fmt: codec::FMT_BGRA,
        chunks: 1,
        comp,
        crc: util::crc32(&payload),
        monitor: 0,
        ts_ms: util::now_ms(),
        mode: if full {
            FrameMode::Full
        } else {
            FrameMode::Tiles
        } as u8,
        tile: codec::TILE as u16,
        tile_count: tiles.len() as u16,
    };
    Some(Update {
        begin,
        tiles,
        payload,
    })
}

fn tight_tile(
    previous: &[u8],
    pixels: &[u8],
    stride: usize,
    (x, y, width, height): codec::TileBounds,
) -> codec::TileBounds {
    let (mut left, mut top) = (width, y + height);
    let (mut right, mut bottom) = (0, y);
    for row in y..y + height {
        let start = row * stride + x * 4;
        let range = start..start + width * 4;
        let before = &previous[range.clone()];
        let after = &pixels[range];
        if before == after {
            continue;
        }
        top = top.min(row);
        bottom = row + 1;
        if left > 0 || right < width {
            let mut changed = before
                .as_chunks::<4>()
                .0
                .iter()
                .zip(after.as_chunks::<4>().0)
                .enumerate()
                .filter(|(_, (before, after))| before != after)
                .map(|(column, _)| column);
            // The row comparison above establishes that at least one pixel changed.
            let first = changed.next().unwrap();
            left = left.min(first);
            right = right.max(changed.next_back().unwrap_or(first) + 1);
        }
    }
    (x + left, top, right - left, bottom - top)
}

fn compress_full(pixels: &[u8], alternative: usize) -> Option<Vec<u8>> {
    let limit = alternative * 7 / 8;
    if pixels.len() < COMPRESSION_WORKERS * COMPRESSION_SAMPLE {
        let mut compressed = codec::compress_frame_bounded(pixels, 1, limit)?;
        compressed.shrink_to_fit();
        return Some(compressed);
    }

    // Avoid a full deflate when none of the sampled areas save 12.5%.
    let last = pixels.len() - COMPRESSION_SAMPLE;
    let sample_limit = COMPRESSION_SAMPLE * 7 / 8;
    let samples = [0, last / 2, last].map(|start| {
        codec::compress_frame_bounded(&pixels[start..start + COMPRESSION_SAMPLE], 1, sample_limit)
            .map(|sample| sample.len())
    });
    if samples.iter().all(Option::is_none) {
        return None;
    }
    // Detailed regions gain little from a longer search for matching bytes.
    let high_detail = samples
        .into_iter()
        .any(|sample| sample.is_none_or(|bytes| bytes > COMPRESSION_SAMPLE / 3));
    let level = if high_detail { 1 } else { 4 };
    compress_full_parallel(pixels, level, limit)
}

fn compress_full_parallel(pixels: &[u8], level: i32, limit: usize) -> Option<Vec<u8>> {
    const WRAPPER_BYTES: usize = 6;
    let body_limit = limit.checked_sub(WRAPPER_BYTES)?;
    let mut parts = pixels.chunks(pixels.len().div_ceil(COMPRESSION_WORKERS));
    let last = parts.next_back()?;
    let segments = thread::scope(|scope| {
        let workers = parts
            .map(|part| {
                thread::Builder::new().spawn_scoped(scope, move || {
                    deflate_segment(part, level, body_limit, false)
                })
            })
            .collect::<std::io::Result<Vec<_>>>()
            .ok()?;
        let last = deflate_segment(last, level, body_limit, true)?;
        let mut segments = Vec::with_capacity(COMPRESSION_WORKERS);
        for worker in workers {
            segments.push(worker.join().ok()??);
        }
        segments.push(last);
        Some(segments)
    })?;

    let length = WRAPPER_BYTES
        + segments
            .iter()
            .map(|(bytes, _, _)| bytes.len())
            .sum::<usize>();
    if length > limit {
        return None;
    }
    // Sync flush byte-aligns each non-final raw DEFLATE segment. Wrap the
    // segments in one zlib stream for the existing desktop frame decoder.
    let mut output = Vec::with_capacity(length);
    output.extend_from_slice(&[0x78, if level == 1 { 0x01 } else { 0x5e }]);
    let mut checksum = 1;
    for (bytes, segment_checksum, input_len) in segments {
        output.extend_from_slice(&bytes);
        checksum = adler32_combine(checksum, segment_checksum, input_len);
    }
    output.extend_from_slice(&checksum.to_be_bytes());
    Some(output)
}

fn deflate_segment(
    input: &[u8],
    level: i32,
    limit: usize,
    last: bool,
) -> Option<(Vec<u8>, u32, u64)> {
    // Allow space for the sync marker beyond the finished-stream bound.
    let capacity = (zlib_rs::compress_bound(input.len()) + 8).min(limit);
    let mut output = Vec::with_capacity(capacity);
    let mut encoder = Deflate::new(level, false, 15);
    let (flush, expected) = if last {
        (DeflateFlush::Finish, Status::StreamEnd)
    } else {
        (DeflateFlush::SyncFlush, Status::Ok)
    };
    let status = encoder
        .compress_uninit(input, output.spare_capacity_mut(), flush)
        .ok()?;
    let length = encoder.total_out() as usize;
    if status != expected || encoder.total_in() != input.len() as u64 || length >= capacity {
        return None;
    }
    // The deflater initialized exactly `length` bytes in the spare capacity.
    unsafe { output.set_len(length) };
    Some((output, adler32(1, input), input.len() as u64))
}

fn dirty_tiles(
    previous: &[u8],
    pixels: &[u8],
    stride: usize,
    width: usize,
) -> Vec<codec::TileBounds> {
    let band_bytes = stride * codec::TILE;
    let mut dirty = Vec::new();
    for (band, (before, after)) in previous
        .chunks(band_bytes)
        .zip(pixels.chunks(band_bytes))
        .enumerate()
    {
        // Compare whole bands contiguously before visiting individual tiles.
        if before != after {
            let height = after.len() / stride;
            dirty.extend(
                codec::detect_dirty_tiles(before, after, stride, width, height, codec::TILE)
                    .into_iter()
                    .map(|(x, y, w, h)| (x, y + band * codec::TILE, w, h)),
            );
        }
    }
    dirty
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::assembler::{rgb565_to_bgra, FrameAssembler};

    #[test]
    fn full_and_edge_tile_round_trip_in_all_modes() {
        let width = (codec::TILE + 1) as u16;
        let height = 32;
        let count = usize::from(width) * usize::from(height);
        let previous = [17, 91, 201, 83].repeat(count);
        let mut pixels = previous.clone();
        for row in pixels.chunks_exact_mut(usize::from(width) * 4) {
            row[usize::from(width - 1) * 4..].copy_from_slice(&[51, 137, 232, 149]);
        }

        for (raw, lossless) in [(true, false), (true, true), (false, true), (false, false)] {
            let key = encode(&previous, &[], width, height, 1, false, raw, lossless).unwrap();
            assert!(key.begin.is_keyframe());
            assert_eq!(key.begin.comp, u8::from(!raw));
            assert_eq!(matches!(&key.payload, Cow::Borrowed(_)), raw);
            if raw {
                assert_eq!(key.payload.as_ptr(), previous.as_ptr());
            }
            let delta = encode(&pixels, &previous, width, height, 2, false, raw, lossless).unwrap();
            assert_eq!(delta.tiles.len(), 1);
            let tile = &delta.tiles[0];
            assert_eq!((tile.x, tile.y, tile.w, tile.h), (width - 1, 0, 1, height));
            assert_eq!((tile.off, tile.len as usize), (0, delta.payload.len()));
            if lossless && !raw {
                assert_eq!(key.begin.fmt, codec::FMT_BGRA);
                assert_eq!(key.begin.stride, u32::from(width) * 4);
                assert!(key.payload.len() < previous.len());
                assert!(delta.payload.len() < usize::from(height) * 4);
            }
            let mut assembler = FrameAssembler::new();
            for update in [key, delta] {
                assert_eq!(util::crc32(&update.payload), update.begin.crc);
                assert!(assembler
                    .assemble(&update.begin, &update.tiles, &update.payload)
                    .unwrap()
                    .is_some());
                if lossless && !raw && update.begin.is_keyframe() {
                    assert_eq!(assembler.canvas(), previous);
                }
            }
            let mut expected = pixels.clone();
            if !raw && !lossless {
                let mut packed = Vec::new();
                codec::bgra_to_rgb565(&pixels, count, &mut packed);
                rgb565_to_bgra(&packed, &mut expected);
            }
            assert_eq!(assembler.canvas(), expected);
            assert!(encode(&pixels, &pixels, width, height, 3, false, raw, lossless).is_none());
        }
    }

    #[test]
    fn full_updates_cover_force_key_and_dense_damage() {
        let width = (codec::TILE * 2) as u16;
        let previous = vec![0; usize::from(width) * 4];
        let pixels = vec![255; previous.len()];
        for (raw, lossless) in [(true, false), (false, true), (false, false)] {
            for (baseline, force) in [(&previous, false), (&pixels, true)] {
                let update = encode(&pixels, baseline, width, 1, 3, force, raw, lossless).unwrap();
                assert!(update.begin.is_keyframe());
                assert!(update.tiles.is_empty());
            }
        }
        assert!(encode(&pixels[..4], &previous, width, 1, 3, false, true, false).is_none());
    }

    #[test]
    fn lossless_full_frame_borrows_bgra_when_compression_expands() {
        let pixels = [17, 91, 201, 83];
        let update = encode(&pixels, &[], 1, 1, 1, true, false, true).unwrap();
        assert!(
            matches!(&update.payload, Cow::Borrowed(bytes) if bytes.as_ptr() == pixels.as_ptr())
        );
        let mut assembler = FrameAssembler::new();
        assert!(assembler
            .assemble(&update.begin, &update.tiles, &update.payload)
            .unwrap()
            .is_some());
        assert_eq!(assembler.canvas(), pixels);
    }

    #[test]
    fn parallel_lossless_keyframe_round_trips_mixed_detail() {
        let (width, height) = (641u16, 485u16);
        let mut pixels = vec![0; usize::from(width) * usize::from(height) * 4];
        for (y, row) in pixels.chunks_exact_mut(usize::from(width) * 4).enumerate() {
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                pixel.copy_from_slice(&[(x / 5) as u8, (y / 3) as u8, (x + y) as u8, 255]);
            }
        }
        let middle = (pixels.len() - COMPRESSION_SAMPLE) / 2;
        let mut random = 0x7E6A_01D5u32;
        for bytes in pixels[middle..middle + COMPRESSION_SAMPLE].chunks_exact_mut(4) {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            bytes.copy_from_slice(&random.to_le_bytes());
        }
        assert!(compress_full(&pixels, 32).is_none());
        let update = encode(&pixels, &[], width, height, 1, true, false, true).unwrap();
        assert!(update.begin.is_keyframe());
        assert_eq!(update.begin.comp, 1);
        let decoded = FrameAssembler::new()
            .assemble(&update.begin, &update.tiles, &update.payload)
            .unwrap()
            .unwrap();
        assert_eq!(decoded.as_slice(), &pixels);
    }
}
