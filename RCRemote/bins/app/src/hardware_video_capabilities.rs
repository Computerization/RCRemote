//! Windows Media Foundation hardware encoder discovery and verification.

extern "C" {
    fn rcr_mf_probe_hardware_encoders(hevc: *mut i32, av1: *mut i32);
    fn rcr_mf_verify_hardware_encoders(
        hevc: *mut i32,
        av1: *mut i32,
        hevc_decoder: *mut u32,
        av1_decoder: *mut u32,
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoundTrip {
    VerifiedHardwareDecode,
    VerifiedSoftwareDecode,
    EncoderNotFound,
    MediaFoundationUnavailable,
    Failed { hresult: i32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HardwareEncoderVerification {
    pub hevc: RoundTrip,
    pub av1: RoundTrip,
}

impl RoundTrip {
    fn from_native(hresult: i32, decoder: u32) -> Self {
        match (hresult, decoder) {
            (0, 1) => Self::VerifiedHardwareDecode,
            (0, 2) => Self::VerifiedSoftwareDecode,
            (1, _) => Self::EncoderNotFound,
            _ => Self::Failed { hresult },
        }
    }
}

/// Runs a synthetic NV12 encode/decode probe at 320×256 and 30 fps.
/// Call from a background MTA thread. Results apply only to the probe format.
pub fn verify_round_trip() -> HardwareEncoderVerification {
    if !crate::hardware_video::available() {
        return HardwareEncoderVerification {
            hevc: RoundTrip::MediaFoundationUnavailable,
            av1: RoundTrip::MediaFoundationUnavailable,
        };
    }
    let (mut hevc, mut av1) = (0, 0);
    let (mut hevc_decoder, mut av1_decoder) = (0, 0);
    unsafe {
        rcr_mf_verify_hardware_encoders(&mut hevc, &mut av1, &mut hevc_decoder, &mut av1_decoder);
    }
    HardwareEncoderVerification {
        hevc: RoundTrip::from_native(hevc, hevc_decoder),
        av1: RoundTrip::from_native(av1, av1_decoder),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderDiscovery {
    /// Media Foundation enumerated at least one registered hardware encoder.
    Enumerated,
    /// Enumeration completed without finding a matching hardware encoder.
    NotFound,
    MediaFoundationUnavailable,
    Failed { hresult: i32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HardwareEncoderCapabilities {
    pub hevc: EncoderDiscovery,
    pub av1: EncoderDiscovery,
}

impl EncoderDiscovery {
    fn from_hresult(hresult: i32) -> Self {
        match hresult {
            0 => Self::Enumerated,
            1 => Self::NotFound,
            _ => Self::Failed { hresult },
        }
    }
}

/// Enumerates the currently registered hardware encoders. Call from a worker
/// when presenting results in a UI. The result describes registration only.
/// It does not establish that a transform can encode a given format, size or
/// frame rate, or that RCRemote can stream the codec.
pub fn probe() -> HardwareEncoderCapabilities {
    if !crate::hardware_video::available() {
        return HardwareEncoderCapabilities {
            hevc: EncoderDiscovery::MediaFoundationUnavailable,
            av1: EncoderDiscovery::MediaFoundationUnavailable,
        };
    }
    let mut hevc = 0;
    let mut av1 = 0;
    unsafe { rcr_mf_probe_hardware_encoders(&mut hevc, &mut av1) };
    HardwareEncoderCapabilities {
        hevc: EncoderDiscovery::from_hresult(hevc),
        av1: EncoderDiscovery::from_hresult(av1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_requires_a_verified_decoder() {
        assert_eq!(RoundTrip::from_native(0, 1), RoundTrip::VerifiedHardwareDecode);
        assert_eq!(RoundTrip::from_native(0, 2), RoundTrip::VerifiedSoftwareDecode);
        assert_eq!(RoundTrip::from_native(0, 0), RoundTrip::Failed { hresult: 0 });
        assert_eq!(RoundTrip::from_native(1, 0), RoundTrip::EncoderNotFound);
        assert_eq!(RoundTrip::from_native(-1, 2), RoundTrip::Failed { hresult: -1 });
    }

    #[test]
    #[ignore = "requires a Windows Media Foundation hardware encoder"]
    fn native_hevc_av1_round_trip() {
        let discovery = probe();
        let started = std::time::Instant::now();
        let verified = verify_round_trip();
        println!("encoder registrations: {discovery:?}");
        println!(
            "320x256 NV12, 30 fps: {verified:?}, elapsed={:?}",
            started.elapsed()
        );
        assert!(
            [verified.hevc, verified.av1].iter().any(|value| matches!(
                value, RoundTrip::VerifiedHardwareDecode | RoundTrip::VerifiedSoftwareDecode
            )),
            "no codec completed a hardware encode and decode: {verified:?}",
        );
    }
}
