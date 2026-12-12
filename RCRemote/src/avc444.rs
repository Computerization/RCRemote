//! AVC444 and AVC444v2 plane packing from [MS-RDPEGFX] §§3.3.8.3.1–3.3.8.3.3.
//!
//! Each packed frame consists of two planar YUV420 pictures. The main one
//! carries luma and the average chroma of each 2×2 block. The auxiliary one
//! carries three individual chroma samples per block. The reverse filter
//! recovers the fourth sample from the average and those three samples.
//!
//! The packing was cross-checked against [FreeRDP 3.16.0] (Apache-2.0).
//! The H.264 backend takes and returns the sample bytes directly. Luma, chroma,
//! and samples carried in auxiliary luma all use the full byte range.
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
//! [FreeRDP 3.16.0]: https://github.com/FreeRDP/FreeRDP/blob/3.16.0/libfreerdp/primitives/prim_YUV.c

use std::fmt;

use crate::assembler::MAX_FRAME_PIXELS;

mod wire;
pub use wire::{decode_envelope, encode_envelope, EncodedPair, ENVELOPE_HEADER_LEN};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Variant {
    /// AVC444 with auxiliary U and V rows interleaved in groups of eight.
    V1,
    /// AVC444v2 with auxiliary U and V in separate halves of each row.
    V2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Dimensions,
    Buffer,
    Planes,
    Region,
    Envelope,
    EnvelopeTooLarge,
    Allocation,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dimensions => "invalid AVC444 frame dimensions",
            Self::Buffer => "invalid AVC444 BGRA stride or buffer length",
            Self::Planes => "invalid AVC444 YUV420 dimensions or plane lengths",
            Self::Region => "AVC444 region is empty or outside the visible frame",
            Self::Envelope => "invalid AVC444 envelope header or stream lengths",
            Self::EnvelopeTooLarge => "AVC444 envelope exceeds the size limit",
            Self::Allocation => "could not allocate AVC444 buffer",
        })
    }
}

impl std::error::Error for Error {}

/// One tightly packed 8-bit YUV420p picture at the coded dimensions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Yuv420 {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl Yuv420 {
    fn new(width: usize, height: usize) -> Result<Self, Error> {
        let pixels = width * height;
        Ok(Self {
            width,
            height,
            y: zeroed(pixels)?,
            u: zeroed(pixels / 4)?,
            v: zeroed(pixels / 4)?,
        })
    }

    fn validate(&self, width: usize, height: usize) -> Result<(), Error> {
        let pixels = width * height;
        if self.width != width
            || self.height != height
            || self.y.len() != pixels
            || self.u.len() != pixels / 4
            || self.v.len() != pixels / 4
        {
            return Err(Error::Planes);
        }
        Ok(())
    }
}

/// Main and auxiliary pictures, both at the same coded dimensions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Yuv420Pair {
    pub main: Yuv420,
    pub aux: Yuv420,
}

/// A nonempty rectangle of visible pixels. Right and bottom edges are exclusive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Region {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// Minimum coded dimensions for the RCRemote plane layout.
///
/// V1 rounds width up to 2 and height up to 16 for complete auxiliary row
/// groups. V2 rounds width up to 4 and height up to 2 for its split planes.
pub fn coded_dimensions(
    variant: Variant,
    width: usize,
    height: usize,
) -> Result<(usize, usize), Error> {
    if width == 0
        || height == 0
        || width > 16_384
        || height > 16_384
        || width * height > MAX_FRAME_PIXELS
    {
        return Err(Error::Dimensions);
    }
    Ok(match variant {
        Variant::V1 => (width.next_multiple_of(2), height.next_multiple_of(16)),
        Variant::V2 => (width.next_multiple_of(4), height.next_multiple_of(2)),
    })
}

