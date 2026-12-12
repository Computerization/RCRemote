//! The wire carries one Annex B access unit at a time. Validate the sequence
//! before handing it to FFmpeg and keep FLV's length prefixes off the wire.

use super::{MAX_HEIGHT, MAX_WIDTH};

pub(super) const START_CODE: &[u8] = &[0, 0, 0, 1];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    High444,
    I420,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Parameters<'a> {
    pub sps: &'a [u8],
    pub pps: &'a [u8],
}

pub(super) struct Picture<'a> {
    pub parameters: Option<Parameters<'a>>,
    pub pps_id: u32,
}

pub(super) fn inspect(
    data: &[u8],
    format: Format,
    size: [u32; 2],
    keyframe: bool,
) -> Result<Picture<'_>, String> {
    let mut sps = None;
    let mut pps = None;
    let mut last_mb = None;
    let mut picture_pps = None;
    for nalu in annex_b(data)? {
        let nalu = nalu?;
        let kind = nalu[0] & 31;
        match kind {
            1 | 5 if (kind == 5) == keyframe => {
                let mut bits = Bits::new(&nalu[1..]);
                let mb = bits.ue()?;
                let slice_type = bits.ue()?;
                let id = bits.ue()?;
                if slice_type > 9
                    || id > 255
                    || !matches!(slice_type % 5, 0 | 2)
                    || (keyframe && slice_type % 5 != 2)
                {
                    return Err("unsupported H.264 slice".into());
                }
                match (last_mb, picture_pps) {
                    (None, None) if mb == 0 => picture_pps = Some(id),
                    (Some(previous), Some(current)) if mb > previous && id == current => (),
                    _ => return Err("expected one complete H.264 picture".into()),
                }
                last_mb = Some(mb);
            }
            7 if keyframe && last_mb.is_none() && sps.is_none() => sps = Some(nalu),
            8 if keyframe && last_mb.is_none() && pps.is_none() => pps = Some(nalu),
            6 | 9 | 12 => (),
            _ => return Err("unexpected H.264 NAL or keyframe marker".into()),
        }
    }
    let pps_id = picture_pps.ok_or("missing H.264 picture")?;
    let parameters = match (keyframe, sps, pps) {
        (true, Some(sps), Some(pps)) => {
            let sequence_id = check_sps(sps, format, size)?;
            let mut bits = Bits::new(&pps[1..]);
            if pps.len() > 512 || bits.ue()? != pps_id || bits.ue()? != sequence_id {
                return Err("invalid H.264 picture parameter set".into());
            }
            Some(Parameters { sps, pps })
        }
        (false, None, None) => None,
        _ => return Err("H.264 keyframe requires SPS and PPS".into()),
    };
    Ok(Picture { parameters, pps_id })
}

pub(super) fn annex_b(data: &[u8]) -> Result<AnnexB<'_>, String> {
    const PREFIX: &[u8] = &[0, 0, 1];
    let data = data
        .strip_prefix(START_CODE)
        .or_else(|| data.strip_prefix(PREFIX))
        .ok_or("expected Annex B start code")?;
    Ok(AnnexB(Some(data)))
}

pub(super) struct AnnexB<'a>(Option<&'a [u8]>);

impl<'a> Iterator for AnnexB<'a> {
    type Item = Result<&'a [u8], String>;

    fn next(&mut self) -> Option<Self::Item> {
        let data = self.0.take()?;
        let mut nalu = data;
        if let Some(end) = data.windows(3).position(|bytes| bytes == [0, 0, 1]) {
            nalu = &data[..end];
            self.0 = Some(&data[end + 3..]);
        }
        while let Some(stripped) = nalu.strip_suffix(&[0]) {
            nalu = stripped;
        }
        if nalu.is_empty() || nalu[0] & 0x80 != 0 {
            return Some(Err("invalid H.264 NAL header".into()));
        }
        Some(Ok(nalu))
    }
}

