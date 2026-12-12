use super::DecodeError;
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    sync::Arc,
};

extern "C" {
    fn rcr_vt_av1_decoder_available() -> bool;
    fn rcr_vt_av1_decoder_new(
        width: u32,
        height: u32,
        surface: bool,
        config: *const u8,
        config_len: usize,
        result: *mut i32,
    ) -> *mut c_void;
    fn rcr_vt_decoder_available(hevc: bool) -> bool;
    fn rcr_vt_decoder_new(
        width: u32,
        height: u32,
        hevc: bool,
        surface: bool,
        vps: *const u8,
        vps_len: usize,
        sps: *const u8,
        sps_len: usize,
        pps: *const u8,
        pps_len: usize,
        result: *mut i32,
    ) -> *mut c_void;
    fn rcr_vt_decoder_free(decoder: *mut c_void);
    fn rcr_vt_decoder_push(
        decoder: *mut c_void,
        avcc: *const u8,
        avcc_len: usize,
        pixels: *mut *mut c_void,
    ) -> i32;
    fn rcr_vt_frame_release(pixels: *mut c_void);
    fn rcr_macos_video_present_format(pixels: *mut c_void) -> u8;
    fn rcr_vt_frame_read_bgra(
        decoder: *mut c_void,
        pixels: *mut c_void,
        bgra: *mut u8,
        bgra_len: usize,
    ) -> i32;
}

// Bits shared with the native presenter. A zero mask requests CPU output.
pub(crate) const SURFACE_BGRA: u8 = 1;
pub(crate) const SURFACE_NV12: u8 = 2;

#[derive(Debug)]
pub(crate) struct GpuFrame {
    pixels: NonNull<c_void>,
    size: [u32; 2],
    surface_format: u8,
}

// The +1 CVPixelBuffer lease is independent of the decoder and its pool.
// Published buffers are immutable. The consumers use read-only access, and the
// presenter finishes GPU use before returning to the callback holding the lease.
unsafe impl Send for GpuFrame {}
unsafe impl Sync for GpuFrame {}

impl GpuFrame {
    pub(crate) fn size(&self) -> [u32; 2] {
        self.size
    }

    pub(crate) fn surface_format(&self) -> u8 {
        self.surface_format
    }

    pub(crate) fn as_raw(&self) -> *mut c_void {
        self.pixels.as_ptr()
    }

    /// Exceptional CPU fallback for a surface already delivered to the GUI.
    pub(crate) fn read_bgra(&self) -> Option<Arc<Vec<u8>>> {
        self.copy_bgra(ptr::null_mut()).ok()
    }

    fn copy_bgra(&self, decoder: *mut c_void) -> Result<Arc<Vec<u8>>, DecodeError> {
        let bytes = self.size[0] as usize * self.size[1] as usize * 4;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(bytes)
            .map_err(|_| DecodeError::HardwareUnavailable)?;
        let status =
            unsafe { rcr_vt_frame_read_bgra(decoder, self.as_raw(), pixels.as_mut_ptr(), bytes) };
        if status != 1 {
            return Err(DecodeError::HardwareUnavailable);
        }
        // Native initializes all bytes before returning success.
        unsafe { pixels.set_len(bytes) };
        Ok(Arc::new(pixels))
    }
}

impl Drop for GpuFrame {
    fn drop(&mut self) {
        unsafe { rcr_vt_frame_release(self.as_raw()) };
    }
}

pub(super) enum Frame {
    Cpu(Arc<Vec<u8>>),
    Gpu(Arc<GpuFrame>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Codec {
    H264,
    Hevc,
    Av1,
}

pub(super) fn available(codec: Codec) -> bool {
    match codec {
        Codec::Av1 => av1_decode_available(),
        _ => unsafe { rcr_vt_decoder_available(codec == Codec::Hevc) },
    }
}

pub(super) fn av1_decode_available() -> bool {
    // Exercise both the VideoToolbox hardware session and its BGRA output.
    static AVAILABLE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        if !unsafe { rcr_vt_av1_decoder_available() } {
            return false;
        }
        let mut decoder = Decoder::new(0, [320, 240], Codec::Av1);
        matches!(decoder.push(AV1_PROBE, true), Ok(Some(_)))
    });
    *AVAILABLE
}

