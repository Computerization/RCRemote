//! 线协议定义
//!
//! 帧格式:
//! ```text
//! +--------+--------+--------+--------+
//! | magic  u32 (LE)              'RCR1'|
//! +--------+--------+--------+--------+
//! | version u16   | msg_type u16        |
//! +--------+--------+--------+--------+
//! | seq      u32                        |
//! +--------+--------+--------+--------+
//! | payload_len u32                     |
//! +--------+--------+--------+--------+
//! | payload ...                         |
//! +-------------------------------------+
//! ```
//! 16 字节定长头，之后是负载。

use crate::{MAX_PAYLOAD, MAGIC, PROTO_VERSION};

pub const HEADER_LEN: usize = 16;
pub const ALL_MONITORS: u8 = u8::MAX;

/// Optional FileQuery payload tagged with the sequence of the following FileRequest.
/// An empty FileQuery still requests the shared file list.
pub const DOWNLOAD_PROGRESS_QUERY: &[u8] = b"download-progress-v1";
pub const BULK_PING_FLAG: u32 = 1 << 31;

pub const CLIPBOARD_IMAGE_WIRE_MAX: usize = 8 * 1024 * 1024;
pub const CLIPBOARD_IMAGE_MAX_SIDE: u32 = 8192;
const CLIPBOARD_IMAGE_MAX_PIXELS: u32 = 4096 * 2160;