fn check_sps(sps: &[u8], format: Format, size: [u32; 2]) -> Result<u32, String> {
    if sps.len() > 512 {
        return Err("oversized H.264 sequence parameter set".into());
    }
    let mut bits = Bits::new(&sps[1..]);
    let profile = bits.read(8)? as u8;
    bits.read(16)?;
    let sequence_id = bits.ue()?;
    let mut chroma = 1;
    if extended_profile(profile) {
        chroma = bits.ue()?;
        if chroma > 3 || (chroma == 3 && bits.flag()?) {
            return Err("unsupported H.264 chroma planes".into());
        }
        if bits.ue()? != 0 || bits.ue()? != 0 {
            return Err("expected 8-bit H.264".into());
        }
        bits.flag()?; // qpprime_y_zero_transform_bypass_flag
        if bits.flag()? {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if bits.flag()? {
                    skip_scaling_list(&mut bits, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let matches = match format {
        Format::High444 => profile == 244 && chroma == 3,
        Format::I420 => matches!(profile, 66 | 77 | 88 | 100) && chroma == 1,
    };
    if !matches || sequence_id > 31 {
        return Err(format!(
            "unexpected H.264 profile {profile} / chroma format {chroma}"
        ));
    }
    if bits.ue()? > 12 {
        return Err("invalid H.264 frame number size".into());
    }
    match bits.ue()? {
        0 if bits.ue()? <= 12 => (),
        1 => {
            bits.flag()?;
            bits.se()?;
            bits.se()?;
            let count = bits.ue()?;
            if count > 255 {
                return Err("invalid H.264 picture order cycle".into());
            }
            for _ in 0..count {
                bits.se()?;
            }
        }
        2 => (),
        _ => return Err("invalid H.264 picture order count".into()),
    }
    if bits.ue()? > 16 || bits.flag()? {
        return Err("unsupported H.264 picture references".into());
    }
    let width_mb = bits.ue()?.checked_add(1).ok_or("invalid H.264 width")?;
    let height_mb = bits.ue()?.checked_add(1).ok_or("invalid H.264 height")?;
    if !bits.flag()? {
        return Err("expected progressive H.264".into());
    }
    bits.flag()?; // direct_8x8_inference_flag
    let (crop_x, crop_y) = if bits.flag()? {
        let unit = if chroma == 1 { 2 } else { 1 };
        (crop(&mut bits, unit)?, crop(&mut bits, unit)?)
    } else {
        (0, 0)
    };
    let width = visible_size(width_mb, crop_x, MAX_WIDTH)?;
    let height = visible_size(height_mb, crop_y, MAX_HEIGHT)?;
    if [width, height] != size {
        return Err(format!("unexpected H.264 size {width}x{height}"));
    }
    check_color(&mut bits)?;
    Ok(sequence_id)
}

fn check_color(bits: &mut Bits<'_>) -> Result<(), String> {
    if !bits.flag()? {
        return Err("missing H.264 video usability information".into());
    }
    if bits.flag()? && bits.read(8)? == 255 {
        bits.read(16)?;
        bits.read(16)?;
    }
    if bits.flag()? {
        bits.flag()?; // overscan_appropriate_flag
    }
    if bits.flag()? {
        bits.read(3)?; // video_format
        if bits.flag()?
            && bits.flag()?
            && bits.read(8)? == 1
            && bits.read(8)? == 1
            && bits.read(8)? == 1
        {
            return Ok(());
        }
    }
    Err("expected full-range BT.709 H.264".into())
}

fn crop(bits: &mut Bits<'_>, unit: u32) -> Result<u32, String> {
    bits.ue()?
        .checked_add(bits.ue()?)
        .and_then(|sum| sum.checked_mul(unit))
        .ok_or_else(|| "invalid H.264 cropping".into())
}

fn visible_size(macroblocks: u32, crop: u32, max_axis: u32) -> Result<u32, String> {
    // Limit the allocation even if a small displayed rectangle hides most of it.
    if macroblocks > max_axis / 16 || crop >= 16 {
        return Err("unsupported H.264 coded size or cropping".into());
    }
    Ok(macroblocks * 16 - crop)
}

pub(super) fn extended_profile(profile: u8) -> bool {
    matches!(
        profile,
        44 | 83 | 86 | 100 | 110 | 118 | 122 | 128 | 134 | 135 | 138 | 139 | 144 | 244
    )
}

fn skip_scaling_list(bits: &mut Bits<'_>, count: usize) -> Result<(), String> {
    let mut last = 8i32;
    let mut next = 8i32;
    for _ in 0..count {
        if next != 0 {
            next = (last + bits.se()?.rem_euclid(256)) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Ok(())
}

// Read only the necessary RBSP prefix without copying the compressed slice.
struct Bits<'a> {
    bytes: &'a [u8],
    zeroes: u8,
    byte: u8,
    left: u8,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            zeroes: 0,
            byte: 0,
            left: 0,
        }
    }

    fn flag(&mut self) -> Result<bool, String> {
        if self.left == 0 {
            let (&byte, rest) = self.bytes.split_first().ok_or("truncated H.264 header")?;
            self.bytes = rest;
            if self.zeroes == 2 && byte == 3 {
                self.zeroes = 0;
                return self.flag();
            }
            self.zeroes = if byte == 0 {
                self.zeroes.saturating_add(1).min(2)
            } else {
                0
            };
            self.byte = byte;
            self.left = 8;
        }
        self.left -= 1;
        Ok(self.byte & (1 << self.left) != 0)
    }

    fn read(&mut self, count: u32) -> Result<u32, String> {
        let mut result = 0;
        for _ in 0..count {
            result = (result << 1) | u32::from(self.flag()?);
        }
        Ok(result)
    }

    fn ue(&mut self) -> Result<u32, String> {
        let mut zeroes = 0;
        while !self.flag()? {
            zeroes += 1;
            if zeroes > 30 {
                return Err("oversized H.264 Exp-Golomb code".into());
            }
        }
        Ok((1 << zeroes) - 1 + self.read(zeroes)?)
    }

    fn se(&mut self) -> Result<i32, String> {
        let code = self.ue()?;
        let magnitude = code.div_ceil(2) as i32;
        Ok(if code % 2 == 0 { -magnitude } else { magnitude })
    }
}
