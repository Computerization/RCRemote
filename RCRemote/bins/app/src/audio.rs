//! WASAPI output loopback and stereo playback.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;
use windows::core::{Result, GUID};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;

const SHARE_BUFFER: i64 = 800_000;
const CHANNELS: usize = 2;
const FRAME_BYTES: usize = CHANNELS * 2;
const MAX_AUDIO_BYTES: usize = 128 * 1024;
const PCM: u16 = 1;
const FLOAT: u16 = 3;
const EXTENSIBLE: u16 = 0xfffe;
const PERIOD: Duration = Duration::from_millis(5);

struct Com;

impl Com {
    fn init() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

fn default_output() -> Result<IAudioClient> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)?
            .Activate(CLSCTX_ALL, None)
    }
}

struct Stream(IAudioClient);

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Stop();
        }
    }
}

#[derive(Clone, Copy)]
enum Sample {
    Pcm16,
    Pcm24,
    Pcm32,
    Float,
}

impl Sample {
    fn width(self) -> usize {
        match self {
            Self::Pcm16 => 2,
            Self::Pcm24 => 3,
            Self::Pcm32 | Self::Float => 4,
        }
    }

    fn read(self, data: &[u8]) -> i16 {
        match self {
            Self::Pcm16 => i16::from_le_bytes([data[0], data[1]]),
            Self::Pcm24 => i16::from_le_bytes([data[1], data[2]]),
            Self::Pcm32 => i16::from_le_bytes([data[2], data[3]]),
            Self::Float => {
                let sample = f32::from_le_bytes(data[..4].try_into().unwrap());
                (sample * 32768.0).round() as i16
            }
        }
    }
}

struct Mix {
    sample: Sample,
    rate: u32,
    channels: usize,
}

impl Mix {
    unsafe fn read(format: *const WAVEFORMATEX) -> Option<Self> {
        let format = format.as_ref()?;
        let tag = match format.wFormatTag {
            EXTENSIBLE if format.cbSize >= 22 => {
                let subtype =
                    (*(std::ptr::from_ref(format).cast::<WAVEFORMATEXTENSIBLE>())).SubFormat;
                const PCM_SUBTYPE: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
                const FLOAT_SUBTYPE: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
                if subtype == PCM_SUBTYPE {
                    PCM
                } else if subtype == FLOAT_SUBTYPE {
                    FLOAT
                } else {
                    return None;
                }
            }
            tag => tag,
        };
        let sample = match (tag, format.wBitsPerSample) {
            (PCM, 16) => Sample::Pcm16,
            (PCM, 24) => Sample::Pcm24,
            (PCM, 32) => Sample::Pcm32,
            (FLOAT, 32) => Sample::Float,
            _ => return None,
        };
        let channels = usize::from(format.nChannels);
        let rate = format.nSamplesPerSec;
        (valid_rate(rate)
            && channels > 0
            && usize::from(format.nBlockAlign) == channels * sample.width())
        .then_some(Self {
            sample,
            rate,
            channels,
        })
    }

    fn pack(&self, raw: &[u8]) -> Vec<u8> {
        let width = self.sample.width();
        let mut packet = Vec::with_capacity(4 + raw.len() / (width * self.channels) * FRAME_BYTES);
        packet.extend_from_slice(&self.rate.to_le_bytes());
        for frame in raw.chunks_exact(width * self.channels) {
            let left = self.sample.read(frame);
            let right = if self.channels == 1 {
                left
            } else {
                self.sample.read(&frame[width..])
            };
            packet.extend_from_slice(&left.to_le_bytes());
            packet.extend_from_slice(&right.to_le_bytes());
        }
        packet
    }
}

fn valid_rate(rate: u32) -> bool {
    (8_000..=192_000).contains(&rate)
}

