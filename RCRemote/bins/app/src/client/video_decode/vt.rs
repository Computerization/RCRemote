use super::DecodeError;
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    sync::Arc,
};

extern "C" {
    fn rcr_vt_decoder_available(hevc: bool) -> bool;
    fn rcr_vt_decoder_new(
        width: u32,
        height: u32,
        hevc: bool,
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
        bgra: *mut u8,
        bgra_len: usize,
    ) -> i32;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Codec {
    H264,
    Hevc,
}

pub(super) fn available(codec: Codec) -> bool {
    unsafe { rcr_vt_decoder_available(codec == Codec::Hevc) }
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
    vps: Option<Vec<u8>>,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl Session {
    fn new(
        [width, height]: [u32; 2],
        codec: Codec,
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
    avcc: Vec<u8>,
    pixels: Vec<u8>,
}

impl Decoder {
    pub(super) fn new(epoch: u32, size: [u32; 2], codec: Codec) -> Self {
        Self {
            epoch,
            size,
            codec,
            session: None,
            avcc: Vec::new(),
            pixels: Vec::new(),
        }
    }

    pub(super) fn push(
        &mut self,
        annex_b: &[u8],
        keyframe: bool,
    ) -> Result<Option<Arc<Vec<u8>>>, DecodeError> {
        let sets = convert_annex_b(annex_b, self.codec, keyframe, &mut self.avcc)?;
        let needs_session = self.session.as_ref().is_none_or(|session| {
            sets.vps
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
            self.session = Some(Session::new(self.size, self.codec, sets.vps, sps, pps)?);
        }

        let handle = self.session.as_ref().unwrap().handle;
        let bytes = (self.size[0] * self.size[1] * 4) as usize;
        self.pixels
            .try_reserve_exact(bytes)
            .map_err(|_| DecodeError::HardwareUnavailable)?;
        let status = unsafe {
            rcr_vt_decoder_push(
                handle.as_ptr(),
                self.avcc.as_ptr(),
                self.avcc.len(),
                self.pixels.as_mut_ptr(),
                bytes,
            )
        };
        match status {
            0 => Ok(None),
            1 => {
                // Native initializes every output byte on success and returns synchronously.
                unsafe { self.pixels.set_len(bytes) };
                Ok(Some(Arc::new(std::mem::take(&mut self.pixels))))
            }
            2 => Err(bad_frame("VideoToolbox rejected the access unit")),
            _ => Err(DecodeError::HardwareUnavailable),
        }
    }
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
