//! Decode either desktop updates or independently negotiated H.264 access units.

use rcremote::{assembler::FrameAssembler, codec, quic::video::Packet};
use std::{sync::Arc, time::Instant};

#[cfg(windows)]
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    time::Duration,
};

#[cfg(windows)]
const FRAME_TICK: i64 = 166_667;

#[cfg(windows)]
const READBACK_BUDGET: Duration = Duration::from_millis(250);
#[cfg(windows)]
const READBACK_MAX_BACKOFF: Duration = Duration::from_millis(8);

#[cfg(windows)]
extern "C" {
    fn rcr_mf_decoder_new(width: u32, height: u32) -> *mut c_void;
    fn rcr_mf_decoder_flush(decoder: *mut c_void) -> i32;
    fn rcr_mf_decoder_free(decoder: *mut c_void);
    fn rcr_mf_decoder_has_readback(decoder: *mut c_void) -> i32;
    fn rcr_mf_decoder_push_timed(
        decoder: *mut c_void,
        annex_b: *const u8,
        bytes: usize,
        input_pts: i64,
        bgra: *mut u8,
        bgra_len: usize,
        wait_ms: u32,
        output_pts: *mut i64,
    ) -> i32;
}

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
    handle: NonNull<c_void>,
    pixels: Vec<u8>,
    input: Option<(u32, i64)>,
    readback: Option<ReadbackWake>,
    recovery: Option<KeyframeRecovery>,
}

#[cfg(windows)]
struct ReadbackWake {
    at: Instant,
    expires: Instant,
    backoff: Duration,
}

#[cfg(windows)]
impl ReadbackWake {
    fn new(now: Instant) -> Self {
        Self {
            at: now,
            expires: now + READBACK_BUDGET,
            backoff: Duration::from_millis(1),
        }
    }
}

#[cfg(windows)]
enum KeyframeRecovery {
    Flush,
    FreshDecoder,
}

#[cfg(windows)]
impl H264Decoder {
    fn new(epoch: u32, size: [u32; 2]) -> Option<Self> {
        if !crate::hardware_video::available() {
            return None;
        }
        let handle = NonNull::new(unsafe { rcr_mf_decoder_new(size[0], size[1]) })?;
        Some(Self {
            epoch,
            size,
            handle,
            pixels: Vec::new(),
            input: None,
            readback: None,
            recovery: None,
        })
    }

    fn flush(&mut self) -> bool {
        self.input = None;
        self.readback = None;
        unsafe { rcr_mf_decoder_flush(self.handle.as_ptr()) != 0 }
    }

    fn push(&mut self, frame_id: u32, data: &[u8]) -> Result<(Decoded, Option<u32>), DecodeError> {
        let input_pts = self.input.map_or(0, |(prev, pts)| {
            pts + i64::from(frame_id.wrapping_sub(prev)) * FRAME_TICK
        });
        self.input = Some((frame_id, input_pts));
        self.read(Some(data))
    }

    fn read(&mut self, input: Option<&[u8]>) -> Result<(Decoded, Option<u32>), DecodeError> {
        let Some((frame_id, input_pts)) = self.input else {
            self.readback = None;
            return Ok((Decoded::Buffered, None));
        };
        let bytes = (self.size[0] * self.size[1] * 4) as usize;
        // Keep the allocation when the transform or the readback has no output.
        self.pixels
            .try_reserve_exact(bytes)
            .map_err(|_| DecodeError::HardwareUnavailable)?;
        let mut output_pts = -1;
        let (data, len) = input.map_or((ptr::null(), 0), |data| (data.as_ptr(), data.len()));
        // Native retains neither pointer. The allocation covers the exact
        // writable span, and a null input only checks already staged output.
        let status = unsafe {
            rcr_mf_decoder_push_timed(
                self.handle.as_ptr(),
                data,
                len,
                input_pts,
                self.pixels.as_mut_ptr(),
                bytes,
                0,
                &mut output_pts,
            )
        };
        match status {
            0 => {
                self.readback = None;
                Ok((Decoded::Buffered, None))
            }
            3 => {
                if input.is_none() || self.readback.is_none() {
                    let now = Instant::now();
                    let wake = self.readback.get_or_insert_with(|| ReadbackWake::new(now));
                    if now >= wake.expires {
                        // A slow copy can still finish on the next video input.
                        // Stop waking an idle receive loop for this batch.
                        self.readback = None;
                    } else {
                        wake.at = (now + wake.backoff).min(wake.expires);
                        wake.backoff = (wake.backoff * 2).min(READBACK_MAX_BACKOFF);
                    }
                }
                Ok((Decoded::Buffered, None))
            }
            1 if (0..=input_pts).contains(&output_pts) && output_pts % FRAME_TICK == 0 => {
                let more = unsafe { rcr_mf_decoder_has_readback(self.handle.as_ptr()) != 0 };
                self.readback = more.then(|| ReadbackWake::new(Instant::now()));
                let lag = ((input_pts - output_pts) / FRAME_TICK) as u32;
                let decoded_id = frame_id.wrapping_sub(lag);
                // Only a successful native readback initializes every byte.
                unsafe { self.pixels.set_len(bytes) };
                let pixels = std::mem::take(&mut self.pixels);
                Ok((Decoded::Frame(Arc::new(pixels)), Some(decoded_id)))
            }
            2 => {
                self.readback = None;
                self.recovery = Some(KeyframeRecovery::FreshDecoder);
                Ok((Decoded::HardwareNeedsKeyframe, None))
            }
            _ => Err(DecodeError::HardwareUnavailable),
        }
    }
}