/// Pack a full BGRA frame, replicating the visible edges into coded padding.
/// The RGB transform is the full-range BT.709 integer transform in MS-RDPEGFX.
pub fn pack_bgra(
    variant: Variant,
    width: usize,
    height: usize,
    stride: usize,
    bgra: &[u8],
) -> Result<Yuv420Pair, Error> {
    let (coded_width, coded_height) = coded_dimensions(variant, width, height)?;
    validate_buffer(width, height, stride, bgra.len())?;
    let mut pair = Yuv420Pair {
        main: Yuv420::new(coded_width, coded_height)?,
        aux: Yuv420::new(coded_width, coded_height)?,
    };
    let source = BgraSource {
        width,
        height,
        stride,
        data: bgra,
    };
    pack_blocks(variant, &source, 0, 0, coded_width, coded_height, &mut pair);
    Ok(pair)
}

/// Refresh the packed samples that depend on the given visible regions.
///
/// Start with a pair from a full refresh of the same dimensions and variant.
/// Supply the whole current BGRA frame. Each region is expanded internally to
/// complete 2×2 blocks and through coded padding when it touches a visible edge.
/// All input is checked before the pair is modified.
pub fn pack_bgra_regions(
    variant: Variant,
    width: usize,
    height: usize,
    stride: usize,
    bgra: &[u8],
    regions: &[Region],
    pair: &mut Yuv420Pair,
) -> Result<(), Error> {
    let (coded_width, coded_height) = coded_dimensions(variant, width, height)?;
    validate_buffer(width, height, stride, bgra.len())?;
    pair.main.validate(coded_width, coded_height)?;
    pair.aux.validate(coded_width, coded_height)?;
    validate_regions(width, height, regions)?;
    let source = BgraSource {
        width,
        height,
        stride,
        data: bgra,
    };
    for region in regions {
        let right = region.x + region.width;
        let bottom = region.y + region.height;
        let coded_right = if right == width {
            coded_width
        } else {
            right.next_multiple_of(2)
        };
        let coded_bottom = if bottom == height {
            coded_height
        } else {
            bottom.next_multiple_of(2)
        };
        pack_blocks(
            variant,
            &source,
            region.x & !1,
            region.y & !1,
            coded_right,
            coded_bottom,
            pair,
        );
    }
    Ok(())
}

/// Reconstruct a tightly packed visible BGRA frame from both decoded pictures.
/// The output alpha is opaque. AVC quantization and integer color conversion
/// can alter the reconstructed sample values.
pub fn reconstruct_bgra(
    variant: Variant,
    width: usize,
    height: usize,
    main: &Yuv420,
    aux: &Yuv420,
) -> Result<Vec<u8>, Error> {
    let (coded_width, coded_height) = coded_dimensions(variant, width, height)?;
    main.validate(coded_width, coded_height)?;
    aux.validate(coded_width, coded_height)?;
    let mut out = zeroed(width * height * 4)?;
    reconstruct_region(
        variant,
        main,
        aux,
        Region {
            x: 0,
            y: 0,
            width,
            height,
        },
        width * 4,
        &mut out,
    );
    Ok(out)
}

/// Reconstruct regions of a surface in place using both decoded pictures.
///
/// Rectangles may start and end on any visible pixel. Chroma reconstruction
/// uses the surrounding 2×2 block, then writes just the requested pixels.
/// All input is checked before writing, and an empty list is a no-op.
pub fn reconstruct_bgra_regions(
    variant: Variant,
    width: usize,
    height: usize,
    main: &Yuv420,
    aux: &Yuv420,
    regions: &[Region],
    stride: usize,
    out: &mut [u8],
) -> Result<(), Error> {
    let (coded_width, coded_height) = coded_dimensions(variant, width, height)?;
    main.validate(coded_width, coded_height)?;
    aux.validate(coded_width, coded_height)?;
    validate_buffer(width, height, stride, out.len())?;
    validate_regions(width, height, regions)?;
    for &region in regions {
        reconstruct_region(variant, main, aux, region, stride, out);
    }
    Ok(())
}