pub(super) fn validate_size([width, height]: [u32; 2]) -> Result<(), DecodeError> {
    if (16..=4096).contains(&width)
        && (16..=4096).contains(&height)
        && width % 2 == 0
        && height % 2 == 0
        && width * height <= 4096 * 2304
    {
        Ok(())
    } else {
        Err(DecodeError::HardwareUnavailable)
    }
}

struct Session {
    handle: NonNull<c_void>,
    surface_requested: bool,
    vps: Option<Vec<u8>>,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl Session {
    fn new(
        [width, height]: [u32; 2],
        codec: Codec,
        surface: bool,
        vps: Option<&[u8]>,
        sps: &[u8],
        pps: &[u8],
    ) -> Result<Self, DecodeError> {
        let mut status = 0;
        let (vps_ptr, vps_len) = vps.map_or((ptr::null(), 0), |nal| (nal.as_ptr(), nal.len()));
        let handle = unsafe {
            rcr_vt_decoder_new(
                width,
                height,
                codec == Codec::Hevc,
                surface,
                vps_ptr,
                vps_len,
                sps.as_ptr(),
                sps.len(),
                pps.as_ptr(),
                pps.len(),
                &mut status,
            )
        };
        let handle = NonNull::new(handle).ok_or_else(|| {
            if status == 2 {
                bad_frame("Invalid VideoToolbox parameter sets or dimensions")
            } else {
                DecodeError::HardwareUnavailable
            }
        })?;
        Ok(Self {
            handle,
            surface_requested: surface,
            vps: vps.map(<[u8]>::to_vec),
            sps: sps.to_vec(),
            pps: pps.to_vec(),
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { rcr_vt_decoder_free(self.handle.as_ptr()) };
    }
}

pub(super) struct Decoder {
    pub(super) epoch: u32,
    pub(super) size: [u32; 2],
    pub(super) codec: Codec,
    session: Option<Session>,
    av1_config: Option<Vec<u8>>,
    avcc: Vec<u8>,
}

impl Decoder {
    pub(super) fn new(epoch: u32, size: [u32; 2], codec: Codec) -> Self {
        Self {
            epoch,
            size,
            codec,
            session: None,
            av1_config: None,
            avcc: Vec::new(),
        }
    }

    pub(super) fn push(
        &mut self,
        data: &[u8],
        keyframe: bool,
    ) -> Result<Option<Arc<Vec<u8>>>, DecodeError> {
        match self.push_frame(data, keyframe, 0)? {
            Some(Frame::Cpu(pixels)) => Ok(Some(pixels)),
            Some(Frame::Gpu(_)) => unreachable!("CPU-only VideoToolbox output requested"),
            None => Ok(None),
        }
    }

    pub(super) fn push_frame(
        &mut self,
        data: &[u8],
        keyframe: bool,
        formats: u8,
    ) -> Result<Option<Frame>, DecodeError> {
        let formats = formats & (SURFACE_BGRA | SURFACE_NV12);
        if self.codec == Codec::Av1 {
            return self.push_av1(data, keyframe, formats);
        }
        let sets = convert_annex_b(data, self.codec, keyframe, &mut self.avcc)?;
        let surface = formats & SURFACE_BGRA != 0;
        let can_upgrade = surface
            && keyframe
            && sets.sps.is_some()
            && sets.pps.is_some()
            && (self.codec != Codec::Hevc || sets.vps.is_some());
        let needs_session = self.session.as_ref().is_none_or(|session| {
            (can_upgrade && !session.surface_requested)
                || sets
                    .vps
                    .is_some_and(|vps| Some(vps) != session.vps.as_deref())
                || sets.sps.is_some_and(|sps| sps != session.sps)
                || sets.pps.is_some_and(|pps| pps != session.pps)
        });
        if needs_session {
            let (Some(sps), Some(pps), true) = (sets.sps, sets.pps, keyframe) else {
                return Err(bad_frame(
                    "Video configuration requires a keyframe with SPS and PPS",
                ));
            };
            if self.codec == Codec::Hevc && sets.vps.is_none() {
                return Err(bad_frame("HEVC configuration requires a VPS"));
            }
            // Close the old hardware decoder before requesting another session.
            self.session = None;
            self.session = Some(Session::new(
                self.size, self.codec, surface, sets.vps, sps, pps,
            )?);
        }

        self.decode_sample(None, formats)
    }

    fn push_av1(
        &mut self,
        data: &[u8],
        keyframe: bool,
        formats: u8,
    ) -> Result<Option<Frame>, DecodeError> {
        if !unsafe { rcr_vt_av1_decoder_available() } {
            return Err(DecodeError::HardwareUnavailable);
        }
        let surface = formats != 0;
        if let Some(config) = av1_config(data)? {
            let can_upgrade =
                keyframe && surface && self.session.as_ref().is_some_and(|s| !s.surface_requested);
            if can_upgrade || self.av1_config.as_ref() != Some(&config) {
                if !keyframe {
                    return Err(bad_frame("AV1 configuration changed outside a keyframe"));
                }
                self.session = None;
                self.av1_config = None;
                let mut status = 0;
                let handle = unsafe {
                    rcr_vt_av1_decoder_new(
                        self.size[0],
                        self.size[1],
                        surface,
                        config.as_ptr(),
                        config.len(),
                        &mut status,
                    )
                };
                self.session = Some(Session {
                    handle: NonNull::new(handle).ok_or_else(|| {
                        if status == 2 {
                            bad_frame("Invalid AV1 configuration")
                        } else {
                            DecodeError::HardwareUnavailable
                        }
                    })?,
                    surface_requested: surface,
                    vps: None,
                    sps: Vec::new(),
                    pps: Vec::new(),
                });
                self.av1_config = Some(config);
            }
        }
        if self.session.is_none() {
            return Err(bad_frame("AV1 keyframe must carry a sequence header"));
        }
        self.decode_sample(Some(data), formats)
    }

    fn decode_sample(
        &mut self,
        av1: Option<&[u8]>,
        formats: u8,
    ) -> Result<Option<Frame>, DecodeError> {
        let handle = self.session.as_ref().unwrap().handle;
        let sample = av1.unwrap_or(&self.avcc);
        let mut pixels = ptr::null_mut();
        let status = unsafe {
            rcr_vt_decoder_push(handle.as_ptr(), sample.as_ptr(), sample.len(), &mut pixels)
        };
        match status {
            0 => Ok(None),
            1 => {
                let pixels = NonNull::new(pixels).ok_or(DecodeError::HardwareUnavailable)?;
                let frame = GpuFrame {
                    pixels,
                    size: self.size,
                    surface_format: if formats == 0 {
                        0
                    } else {
                        unsafe { rcr_macos_video_present_format(pixels.as_ptr()) }
                    },
                };
                if frame.surface_format() & formats != 0 {
                    Ok(Some(Frame::Gpu(Arc::new(frame))))
                } else {
                    frame.copy_bgra(handle.as_ptr()).map(Frame::Cpu).map(Some)
                }
            }
            2 => Err(bad_frame("VideoToolbox rejected the access unit")),
            _ => Err(DecodeError::HardwareUnavailable),
        }
    }
}

// Synthetic 320x240 gray keyframe generated by libaom (Main, 8-bit 4:2:0).
const AV1_PROBE: &[u8] = &[
    0x12, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x04, 0x3c, 0xff, 0xbc, 0xda, 0xf9, 0x00, 0x40, 0x32,
    0x16, 0x10, 0x00, 0x84, 0x00, 0x00, 0x00, 0x80, 0x00, 0x20, 0x08, 0xfa, 0xe7, 0x1a, 0x53, 0x9c,
    0x9a, 0x81, 0x26, 0x05, 0xff, 0x94, 0x3c,
];

// ISO BMFF AV1CodecConfigurationRecord: four record bytes followed by the
// sized sequence header OBU. Samples are low-overhead OBUs, without NAL lengths.
fn av1_config(mut data: &[u8]) -> Result<Option<Vec<u8>>, DecodeError> {
    let invalid = || bad_frame("Malformed low-overhead AV1 OBU");
    let mut config = None;
    while let Some((&header, _)) = data.split_first() {
        if header & 0x83 != 0x02 {
            return Err(invalid());
        }
        let prefix = 1 + usize::from(header & 4 != 0);
        let mut offset = prefix;
        let mut size = 0u64;
        loop {
            if offset - prefix == 8 {
                return Err(invalid());
            }
            let byte = *data.get(offset).ok_or_else(invalid)?;
            size |= u64::from(byte & 127) << ((offset - prefix) * 7);
            offset += 1;
            if byte & 128 == 0 {
                break;
            }
        }
        let end = usize::try_from(size)
            .ok()
            .and_then(|size| offset.checked_add(size))
            .filter(|end| *end <= data.len())
            .ok_or_else(invalid)?;
        if (header >> 3) & 15 == 1 {
            if end > u16::MAX as usize || config.is_some() {
                return Err(invalid());
            }
            let mut record = av1_record(&data[offset..end])
                .ok_or_else(|| bad_frame("Invalid or unsupported AV1 sequence header"))?
                .to_vec();
            record.extend_from_slice(&data[..end]);
            config = Some(record);
        }
        data = &data[end..];
    }
    Ok(config)
}

struct Bits<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl Bits<'_> {
    fn read(&mut self, count: usize) -> Option<usize> {
        let mut value = 0;
        for _ in 0..count {
            let byte = *self.bytes.get(self.offset / 8)?;
            value = (value << 1) | usize::from((byte >> (7 - self.offset % 8)) & 1);
            self.offset += 1;
        }
        Some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.read(1)? != 0)
    }
}

fn av1_record(sequence: &[u8]) -> Option<[u8; 4]> {
    let mut bits = Bits {
        bytes: sequence,
        offset: 0,
    };
    // RCRemote hardware encoders use the Main profile (8/10-bit 4:2:0).
    if bits.read(3)? != 0 {
        return None;
    }
    bits.flag()?; // still_picture
    let reduced = bits.flag()?;
    let mut tier = false;
    let mut level;
    if reduced {
        level = bits.read(5)?;
    } else {
        let mut decoder_delay_bits = None;
        if bits.flag()? {
            // timing_info_present_flag
            bits.read(32)?; // num_units_in_display_tick
            bits.read(32)?; // time_scale
            if bits.flag()? {
                // equal_picture_interval, followed by uvlc
                let mut leading = 0;
                while !bits.flag()? {
                    leading += 1;
                    if leading == 32 {
                        return None;
                    }
                }
                bits.read(leading)?;
            }
            if bits.flag()? {
                // decoder_model_info_present_flag
                decoder_delay_bits = Some(bits.read(5)? + 1);
                bits.read(32)?;
                bits.read(5)?;
                bits.read(5)?;
            }
        }
        let display_delay_present = bits.flag()?;
        let operating_points = bits.read(5)? + 1;
        level = 0;
        for point in 0..operating_points {
            bits.read(12)?; // operating_point_idc
            let point_level = bits.read(5)?;
            let point_tier = point_level > 7 && bits.flag()?;
            if point == 0 {
                level = point_level;
                tier = point_tier;
            }
            if let Some(delay_bits) = decoder_delay_bits {
                if bits.flag()? {
                    bits.read(delay_bits)?;
                    bits.read(delay_bits)?;
                    bits.flag()?;
                }
            }
            if display_delay_present && bits.flag()? {
                bits.read(4)?;
            }
        }
    }

    let width_bits = bits.read(4)? + 1;
    let height_bits = bits.read(4)? + 1;
    let width = bits.read(width_bits)? + 1;
    let height = bits.read(height_bits)? + 1;
    if width > 4096 || height > 4096 || width * height > 4096 * 2304 {
        return None;
    }
    if !reduced && bits.flag()? {
        // frame_id_numbers_present_flag
        bits.read(7)?;
    }
    bits.read(3)?; // superblock size, filter intra, intra edge filter
    if !reduced {
        bits.read(4)?; // inter-intra, masked compound, warped motion, dual filter
        let order_hint = bits.flag()?;
        if order_hint {
            bits.read(2)?;
        }
        let screen_content_tools = bits.flag()? || bits.flag()?;
        if screen_content_tools && !bits.flag()? {
            bits.flag()?; // seq_force_integer_mv
        }
        if order_hint {
            bits.read(3)?;
        }
    }
    bits.read(3)?; // super-resolution, CDEF, restoration
    let high_bitdepth = bits.flag()?;
    let monochrome = bits.flag()?;
    let (primaries, transfer, matrix) = if bits.flag()? {
        (bits.read(8)?, bits.read(8)?, bits.read(8)?)
    } else {
        (2, 2, 2)
    };
    // Main profile has both subsampling flags set. RGB identity is outside
    // the supported Main 4:2:0 stream format.
    if !monochrome && (primaries, transfer, matrix) == (1, 13, 0) {
        return None;
    }
    bits.flag()?; // color_range
    let position = if monochrome { 0 } else { bits.read(2)? };
    Some([
        0x81,
        level as u8,
        (u8::from(tier) << 7)
            | (u8::from(high_bitdepth) << 6)
            | (u8::from(monochrome) << 4)
            | 0x0c
            | position as u8,
        0, // initial_presentation_delay_present is optional and omitted
    ])
}

fn bad_frame(message: &str) -> DecodeError {
    DecodeError::BadFrame(message.into())
}

#[derive(Default)]
struct ParameterSets<'a> {
    vps: Option<&'a [u8]>,
    sps: Option<&'a [u8]>,
    pps: Option<&'a [u8]>,
}

