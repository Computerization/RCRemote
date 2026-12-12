use super::DecodeError;
use crate::linux_video::HardwareDecoder;
use std::sync::{Arc, LazyLock};
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Codec {
    H264,
    Hevc,
    Av1,
}
pub(super) fn available(codec: Codec) -> bool {
    static H264: LazyLock<bool> = LazyLock::new(|| HardwareDecoder::available(false));
    static HEVC: LazyLock<bool> = LazyLock::new(|| HardwareDecoder::available(true));
    match codec {
        Codec::H264 => *H264,
        Codec::Hevc => *HEVC,
        Codec::Av1 => av1_decode_available(),
    }
}
pub(super) fn av1_decode_available() -> bool {
    static AV1: LazyLock<bool> = LazyLock::new(crate::linux_video::av1_decode_available);
    *AV1
}
pub(super) fn validate_size([w, h]: [u32; 2]) -> Result<(), DecodeError> {
    if (16..=4096).contains(&w)
        && (16..=4096).contains(&h)
        && (w | h) & 1 == 0
        && w * h <= 4096 * 2304
    {
        Ok(())
    } else {
        Err(DecodeError::HardwareUnavailable)
    }
}
pub(super) struct Decoder {
    pub(super) epoch: u32,
    pub(super) size: [u32; 2],
    pub(super) codec: Codec,
    inner: Option<HardwareDecoder>,
    pending: u8,
    buffer: Vec<u8>,
}
impl Decoder {
    pub(super) fn new(epoch: u32, size: [u32; 2], codec: Codec) -> Self {
        Self {
            epoch,
            size,
            codec,
            inner: match codec {
                Codec::H264 => HardwareDecoder::new(false),
                Codec::Hevc => HardwareDecoder::new(true),
                Codec::Av1 => HardwareDecoder::new_av1(),
            },
            pending: 0,
            buffer: Vec::new(),
        }
    }
    pub(super) fn push(
        &mut self,
        data: &[u8],
        _key: bool,
    ) -> Result<Option<Arc<Vec<u8>>>, DecodeError> {
        let decoder = self
            .inner
            .as_mut()
            .ok_or(DecodeError::HardwareUnavailable)?;
        self.buffer
            .resize((self.size[0] * self.size[1] * 4) as usize, 0);
        match decoder.decode(data, &mut self.buffer, self.size) {
            1 => {
                self.pending = 0;
                Ok(Some(Arc::new(std::mem::take(&mut self.buffer))))
            }
            0 if self.pending < 8 => {
                self.pending += 1;
                Ok(None)
            }
            _ => Err(DecodeError::HardwareUnavailable),
        }
    }
}