pub fn capture(
    alive: &AtomicBool,
    mut send: impl FnMut(Vec<u8>),
) -> std::result::Result<(), String> {
    unsafe {
        let _com = Com::init().map_err(|e| e.to_string())?;
        let client = default_output().map_err(|e| e.to_string())?;
        let format = client.GetMixFormat().map_err(|e| e.to_string())?;
        let mix = Mix::read(format);
        let initialized = mix.as_ref().map(|_| {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                SHARE_BUFFER,
                0,
                format,
                None,
            )
        });
        CoTaskMemFree(Some(format.cast()));
        let mix = mix.ok_or("不支持被控端的音频输出格式")?;
        initialized.unwrap().map_err(|e| e.to_string())?;
        let capture: IAudioCaptureClient = client.GetService().map_err(|e| e.to_string())?;
        client.Start().map_err(|e| e.to_string())?;
        let _stream = Stream(client);
        while alive.load(Ordering::Acquire) {
            while alive.load(Ordering::Relaxed)
                && capture.GetNextPacketSize().map_err(|e| e.to_string())? != 0
            {
                let mut raw = std::ptr::null_mut();
                let mut frames = 0;
                let mut flags = 0;
                capture
                    .GetBuffer(&mut raw, &mut frames, &mut flags, None, None)
                    .map_err(|e| e.to_string())?;
                let packet = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0
                    && !raw.is_null()
                    && frames != 0
                    && frames as usize * FRAME_BYTES <= MAX_AUDIO_BYTES
                {
                    let len = frames as usize * mix.channels * mix.sample.width();
                    Some(mix.pack(std::slice::from_raw_parts(raw, len)))
                } else {
                    None
                };
                capture.ReleaseBuffer(frames).map_err(|e| e.to_string())?;
                if let Some(packet) = packet {
                    send(packet);
                }
            }
            std::thread::sleep(PERIOD);
        }
        Ok(())
    }
}

fn decode(packet: &[u8]) -> Option<(u32, &[u8])> {
    let (header, pcm) = packet.split_at_checked(4)?;
    let rate = u32::from_le_bytes(header.try_into().ok()?);
    (valid_rate(rate)
        && !pcm.is_empty()
        && pcm.len() <= MAX_AUDIO_BYTES
        && pcm.len() % FRAME_BYTES == 0)
        .then_some((rate, pcm))
}

struct Render {
    stream: Stream,
    render: IAudioRenderClient,
    frames: u32,
    rate: u32,
}

impl Render {
    unsafe fn start(rate: u32) -> Result<Self> {
        let client = default_output()?;
        let format = WAVEFORMATEX {
            wFormatTag: PCM,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * FRAME_BYTES as u32,
            nBlockAlign: FRAME_BYTES as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                | AUDCLNT_STREAMFLAGS_NOPERSIST,
            SHARE_BUFFER,
            0,
            &format,
            None,
        )?;
        let frames = client.GetBufferSize()?;
        let render = client.GetService()?;
        client.Start()?;
        Ok(Self {
            stream: Stream(client),
            render,
            frames,
            rate,
        })
    }

    unsafe fn write(&self, pcm: &[u8]) -> Result<()> {
        let available = self
            .frames
            .saturating_sub(self.stream.0.GetCurrentPadding()?);
        let count = (pcm.len() / FRAME_BYTES) as u32;
        if count <= available {
            let dest = self.render.GetBuffer(count)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), dest, pcm.len());
            self.render.ReleaseBuffer(count, 0)?;
        }
        Ok(())
    }
}

pub fn play(alive: &AtomicBool, receiver: Receiver<Vec<u8>>) -> std::result::Result<(), String> {
    let _com = Com::init().map_err(|e| e.to_string())?;
    let mut render: Option<Render> = None;
    while alive.load(Ordering::Acquire) {
        let packet = match receiver.recv_timeout(Duration::from_millis(40)) {
            Ok(packet) => packet,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if let Some((rate, pcm)) = decode(&packet) {
            unsafe {
                if render.as_ref().is_none_or(|render| render.rate != rate) {
                    render = Some(Render::start(rate).map_err(|e| e.to_string())?);
                }
                render
                    .as_ref()
                    .unwrap()
                    .write(pcm)
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_converts_mono_float_and_validates_stereo_frames() {
        let mix = Mix {
            sample: Sample::Float,
            rate: 48_000,
            channels: 1,
        };
        let raw: Vec<_> = [0.5_f32, -0.5, 2.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let packet = mix.pack(&raw);
        let (rate, stereo) = decode(&packet).unwrap();
        assert_eq!(rate, 48_000);
        let expected: Vec<_> = [16384_i16, 16384, -16384, -16384, 32767, 32767]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        assert_eq!(stereo, expected);
        assert!(decode(&packet[..packet.len() - 1]).is_none());
    }
}