#[cfg(windows)]
impl Drop for H264Decoder {
    fn drop(&mut self) {
        unsafe { rcr_mf_decoder_free(self.handle.as_ptr()) };
    }
}

#[derive(Default)]
pub(super) struct VideoDecoder {
    desktop: FrameAssembler,
    #[cfg(windows)]
    h264: Option<H264Decoder>,
    pub(super) last_packet: Option<u32>,
    /// Frame ID of the output returned by the most recent decode or readback.
    /// The MFT can return an earlier access unit than `last_packet`.
    pub(super) output_frame_id: Option<u32>,
}

impl VideoDecoder {
    /// Next idle wake for staged H.264 output. `None` means wait for input.
    pub(super) fn readback_wake_at(&self) -> Option<Instant> {
        #[cfg(windows)]
        if let Some(h264) = &self.h264 {
            if h264.recovery.is_none() {
                return h264.readback.as_ref().map(|wake| wake.at);
            }
        }
        None
    }

    /// Check a due readback once. A frame uses `output_frame_id` and leaves
    /// `last_packet` at the most recent input accepted by the receive loop.
    pub(super) fn poll_readback(&mut self, now: Instant) -> Result<Decoded, DecodeError> {
        self.output_frame_id = None;
        #[cfg(windows)]
        if self.readback_wake_at().is_some_and(|wake| now >= wake) {
            let result = self.h264.as_mut().unwrap().read(None);
            return self.finish_h264(result);
        }
        #[cfg(not(windows))]
        let _ = now;
        Ok(Decoded::Buffered)
    }

    pub(super) fn decode(&mut self, packet: &Packet) -> Result<Decoded, DecodeError> {
        self.output_frame_id = None;
        let begin = &packet.begin;
        let payload = packet.payload();
        if !begin.is_h264() {
            self.discard_h264();
        }
        if !codec::verify_frame(payload, begin.crc) {
            return Err(DecodeError::BadFrame("CRC mismatch".into()));
        }
        if begin.is_h264() {
            return self.decode_h264(packet);
        }
        match self.desktop.assemble(begin, &packet.tiles, payload) {
            Ok(Some(canvas)) => {
                self.last_packet = Some(begin.frame_id);
                self.output_frame_id = Some(begin.frame_id);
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
        if self
            .h264
            .as_ref()
            .is_some_and(|h264| h264.epoch != packet.epoch || h264.size != size)
        {
            self.h264 = None;
        }
        if let Some(h264) = &mut self.h264 {
            if !continuous {
                h264.recovery.get_or_insert(KeyframeRecovery::Flush);
            }
            if h264.recovery.is_some() && !begin.is_keyframe() {
                self.last_packet = Some(begin.frame_id);
                return Ok(Decoded::Buffered);
            }
            if matches!(h264.recovery.take(), Some(KeyframeRecovery::Flush)) && !h264.flush() {
                // Drop the old transform before opening a replacement on drivers
                // that limit the number of concurrent hardware decoders.
                self.h264 = None;
            }
        }
        if self.h264.is_none() {
            if !begin.is_keyframe() {
                return Ok(Decoded::NeedsKeyframe);
            }
            self.h264 =
                Some(H264Decoder::new(packet.epoch, size).ok_or(DecodeError::HardwareUnavailable)?);
            // Release a potentially large desktop canvas when changing codecs.
            self.desktop = FrameAssembler::new();
        }
        let result = self
            .h264
            .as_mut()
            .unwrap()
            .push(begin.frame_id, packet.payload());
        let output = self.finish_h264(result)?;
        self.last_packet = Some(begin.frame_id);
        Ok(output)
    }

    #[cfg(windows)]
    fn finish_h264(
        &mut self,
        result: Result<(Decoded, Option<u32>), DecodeError>,
    ) -> Result<Decoded, DecodeError> {
        let (output, output_frame_id) = match result {
            Ok(decoded) => decoded,
            Err(error) => {
                self.h264 = None;
                return Err(error);
            }
        };
        self.output_frame_id = output_frame_id;
        Ok(output)
    }

    #[cfg(not(windows))]
    fn decode_h264(&mut self, _: &Packet) -> Result<Decoded, DecodeError> {
        Err(DecodeError::HardwareUnavailable)
    }

    pub(super) fn discard_h264(&mut self) {
        #[cfg(windows)]
        if self.h264.take().is_some() {
            self.desktop.need_keyframe = true;
        }
    }

    pub(super) fn reset(&mut self) {
        self.desktop.need_keyframe = true;
        // The next IDR can flush the retained transform. A freshly created
        // software fallback already has no queued frames or references.
        #[cfg(windows)]
        if let Some(h264) = &mut self.h264 {
            h264.readback = None;
            h264.recovery.get_or_insert(KeyframeRecovery::Flush);
        }
    }
}