fn start_code(bytes: &[u8]) -> Option<usize> {
    // The optional zero byte of a four-byte prefix is removed with padding.
    bytes.windows(3).position(|bytes| bytes == [0, 0, 1])
}

fn convert_annex_b<'a>(
    annex_b: &'a [u8],
    codec: Codec,
    keyframe: bool,
    avcc: &mut Vec<u8>,
) -> Result<ParameterSets<'a>, DecodeError> {
    avcc.clear();
    let first = start_code(annex_b).ok_or_else(|| bad_frame("Missing Annex B start code"))?;
    if annex_b[..first].iter().any(|&byte| byte != 0) {
        return Err(bad_frame("Unexpected bytes before Annex B start code"));
    }
    let mut rest = &annex_b[first + 3..];
    let mut sets = ParameterSets::default();
    let mut has_vcl = false;
    let mut has_random_access = false;
    loop {
        let next = start_code(rest);
        let mut nal = &rest[..next.unwrap_or(rest.len())];
        while let [prefix @ .., 0] = nal {
            nal = prefix;
        }
        let Some(&header) = nal.first().filter(|&&header| header & 0x80 == 0) else {
            return Err(bad_frame("Invalid Annex B NAL header"));
        };
        let parameter_set = match codec {
            Codec::H264 => {
                let kind = header & 0x1f;
                has_vcl |= (1..=5).contains(&kind);
                has_random_access |= kind == 5;
                match kind {
                    7 => Some(&mut sets.sps),
                    8 => Some(&mut sets.pps),
                    _ => None,
                }
            }
            Codec::Av1 => return Err(bad_frame("AV1 does not use NAL units")),
            Codec::Hevc => {
                if nal.get(1).is_none_or(|byte| byte & 7 == 0) {
                    return Err(bad_frame("Invalid HEVC NAL header"));
                }
                let kind = (header >> 1) & 0x3f;
                has_vcl |= kind <= 31;
                has_random_access |= (16..=21).contains(&kind);
                match kind {
                    32 => Some(&mut sets.vps),
                    33 => Some(&mut sets.sps),
                    34 => Some(&mut sets.pps),
                    _ => None,
                }
            }
        };
        match parameter_set {
            Some(slot) => {
                if nal.len() > u16::MAX as usize || slot.is_some_and(|previous| previous != nal) {
                    return Err(bad_frame("Invalid or conflicting video parameter sets"));
                }
                *slot = Some(nal);
            }
            None => {
                let len =
                    u32::try_from(nal.len()).map_err(|_| bad_frame("Annex B NAL is too large"))?;
                avcc.try_reserve(4 + nal.len())
                    .map_err(|_| DecodeError::HardwareUnavailable)?;
                avcc.extend_from_slice(&len.to_be_bytes());
                avcc.extend_from_slice(nal);
            }
        }
        let Some(next) = next else { break };
        rest = &rest[next + 3..];
    }
    if !has_vcl || keyframe != has_random_access {
        return Err(bad_frame("Video picture does not match its frame header"));
    }
    Ok(sets)
}

