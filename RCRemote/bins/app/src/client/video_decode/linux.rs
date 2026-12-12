use super::DecodeError;
pub(crate) use crate::linux_video::GpuFrame;
use crate::linux_video::{DmaDecode, HardwareDecoder, FORMAT_NV12};
use std::sync::{Arc, LazyLock};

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
    #[allow(dead_code, reason = "CPU-only entry point for probes and tests")]
    pub(super) fn push(
        &mut self,
        data: &[u8],
        key: bool,
    ) -> Result<Option<Arc<Vec<u8>>>, DecodeError> {
        match self.push_frame(data, key, 0)? {
            Some(Frame::Cpu(pixels)) => Ok(Some(pixels)),
            Some(Frame::Gpu(_)) => unreachable!("CPU-only decode returned a DMA-BUF"),
            None => Ok(None),
        }
    }

    pub(super) fn push_frame(
        &mut self,
        data: &[u8],
        _key: bool,
        formats: u8,
    ) -> Result<Option<Frame>, DecodeError> {
        validate_size(self.size)?;
        let decoder = self
            .inner
            .as_mut()
            .ok_or(DecodeError::HardwareUnavailable)?;
        let decoded = if formats & FORMAT_NV12 != 0 {
            decoder.decode_frame(data, &mut self.buffer, self.size)
        } else {
            self.buffer
                .resize((self.size[0] * self.size[1] * 4) as usize, 0);
            match decoder.decode(data, &mut self.buffer, self.size) {
                1 => DmaDecode::Bgra,
                0 => DmaDecode::Delayed,
                _ => DmaDecode::Failed,
            }
        };
        match decoded {
            DmaDecode::Bgra => {
                self.pending = 0;
                Ok(Some(Frame::Cpu(Arc::new(std::mem::take(&mut self.buffer)))))
            }
            DmaDecode::Surface(frame) => {
                self.pending = 0;
                self.buffer = Vec::new();
                Ok(Some(Frame::Gpu(Arc::new(frame))))
            }
            DmaDecode::Delayed if self.pending < 8 => {
                self.pending += 1;
                Ok(None)
            }
            _ => Err(DecodeError::HardwareUnavailable),
        }
    }
}