fn validate_buffer(width: usize, height: usize, stride: usize, len: usize) -> Result<(), Error> {
    let row = width * 4;
    if stride < row
        || (height - 1)
            .checked_mul(stride)
            .and_then(|offset| offset.checked_add(row))
            .is_none_or(|needed| needed > len)
    {
        return Err(Error::Buffer);
    }
    Ok(())
}

fn validate_regions(width: usize, height: usize, regions: &[Region]) -> Result<(), Error> {
    for region in regions {
        if region.width == 0
            || region.height == 0
            || region.x > width
            || region.y > height
            || region.width > width - region.x
            || region.height > height - region.y
        {
            return Err(Error::Region);
        }
    }
    Ok(())
}

fn zeroed(len: usize) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| Error::Allocation)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

struct BgraSource<'a> {
    width: usize,
    height: usize,
    stride: usize,
    data: &'a [u8],
}

impl BgraSource<'_> {
    fn yuv(&self, x: usize, y: usize) -> (u8, Chroma) {
        let idx = y.min(self.height - 1) * self.stride + x.min(self.width - 1) * 4;
        let b = i32::from(self.data[idx]);
        let g = i32::from(self.data[idx + 1]);
        let r = i32::from(self.data[idx + 2]);
        let luma = (54 * r + 183 * g + 18 * b) >> 8;
        let u = ((-29 * r - 99 * g + 128 * b) >> 8) + 128;
        let v = ((128 * r - 116 * g - 12 * b) >> 8) + 128;
        (
            byte(luma),
            Chroma {
                u: byte(u),
                v: byte(v),
            },
        )
    }
}

#[derive(Clone, Copy)]
struct Chroma {
    u: u8,
    v: u8,
}

impl Chroma {
    fn average(block: [Self; 4]) -> Self {
        let [a, b, c, d] = block;
        let mean =
            |a, b, c, d| ((u16::from(a) + u16::from(b) + u16::from(c) + u16::from(d)) / 4) as u8;
        Self {
            u: mean(a.u, b.u, c.u, d.u),
            v: mean(a.v, b.v, c.v, d.v),
        }
    }

    fn reverse(self, b: Self, c: Self, d: Self) -> Self {
        let sample =
            |avg, b, c, d| byte(4 * i32::from(avg) - i32::from(b) - i32::from(c) - i32::from(d));
        Self {
            u: sample(self.u, b.u, c.u, d.u),
            v: sample(self.v, b.v, c.v, d.v),
        }
    }

    fn bgra(self, y: u8) -> [u8; 4] {
        let y = i32::from(y) << 8;
        let u = i32::from(self.u) - 128;
        let v = i32::from(self.v) - 128;
        [
            byte((y + 475 * u) >> 8),
            byte((y - 48 * u - 120 * v) >> 8),
            byte((y + 403 * v) >> 8),
            255,
        ]
    }
}