#[cfg(test)]
mod tests {
    use super::*;

    // One black 128×128 IDR, generated from FFmpeg's color source with
    // libx264 baseline, single thread, zerolatency, and SEI removed.
    const BLACK_IDR: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1e, 0xda, 0x08, 0x11, 0xb0, 0x11, 0x00, 0x00,
        0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x78, 0x8f, 0x16, 0x2e, 0xa0, 0x00, 0x00, 0x00,
        0x01, 0x68, 0xce, 0x0f, 0xc8, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x3a, 0x26, 0x28, 0x00,
        0x09, 0x02, 0xc9, 0xc9, 0xc9, 0xc9, 0xc9, 0xc9, 0xc9, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75,
        0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75,
        0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75,
        0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xe0,
    ];
    // The same image encoded with libx265 Main, zerolatency and SEI removed.
    const BLACK_HEVC_IDR: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03,
        0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x3c, 0xba, 0x02, 0x40, 0x00, 0x00,
        0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x03, 0x00, 0x3c, 0xa0, 0x10, 0x20, 0x20, 0x59, 0x6e, 0x92, 0x93, 0x0b, 0xc0,
        0x5a, 0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x78, 0x10, 0x00, 0x00,
        0x00, 0x01, 0x44, 0x01, 0xc0, 0x71, 0x81, 0x12, 0x00, 0x00, 0x01, 0x28, 0x01, 0xad, 0xe0,
        0xd1, 0x17, 0xff, 0xd3, 0x91, 0x73, 0x22, 0xee, 0xba, 0xed, 0xa7, 0x18, 0xa0, 0x07, 0x14,
    ];

    #[test]
    fn builds_av1c_from_a_sized_sequence_header() {
        let Ok(Some(config)) = av1_config(AV1_PROBE) else {
            panic!("valid AV1 sequence header was rejected");
        };
        assert_eq!(&config[..4], &[0x81, 0, 0x0c, 0]);
        assert_eq!(&config[4..], &AV1_PROBE[2..15]);
        assert!(av1_config(&AV1_PROBE[..14]).is_err());
        assert!(av1_config(&[0x08, 0]).is_err());
        assert!(matches!(av1_config(&AV1_PROBE[15..]), Ok(None)));

        // Same Main sequence in 10-bit. The expected record matches FFmpeg's
        // MP4 muxer extradata for the corresponding libaom sample.
        let sequence = [
            0x0a, 0x0b, 0, 0, 0, 4, 0x3c, 0xff, 0xbc, 0xda, 0xf9, 0x40, 0x40,
        ];
        let Ok(Some(config)) = av1_config(&sequence) else {
            panic!("valid 10-bit AV1 sequence header was rejected");
        };
        assert_eq!(&config[..4], &[0x81, 0, 0x4c, 0]);
        assert_eq!(&config[4..], &sequence);
    }

    #[test]
    #[ignore = "requires macOS with VideoToolbox hardware AV1 decoding"]
    fn video_toolbox_decodes_av1_into_bgra() {
        assert!(av1_decode_available(), "hardware decode probe failed");
        let mut decoder = Decoder::new(1, [320, 240], Codec::Av1);
        let Ok(Some(pixels)) = decoder.push(AV1_PROBE, true) else {
            panic!("VideoToolbox did not return the AV1 keyframe");
        };
        assert_eq!(pixels.len(), 320 * 240 * 4);
        assert!(pixels.chunks_exact(4).all(|pixel| {
            let gray = pixel[0];
            (110..=145).contains(&gray)
                && gray.abs_diff(pixel[1]) <= 3
                && gray.abs_diff(pixel[2]) <= 3
                && pixel[3] == 255
        }));
    }

    #[test]
    fn converts_synthetic_idr_and_checks_frame_type() {
        let mut avcc = Vec::new();
        let Ok(sets) = convert_annex_b(BLACK_IDR, Codec::H264, true, &mut avcc) else {
            panic!("valid Annex B fixture was rejected");
        };
        assert_eq!(sets.sps, Some(&BLACK_IDR[4..27]));
        assert_eq!(sets.pps, Some(&BLACK_IDR[31..35]));
        assert_eq!(&avcc[..4], &((BLACK_IDR.len() - 38) as u32).to_be_bytes());
        assert_eq!(&avcc[4..], &BLACK_IDR[38..]);
        assert!(matches!(
            convert_annex_b(BLACK_IDR, Codec::H264, false, &mut avcc),
            Err(DecodeError::BadFrame(_))
        ));
    }

    #[test]
    fn converts_synthetic_hevc_idr_with_vps() {
        let mut sample = Vec::new();
        let Ok(sets) = convert_annex_b(BLACK_HEVC_IDR, Codec::Hevc, true, &mut sample) else {
            panic!("valid HEVC fixture was rejected");
        };
        assert_eq!(sets.vps, Some(&BLACK_HEVC_IDR[4..28]));
        assert_eq!(sets.sps, Some(&BLACK_HEVC_IDR[32..73]));
        assert_eq!(sets.pps, Some(&BLACK_HEVC_IDR[77..83]));
        assert_eq!(
            &sample[..4],
            &((BLACK_HEVC_IDR.len() - 86) as u32).to_be_bytes()
        );
        assert_eq!(&sample[4..], &BLACK_HEVC_IDR[86..]);
    }

    #[test]
    fn reports_unsupported_sizes_without_hardware() {
        assert!(validate_size([4096, 2304]).is_ok());
        for size in [[4098, 128], [128, 4098], [4096, 2306], [127, 128]] {
            assert!(matches!(
                validate_size(size),
                Err(DecodeError::HardwareUnavailable)
            ));
        }
    }

    #[test]
    fn decodes_synthetic_idr_or_reports_unavailable_without_hardware() {
        assert_decode_or_unavailable(Codec::H264, BLACK_IDR);
        assert_decode_or_unavailable(Codec::Hevc, BLACK_HEVC_IDR);
    }

    fn assert_decode_or_unavailable(codec: Codec, fixture: &[u8]) {
        if !available(codec) {
            let mut decoder = Decoder::new(1, [128, 128], codec);
            assert!(matches!(
                decoder.push(fixture, true),
                Err(DecodeError::HardwareUnavailable)
            ));
            return;
        }
        let mut incorrect_size = Decoder::new(1, [144, 128], codec);
        assert!(matches!(
            incorrect_size.push(fixture, true),
            Err(DecodeError::BadFrame(_))
        ));

        let mut decoder = Decoder::new(1, [128, 128], codec);
        let Ok(Some(bgra)) = decoder.push(fixture, true) else {
            panic!("VideoToolbox did not return the synthetic IDR");
        };
        assert_eq!(bgra.len(), 128 * 128 * 4);
        assert!(bgra
            .chunks_exact(4)
            .all(|pixel| { pixel[..3].iter().all(|&channel| channel <= 2) && pixel[3] == 255 }));
    }
}
