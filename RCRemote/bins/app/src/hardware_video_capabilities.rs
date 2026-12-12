//! Windows Media Foundation hardware encoder discovery for diagnostics.

extern "C" {
    fn rcr_mf_probe_hardware_encoders(hevc: *mut i32, av1: *mut i32);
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