pub fn clipboard_rgba_len(width: u32, height: u32) -> Option<usize> {
    let pixels = width.checked_mul(height)?;
    (width <= CLIPBOARD_IMAGE_MAX_SIDE
        && height <= CLIPBOARD_IMAGE_MAX_SIDE
        && (1..=CLIPBOARD_IMAGE_MAX_PIXELS).contains(&pixels))
    .then_some(pixels as usize * 4)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum MsgType {
    Hello = 1,
    HelloAck = 2,
    Auth = 3,
    AuthResult = 4,
    Ping = 5,
    Pong = 6,
    Disconnect = 7,

    ScreenInfo = 10,
    FrameBegin = 11,
    FrameChunk = 12,
    FrameEnd = 13,
    FrameAck = 14,
    TileDesc = 17,
    RequestKeyFrame = 15,
    SetQuality = 16,

    MouseMove = 20,
    MouseButton = 21,
    MouseWheel = 22,
    KeyEvent = 23,
    ClipboardSync = 24,
    ClipboardRequest = 25,
    ClipboardMode = 26,
    ClipboardImageCapability = 27,
    ClipboardImage = 28,

    FileOffer = 30,
    FileAccept = 31,
    FileChunk = 32,
    FileDone = 33,
    FileCancel = 34,
    FileResult = 35,
    FileQuery = 36,
    FileList = 37,
    FileRequest = 38,
    /// Host to opted-in controller before FileOffer, using the FileRequest sequence.
    /// The payload is the cumulative bytes checksummed as one little-endian u64.
    FilePreparing = 39,

    Stat = 40,
    Error = 41,
    Chat = 42,
    MonitorList = 43,
    SelectMonitor = 44,
    AudioMode = 46,
    AudioData = 47,
    OpenDisplaySettings = 48,
    DisplaySettingsAvailable = 49,
    DisplayModes = 50,
    SetDisplayMode = 51,
    /// Controller requests tracking with [0] or [1]. The host echoes the request
    /// sequence and sends a DesktopCaret payload or an empty payload to clear it.
    ImeCaret = 52,
    /// [1] advertises or requests H.264. [0] selects or reports desktop mode.
    VideoCodec = 53,
    /// Host to controller. [0] pauses the picture, [1] resumes it with a fresh baseline.
    DesktopAvailable = 54,
    /// Check the clipboard revision on the bulk stream before replaying a tap.
    PreparePaste = 55,
    /// Advisory hint during a desktop pause. [1] means a UAC prompt may be present.
    /// [0] clears the hint. This does not grant input access.
    DesktopPauseHint = 56,
    /// Start a batch of files for the clipboard, after both ends negotiate support.
    ClipboardFiles = 57,
    /// Empty host announcement or controller request. Host replies with a list.
    WindowList = 58,
    /// Controller selects a catalog entry, or zero to return to the desktop.
    SelectWindow = 59,
    /// The scope of the following ScreenInfo epoch, or a window capture failure.
    WindowSurface = 60,
    /// A regular input message bound to a particular window surface epoch.
    WindowInput = 61,
    /// Requested visible bounds in physical pixels for the specified window epoch.
    WindowResize = 62,
    /// Negotiates the auxiliary window stream and opens or closes catalog entries.
    WindowWorkspace = 63,
    /// A complete image for one auxiliary window, carried on the workspace stream.
    WindowPicture = 64,
    /// Focus a scoped window by its current epoch.
    WindowFocus = 65,
    /// Controller subscribes to a window epoch (u32 LE), or cancels with an
    /// empty payload. Host echoes the subscription sequence with a cursor shape.
    WindowCursor = 66,
    /// Authenticated host has started (1) or cancelled (0) an update handoff.
    HostUpdating = 67,
}

pub const VIDEO_CODEC_DESKTOP: u8 = 0;
pub const VIDEO_CODEC_H264: u8 = 1;
/// Explicit, direct-only uncompressed BGRA tiles. Never selected automatically.
pub const VIDEO_CODEC_RAW: u8 = 2;
pub const VIDEO_CODEC_HEVC: u8 = 3;
pub const VIDEO_CODEC_LOSSLESS: u8 = 4;
pub const VIDEO_CODEC_AV1: u8 = 5;
/// H.264 High 4:4:4 Predictive, negotiated independently from 4:2:0 H.264.
pub const VIDEO_CODEC_H264_444: u8 = 6;
/// AVC444v2 main/auxiliary H.264 4:2:0 components in an RCRemote envelope.
pub const VIDEO_CODEC_AVC444: u8 = 7;

/// Tag for a two-byte VideoCodec message carrying the controller's decoder mask.
pub const VIDEO_DECODER_CAPABILITIES: u8 = 0;
/// Host extension announcement [tag, 0], or confirmation [tag, codec, epoch (u32 LE)].
/// A confirmation echoes the controller's selection sequence in the frame header.
pub const VIDEO_CODEC_EPOCH: u8 = 1;
pub const VIDEO_DECODER_MASK: u8 =
    (1 << VIDEO_CODEC_H264) | (1 << VIDEO_CODEC_HEVC) | (1 << VIDEO_CODEC_AV1)
        | (1 << VIDEO_CODEC_H264_444) | (1 << VIDEO_CODEC_AVC444);

impl MsgType {
    pub fn from_u16(v: u16) -> Option<MsgType> {
        use MsgType::*;
        Some(match v {
            1 => Hello,
            2 => HelloAck,
            3 => Auth,
            4 => AuthResult,
            5 => Ping,
            6 => Pong,
            7 => Disconnect,
            10 => ScreenInfo,
            11 => FrameBegin,
            12 => FrameChunk,
            13 => FrameEnd,
            14 => FrameAck,
            17 => TileDesc,
            15 => RequestKeyFrame,
            16 => SetQuality,
            20 => MouseMove,
            21 => MouseButton,
            22 => MouseWheel,
            23 => KeyEvent,
            24 => ClipboardSync,
            25 => ClipboardRequest,
            26 => ClipboardMode,
            27 => ClipboardImageCapability,
            28 => ClipboardImage,
            30 => FileOffer,
            31 => FileAccept,
            32 => FileChunk,
            33 => FileDone,
            34 => FileCancel,
            35 => FileResult,
            36 => FileQuery,
            37 => FileList,
            38 => FileRequest,
            39 => FilePreparing,
            40 => Stat,
            41 => Error,
            42 => Chat,
            43 => MonitorList,
            44 => SelectMonitor,
            46 => AudioMode,
            47 => AudioData,
            48 => OpenDisplaySettings,
            49 => DisplaySettingsAvailable,
            50 => DisplayModes,
            51 => SetDisplayMode,
            52 => ImeCaret,
            53 => VideoCodec,
            54 => DesktopAvailable,
            55 => PreparePaste,
            56 => DesktopPauseHint,
            57 => ClipboardFiles,
            58 => WindowList,
            59 => SelectWindow,
            60 => WindowSurface,
            61 => WindowInput,
            62 => WindowResize,
            63 => WindowWorkspace,
            64 => WindowPicture,
            65 => WindowFocus,
            66 => WindowCursor,
            67 => HostUpdating,
            _ => return None,
        })
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WindowCursor {
    #[default]
    Arrow = 0,
    Text = 1,
    Hand = 2,
    Crosshair = 3,
    ResizeHorizontal = 4,
    ResizeVertical = 5,
    ResizeNwSe = 6,
    ResizeNeSw = 7,
    Move = 8,
    Wait = 9,
    Progress = 10,
    NotAllowed = 11,
    Help = 12,
}

impl WindowCursor {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        Some(match payload {
            [0] => Self::Arrow,
            [1] => Self::Text,
            [2] => Self::Hand,
            [3] => Self::Crosshair,
            [4] => Self::ResizeHorizontal,
            [5] => Self::ResizeVertical,
            [6] => Self::ResizeNwSe,
            [7] => Self::ResizeNeSw,
            [8] => Self::Move,
            [9] => Self::Wait,
            [10] => Self::Progress,
            [11] => Self::NotAllowed,
            [12] => Self::Help,
            _ => return None,
        })
    }
}

/// Text caret bounds in physical virtual-desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopCaret {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl DesktopCaret {
    pub fn encode(self) -> Vec<u8> {
        let mut w = Writer::new();
        w.i32(self.left).i32(self.top).i32(self.right).i32(self.bottom);
        w.finish()
    }

    pub fn decode(payload: &[u8]) -> Result<Option<Self>, String> {
        if payload.is_empty() {
            return Ok(None);
        }
        let mut r = Reader::new(payload);
        let caret = Self {
            left: r.i32()?,
            top: r.i32()?,
            right: r.i32()?,
            bottom: r.i32()?,
        };
        if r.remaining() != 0 || caret.right < caret.left || caret.bottom <= caret.top {
            return Err("invalid desktop caret bounds".into());
        }
        Ok(Some(caret))
    }
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub msg_type: u16,
    pub seq: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn uses_bulk_stream(&self) -> bool {
        use MsgType::*;
        match MsgType::from_u16(self.msg_type) {
            Some(Ping | Pong) => self.seq & BULK_PING_FLAG != 0,
            Some(ClipboardSync | ClipboardRequest | ClipboardMode | ClipboardImageCapability
                | ClipboardImage | ClipboardFiles | PreparePaste | FileOffer | FileAccept | FileChunk | FileDone
                | FileCancel | FileResult | FileQuery | FileList | FileRequest | FilePreparing) => true,
            _ => false,
        }
    }
    pub fn new(msg_type: MsgType, seq: u32, payload: Vec<u8>) -> Self {
        Frame { msg_type: msg_type as u16, seq, payload }
    }

    /// 序列化为字节流（含头）
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.reserve(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.extend_from_slice(&PROTO_VERSION.to_le_bytes());
        out.extend_from_slice(&self.msg_type.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
    }

    pub fn encoded_len(&self) -> usize {
        HEADER_LEN + self.payload.len()
    }
}

/// 从缓冲区解析一帧；返回 (帧, 消耗字节)，数据不足返回 None
pub fn decode(buf: &[u8]) -> Result<Option<(Frame, usize)>, String> {
    if buf.len() < HEADER_LEN {
        return Ok(None);
    }
    let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if magic != MAGIC {
        return Err(format!("bad magic 0x{magic:08x}"));
    }
    let version = u16::from_le_bytes([buf[4], buf[5]]);
    if version != PROTO_VERSION {
        return Err(format!("protocol mismatch: peer={version} local={PROTO_VERSION}"));
    }
    let msg_type = u16::from_le_bytes([buf[6], buf[7]]);
    let seq = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let plen = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;
    if plen > MAX_PAYLOAD {
        return Err(format!("payload too large: {plen}"));
    }
    let total = HEADER_LEN + plen;
    if buf.len() < total {
        return Ok(None);
    }
    Ok(Some((
        Frame { msg_type, seq, payload: buf[HEADER_LEN..total].to_vec() },
        total,
    )))
}

// ------------------------- 负载编解码辅助 -------------------------

pub struct Writer {
    pub buf: Vec<u8>,
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

impl Writer {
    pub fn new() -> Self {
        Writer { buf: Vec::with_capacity(256) }
    }
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i16(&mut self, v: i16) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn f32(&mut self, v: f32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(v);
        self
    }
    /// 长字符串：u32 长度 + UTF-8
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self
    }
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    pub fn u8(&mut self) -> Result<u8, String> {
        if self.remaining() < 1 {
            return Err("eof u8".into());
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }
    pub fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    pub fn i16(&mut self) -> Result<i16, String> {
        Ok(self.u16()? as i16)
    }
    pub fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub fn i32(&mut self) -> Result<i32, String> {
        Ok(self.u32()? as i32)
    }
    pub fn u64(&mut self) -> Result<u64, String> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }
    pub fn f32(&mut self) -> Result<f32, String> {
        Ok(f32::from_bits(self.u32()?))
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.remaining() < n {
            return Err(format!("eof: need {n} have {}", self.remaining()));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    pub fn str(&mut self) -> Result<String, String> {
        let n = self.u32()? as usize;
        if n > self.remaining() {
            return Err("eof str".into());
        }
        let b = self.take(n)?;
        Ok(String::from_utf8_lossy(b).into_owned())
    }
    pub fn rest(&mut self) -> &'a [u8] {
        let s = &self.buf[self.pos..];
        self.pos = self.buf.len();
        s
    }
}
