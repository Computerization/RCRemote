//! Decode either desktop updates or independently negotiated H.264 access units.

use rcremote::{assembler::FrameAssembler, codec, quic::video::Packet};
use std::sync::Arc;

pub(super) enum Decoded {
    Frame(Arc<Vec<u8>>),
    Buffered,
    NeedsKeyframe,
    HardwareNeedsKeyframe,
}

pub(super) enum DecodeError {
    BadFrame(String),
    HardwareUnavailable,
}

#[cfg(windows)]
struct H264Decoder {
    epoch: u32,
    size: [u32; 2],
    decoder: crate::hardware_video::Decoder,
    awaiting_keyframe: bool,
}

#[derive(Default)]
pub(super) struct VideoDecoder {
    desktop: FrameAssembler,
    #[cfg(windows)]
    h264: Option<H264Decoder>,
    pub(super) last_packet: Option<u32>,
}

impl VideoDecoder {
    pub(super) fn decode(&mut self, packet: &Packet) -> Result<Decoded, DecodeError> {
        let begin = &packet.begin;
        let payload = packet.payload();
        if !codec::verify_frame(payload, begin.crc) {
            return Err(DecodeError::BadFrame("CRC mismatch".into()));
        }
        if begin.is_h264() {
            return self.decode_h264(packet);
        }
        #[cfg(windows)]
        if self.h264.take().is_some() {
            self.desktop.need_keyframe = true;
        }
        match self.desktop.assemble(begin, &packet.tiles, payload) {
            Ok(Some(canvas)) => {
                self.last_packet = Some(begin.frame_id);
                Ok(Decoded::Frame(canvas))
            }
            Ok(None) => Ok(Decoded::NeedsKeyframe),
            Err(error) => Err(DecodeError::BadFrame(error)),
        }
    }

    #[cfg(windows)]
    fn decode_h264(&mut self, packet: &Packet) -> Result<Decoded, DecodeError> {
        let begin = &packet.begin;
        let width = u32::from(begin.width);
        let height = u32::from(begin.height);
        let size = [width, height];
        if !crate::hardware_video::supports_size(width, height)
            || begin.fmt != codec::FMT_BGRA
            || begin.stride != width * 4
            || !packet.tiles.is_empty()
        {
            return Err(DecodeError::BadFrame("Invalid H.264 frame header".into()));
        }
        let continuous = self
            .last_packet
            .is_some_and(|id| id.wrapping_add(1) == begin.frame_id);
        if self.h264.as_ref().is_some_and(|h264| {
            h264.epoch != packet.epoch
                || h264.size != size
                || (!continuous && !h264.awaiting_keyframe)
        }) {
            self.h264 = None;
        }
        if self.h264.is_none() {
            if !begin.is_keyframe() {
                return Ok(Decoded::NeedsKeyframe);
            }
            let decoder = crate::hardware_video::Decoder::new(width, height)
                .ok_or(DecodeError::HardwareUnavailable)?;
            self.h264 = Some(H264Decoder {
                epoch: packet.epoch,
                size,
                decoder,
                awaiting_keyframe: false,
            });
            // Release a potentially large desktop canvas when changing codecs.
            self.desktop = FrameAssembler::new();
        }
        let h264 = self.h264.as_mut().unwrap();
        if h264.awaiting_keyframe && !begin.is_keyframe() {
            self.last_packet = Some(begin.frame_id);
            return Ok(Decoded::Buffered);
        }
        h264.awaiting_keyframe = false;
        use crate::hardware_video::DecodeFailure;
        let output = match h264.decoder.push(packet.payload()) {
            Ok(Some(pixels)) => Decoded::Frame(Arc::new(pixels)),
            Ok(None) => Decoded::Buffered,
            Err(DecodeFailure::NeedsKeyframe) => {
                h264.awaiting_keyframe = true;
                Decoded::HardwareNeedsKeyframe
            }
            Err(DecodeFailure::Failed) => return Err(DecodeError::HardwareUnavailable),
        };
        self.last_packet = Some(begin.frame_id);
        Ok(output)
    }

    #[cfg(not(windows))]
    fn decode_h264(&mut self, _: &Packet) -> Result<Decoded, DecodeError> {
        Err(DecodeError::HardwareUnavailable)
    }

    pub(super) fn reset(&mut self) {
        self.desktop.need_keyframe = true;
        // A transport gap can request another IDR while the native fallback waits.
        #[cfg(windows)]
        if self
            .h264
            .as_ref()
            .is_some_and(|h264| !h264.awaiting_keyframe)
        {
            self.h264 = None;
        }
    }
}
