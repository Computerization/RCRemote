use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::{quic, util};
use std::borrow::Cow;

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
    let bgra = raw || lossless;
    let format = if bgra {
        codec::FMT_BGRA
    } else {
        codec::FMT_RGB565
    };
    let payload = match (raw, full) {
        (true, true) => Cow::Borrowed(pixels),
        (false, true) if lossless => {
            match codec::compress_frame_bounded(pixels, 1, capture_bytes - 1) {
                Some(bytes) => Cow::Owned(bytes),
                None => Cow::Borrowed(pixels),
            }
        }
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
}