fn byte(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

/// Locations of the three auxiliary chroma samples for a single 2×2 block.
struct AuxBlock {
    top_right: ChromaLocation,
    bottom_left: ChromaLocation,
    bottom_right: ChromaLocation,
}

enum ChromaLocation {
    /// U and V at the same index in separate chroma planes.
    Separate(usize),
    /// U and V at different indices in the same plane.
    Luma(usize, usize),
    U(usize, usize),
    V(usize, usize),
}

impl ChromaLocation {
    fn get(&self, frame: &Yuv420) -> Chroma {
        let (u, v) = match *self {
            Self::Separate(i) => (frame.u[i], frame.v[i]),
            Self::Luma(u, v) => (frame.y[u], frame.y[v]),
            Self::U(u, v) => (frame.u[u], frame.u[v]),
            Self::V(u, v) => (frame.v[u], frame.v[v]),
        };
        Chroma { u, v }
    }

    fn put(&self, frame: &mut Yuv420, sample: Chroma) {
        let (plane, (u, v)) = match *self {
            Self::Separate(i) => {
                frame.u[i] = sample.u;
                frame.v[i] = sample.v;
                return;
            }
            Self::Luma(u, v) => (&mut frame.y, (u, v)),
            Self::U(u, v) => (&mut frame.u, (u, v)),
            Self::V(u, v) => (&mut frame.v, (u, v)),
        };
        plane[u] = sample.u;
        plane[v] = sample.v;
    }
}

impl AuxBlock {
    fn new(variant: Variant, width: usize, x: usize, y: usize) -> Self {
        let half = width / 2;
        let cx = x / 2;
        let cy = y / 2;
        match variant {
            Variant::V1 => {
                // B4/B5 use the first and second groups of eight rows.
                let u = (y / 16 * 16 + cy % 8) * width + x;
                let v = u + 8 * width;
                Self {
                    top_right: ChromaLocation::Separate(cy * half + cx),
                    bottom_left: ChromaLocation::Luma(u, v),
                    bottom_right: ChromaLocation::Luma(u + 1, v + 1),
                }
            }
            Variant::V2 => {
                // B4/B5 split auxiliary luma horizontally. B6–B9 split
                // both chroma planes, selecting a plane by column modulo four.
                let odd_top = y * width + cx;
                let odd_bottom = odd_top + width;
                let even_bottom = cy * half + x / 4;
                let second_half = even_bottom + width / 4;
                Self {
                    top_right: ChromaLocation::Luma(odd_top, odd_top + half),
                    bottom_left: if x % 4 == 0 {
                        ChromaLocation::U(even_bottom, second_half)
                    } else {
                        ChromaLocation::V(even_bottom, second_half)
                    },
                    bottom_right: ChromaLocation::Luma(odd_bottom, odd_bottom + half),
                }
            }
        }
    }
}

fn pack_blocks(
    variant: Variant,
    source: &BgraSource<'_>,
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
    pair: &mut Yuv420Pair,
) {
    let width = pair.main.width;
    for y in (top..bottom).step_by(2) {
        for x in (left..right).step_by(2) {
            let (ya, a) = source.yuv(x, y);
            let (yb, b) = source.yuv(x + 1, y);
            let (yc, c) = source.yuv(x, y + 1);
            let (yd, d) = source.yuv(x + 1, y + 1);
            let i = y * width + x;
            pair.main.y[i..i + 2].copy_from_slice(&[ya, yb]);
            pair.main.y[i + width..i + width + 2].copy_from_slice(&[yc, yd]);
            let avg = Chroma::average([a, b, c, d]);
            let ci = (y / 2) * (width / 2) + x / 2;
            pair.main.u[ci] = avg.u;
            pair.main.v[ci] = avg.v;

            let locations = AuxBlock::new(variant, width, x, y);
            locations.top_right.put(&mut pair.aux, b);
            locations.bottom_left.put(&mut pair.aux, c);
            locations.bottom_right.put(&mut pair.aux, d);
        }
    }
}

fn reconstruct_region(
    variant: Variant,
    main: &Yuv420,
    aux: &Yuv420,
    region: Region,
    stride: usize,
    out: &mut [u8],
) {
    let width = main.width;
    let right = region.x + region.width;
    let bottom = region.y + region.height;
    for y in (region.y & !1..bottom).step_by(2) {
        for x in (region.x & !1..right).step_by(2) {
            let locations = AuxBlock::new(variant, width, x, y);
            let b = locations.top_right.get(aux);
            let c = locations.bottom_left.get(aux);
            let d = locations.bottom_right.get(aux);
            let ci = (y / 2) * (width / 2) + x / 2;
            let avg = Chroma {
                u: main.u[ci],
                v: main.v[ci],
            };
            // The optional MS-RDPEGFX threshold is omitted so small real
            // differences between adjacent pixels survive reconstruction.
            let a = avg.reverse(b, c, d);
            let chroma = [[a, b], [c, d]];
            for py in y.max(region.y)..(y + 2).min(bottom) {
                for px in x.max(region.x)..(x + 2).min(right) {
                    let i = py * stride + px * 4;
                    let luma = main.y[py * width + px];
                    out[i..i + 4].copy_from_slice(&chroma[py - y][px - x].bgra(luma));
                }
            }
        }
    }
}
