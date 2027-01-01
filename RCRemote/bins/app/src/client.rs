//! 主控的输入发送与接收解码独立运行，绘制只取最新的完整画布。

use crate::tr;

// Keep readable fallback messages for controllers predating transient notices.
pub(crate) const INPUT_ELEVATION_MISMATCH: &str = "鼠标指针下的窗口进程已提升权限，当前被控端 RCRemote 进程未提升。若安装窗口无响应，请在被控机本地确认窗口是否可操作，并检查 RCRemote 的运行权限。";
pub(crate) const INPUT_REJECTED: &str = "Windows 未接受输入。请检查窗口权限，必要时从被控端托盘以管理员身份重启 RCRemote。";
pub(crate) const CAPTURE_RECOVERY: &str = "桌面采集停滞，已临时切换到 GDI。";
pub(crate) const DECODE_RECOVERY: &str = "视频仍在到达，解码画面停滞，正在尝试恢复。";

#[cfg(windows)]
use crate::clip_files;
use crate::clip_sync::{
    send_scheduled_parts, ClipboardSync, ControllerClipboard, SystemClipboard, BOUND_PASTE_CAPABILITY, MAX_BOUND_TRANSFER, MULTIPART_CAPABILITY,
};
use crate::connection::build_endpoints;
pub use crate::connection::parse_target;
use crate::device::{self, Direction, SessionLease};
use crate::telemetry::{HostTimings, Timing};
use crate::transfer::{self, DOWNLOAD_FLAG};
use rcremote::codec;
use crate::transfer::DirectReceive as RecvState;
use rcremote::net::{Conn, ConnWriter};
use rcremote::proto::*;
use rcremote::quic::video;
use rcremote::session::DeviceId;
use rcremote::transport::ConnectAttempt;
use rcremote::util;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

mod caret;
pub(crate) mod frame_damage;
mod video_decode;
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn hardware_test_available(hevc: bool) -> bool {
    if hevc { video_decode::hevc_decode_available() } else { video_decode::h264_decode_available() }
}
mod video_mode;
mod window_cursor;

#[cfg(windows)]
pub(crate) fn probe_video_decoders() {
    for codec in [VIDEO_CODEC_AV1, VIDEO_CODEC_HEVC, VIDEO_CODEC_H264] {
        video_mode::local_decoder(codec);
    }
}
pub(crate) use video_mode::VideoMode;
mod bulk;
use frame_damage::{DamageHistory, FrameStamp};
use video_decode::{DecodeError, Decoded, FramePixels, VideoDecoder};

#[cfg(target_os = "macos")]
pub(crate) use video_decode::PlatformGpuFrame as MacGpuFrame;
#[cfg(target_os = "linux")]
pub(crate) use video_decode::PlatformGpuFrame as LinuxGpuFrame;

#[derive(Clone)]
pub struct FrameInfo {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) gpu_surface: Option<Arc<video_decode::PlatformGpuFrame>>,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Arc<Vec<u8>>,
    /// GPU frames own a completed BGRA texture and have empty CPU data.
    #[cfg(windows)]
    pub gpu_texture: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    pub monitor: u8,
    pub true_color: bool,
    pub hardware_video: bool,
    pub codec_label: &'static str,
    pub session: u64,
    pub epoch: u32,
    pub frame_id: u32,
    /// Assembler-validated damage relative to the previous frame. Empty for a full frame.
    pub tiles: Vec<codec::TileDesc>,
    pub(crate) damage: DamageHistory,
    pub ready_at: Instant,
}

impl FrameInfo {
    pub(crate) fn record_damage(&mut self, serial: u64) {
        let stamp = FrameStamp {
            serial,
            session: self.session,
            epoch: self.epoch,
            id: self.frame_id,
            size: [self.width, self.height],
            stride: self.stride,
            monitor: self.monitor,
            true_color: self.true_color,
            hardware_video: self.hardware_video,
        };
        self.damage.record(stamp, &self.tiles);
    }
}

pub type LatestFrame = Arc<Mutex<Option<Arc<FrameInfo>>>>;

#[cfg(windows)]
type VideoSink = Arc<dyn Fn(Option<&FrameInfo>) + Send + Sync>;

pub enum NetEvent {
    /// Verified peer identity for the following `Connected` event.
    DeviceIdentified(DeviceId),
    Connected(rcremote::transport::TransportKind, rcremote::peer::PeerInfo),
    Connecting(String),
    DisplayModes(crate::display::DisplayModes),
    WindowModeAvailable,
    WindowWorkspaceAvailable(bool),
    WindowWorkspaceRejected(u32),
    WindowPictures(crate::window_workspace::Latest),
    RemoteWindows(Vec<(u32, String)>),
    WindowSurface { request: u32, epoch: u32, title: String },
    HardwareVideoAvailable,
    HardwareVideoFallback,
    DesktopAvailable(bool),
    DesktopPauseHint(bool),
    HostUpdating(bool),
    /// The host is showing a Winlogon secure desktop through its bridge.
    /// 0 clears it; 1 UAC consent, 2 lock / sign-in screen, 3 other.
    SecureDesktop(u8),
    ConnectionFailed(String),
    ScreenInfo {
        w: u32,
        h: u32,
        monitor: u8,
        monitors: usize,
    },
    Frame(LatestFrame),
    Disconnected(String),
    Error(String),
    FileStatus {
        session: u64,
        message: String,
    },
    /// Signals that the current download status can be read from the handle.
    DownloadStatus {
        session: u64,
        id: u32,
    },
    SharedFiles {
        session: u64,
        files: Vec<(String, u64)>,
    },
    AudioFailed {
        session: u64,
        id: u32,
        message: &'static str,
    },
    Stat {
        fps: u32,
        kbps: u32,
        rtt: Option<u32>,
        quic_rtt_ms: u32,
        sample_codec: &'static str,
        sample_target: u32,
        discarded: u32,
        quic_read_us: Option<u64>,
        decode_us: Option<u64>,
    },
    ServerStat {
        fps: u32,
        kbps: u32,
        limited: bool,
        dropped: u64,
        bitrate_cap: Option<u32>,
        timings: HostTimings,
    },
}

struct Outgoing {
    kind: MsgType,
    seq: u32,
    input_epoch: u32,
    payload: Vec<u8>,
    queued: Instant,
    flushed: Option<SyncSender<()>>,
}

enum Command {
    Send(Outgoing),
    RefreshForPaste(ClipboardVersion),
    Clipboard(ClipboardWork, u64, SyncSender<()>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ClipboardVersion {
    local: u32,
    peer_epoch: u64,
}

enum ClipboardWork {
    Part(Frame),
    Prepare(u32),
    Paste(PasteStroke, u32),
}

#[derive(Clone, Copy)]
struct PasteStroke {
    input_epoch: u32,
    vk: u8,
    modifiers: u8,
}

struct PasteRequest {
    version: ClipboardVersion,
    stroke: PasteStroke,
}

const MAX_INPUT_BYPASSES: usize = 8;
const FILE_WINDOW_CHUNKS: usize = 8;
// Reserve the high bit for bulk acknowledgements, with separate file and image counters.
const BULK_PING: u32 = rcremote::proto::BULK_PING_FLAG;
const FILE_PING: u32 = 1 << 30;
const REGULAR_PING_MASK: u32 = BULK_PING - 1;
const PING_INTERVAL: Duration = Duration::from_secs(2);
const PING_LIFETIME: Duration = Duration::from_secs(12);

#[derive(Default)]
struct PingSamples {
    pending: VecDeque<(u32, Instant)>,
    last: Option<(Instant, u32)>,
}

impl PingSamples {
    fn sent(&mut self, seq: u32, now: Instant) {
        self.pending.retain(|&(_, sent)| now.duration_since(sent) < PING_LIFETIME);
        self.pending.push_back((seq, now));
    }

    fn pong(&mut self, seq: u32, now: Instant) {
        let Some(index) = self.pending.iter().position(|&(pending, _)| seq == pending) else {
            return;
        };
        let (_, sent) = self.pending.remove(index).unwrap();
        let elapsed = now.duration_since(sent);
        if elapsed < PING_LIFETIME && self.last.is_none_or(|(previous, _)| sent > previous) {
            self.last = Some((sent, elapsed.as_millis() as u32));
        }
    }

    fn latest(&self, now: Instant) -> Option<u32> {
        self.last.filter(|&(sent, _)| now.duration_since(sent) < PING_LIFETIME).map(|(_, ms)| ms)
    }
}

#[test]
fn overlaps_ping_samples_without_replacing_a_newer_measurement() {
    let start = Instant::now();
    let after = |ms| start + Duration::from_millis(ms);
    let mut samples = PingSamples::default();
    samples.sent(1, start);
    samples.sent(2, after(2_000));
    samples.pong(1, after(2_500));
    assert_eq!(samples.latest(after(2_500)), Some(2_500));
    samples.sent(3, after(4_000));
    samples.pong(3, after(4_010));
    samples.pong(2, after(4_500));
    assert_eq!(samples.latest(after(4_500)), Some(10));
    assert_eq!(samples.latest(after(16_000)), None);
}
const BULK_WRITE_TIMEOUT: Duration = Duration::from_secs(9);

fn next_bulk_ping(seq: u32) -> u32 {
    let counter_mask = FILE_PING - 1;
    (seq & !counter_mask) | (seq.wrapping_add(1) & counter_mask)
}

fn is_input(kind: MsgType) -> bool {
    matches!(
        kind,
        MsgType::MouseMove | MsgType::MouseButton | MsgType::MouseWheel | MsgType::KeyEvent
    )
}

fn input_frame(kind: MsgType, seq: u32, payload: Vec<u8>, epoch: u32) -> Frame {
    if epoch == 0 || !is_input(kind) {
        return Frame::new(kind, seq, payload);
    }
    let mut writer = Writer::new();
    writer.u16(kind as u16).u32(seq);
    let mut input = writer.finish();
    input.extend(payload);
    Frame::new(MsgType::WindowInput, epoch, input)
}

// Keep the newest pure movement between writes. Flush it immediately when
// another command arrives so clicks, drags, and wheel input stay in order.
const POINTER_WRITE_INTERVAL: Duration = Duration::from_micros(8_333);

fn is_only_mouse_move(queue: &VecDeque<Command>) -> bool {
    queue.len() == 1
        && matches!(
            queue.front(),
            Some(Command::Send(Outgoing { kind: MsgType::MouseMove, .. }))
        )
}

fn queue_message(queue: &mut VecDeque<Command>, message: Outgoing) -> bool {
    if let Some(Command::Send(last)) = queue.back_mut() {
        if message.kind == MsgType::MouseMove && last.kind == MsgType::MouseMove
            && message.input_epoch == last.input_epoch
        {
            *last = message;
            return true;
        }
    }
    queue.push_back(Command::Send(message));
    false
}

#[derive(Default)]
struct InputTiming {
    moves: u64,
    queue: Timing,
    write: Timing,
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) struct InputWriteSample {
    pub(crate) kind: MsgType,
    pub(crate) payload: Vec<u8>,
    pub(crate) queued: Instant,
    pub(crate) started: Instant,
    pub(crate) finished: Instant,
}

#[derive(Default)]
struct Outbox {
    queue: Mutex<VecDeque<Command>>,
    ready: Condvar,
    closed: AtomicBool,
    merged: AtomicU64,
    sent: Mutex<InputTiming>,
    #[cfg(all(test, target_os = "macos"))]
    input_writes: std::sync::OnceLock<Sender<InputWriteSample>>,
    clipboard_epoch: AtomicU64,
    input_epoch: AtomicU32,
    window_cursor: Mutex<window_cursor::State>,
    cached_image_transfer: AtomicU32,
    video_codec: Mutex<VideoCodecSelection>,
    modes: video_mode::Modes,
    video_codec_request: AtomicU32,
    peer_accepts_video_decoder_caps: AtomicBool,
    #[cfg(windows)]
    gpu_decode_enabled: AtomicBool,
    #[cfg(windows)]
    reset_picture: AtomicBool,
    #[cfg(windows)]
    picture_interaction: AtomicBool,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    gpu_surface_formats: std::sync::atomic::AtomicU8,
    #[cfg(windows)]
    video_sink: Mutex<Option<VideoSink>>,
    target_fps: AtomicU32,
    file_credit: FileCredit,
    clipboard_ping: Mutex<Option<(u32, SyncSender<()>)>>,
    clipboard_prepare: Mutex<Option<(u32, SyncSender<()>)>>,
    #[cfg(windows)]
    clipboard_files: AtomicBool,
    #[cfg(windows)]
    clipboard_files_enabled: AtomicBool,
    #[cfg(windows)]
    incoming_clipboard_files: Mutex<clip_files::Incoming>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum VideoCodecSelection {
    #[default]
    Desktop,
    Starting(Instant),
    H264(Instant),
    Fallback,
}

impl VideoCodecSelection {
    fn attempt(self) -> Option<Instant> {
        match self {
            Self::Starting(attempt) | Self::H264(attempt) => Some(attempt),
            Self::Desktop | Self::Fallback => None,
        }
    }

    fn attempt_at(self, received_at: Instant) -> Option<Instant> {
        self.attempt().filter(|started_at| received_at > *started_at)
    }
}

#[derive(Default)]
struct FileCredit {
    pending: Mutex<Option<u32>>,
    ready: Condvar,
}

impl FileCredit {
    fn wait(&self, stopped: impl Fn() -> bool) -> Result<(), ()> {
        let deadline = Instant::now() + BULK_WRITE_TIMEOUT;
        let mut pending = self.pending.lock().unwrap();
        loop {
            if stopped() {
                return Err(());
            }
            if pending.is_none() {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(());
            }
            // Check local cancellation even when the peer hasn't answered yet.
            let wait = left.min(Duration::from_millis(50));
            pending = self.ready.wait_timeout(pending, wait).unwrap().0;
        }
    }

    fn expect_pong(&self, seq: u32) {
        *self.pending.lock().unwrap() = Some(seq);
    }

    fn pong(&self, seq: u32) {
        let mut pending = self.pending.lock().unwrap();
        if *pending == Some(seq) {
            *pending = None;
            self.ready.notify_one();
        }
    }

    fn reset(&self) {
        *self.pending.lock().unwrap() = None;
        self.ready.notify_one();
    }
}

// Defer a complete paste tap. Real modifier releases and unrelated keys still
// go over the wire immediately, even while an image is being encoded or sent.
#[derive(Default)]
struct PasteKeys {
    armed: Option<ClipboardVersion>,
    modifiers: u8,
    intercepted: u8,
    held: u8,
}

const MODIFIERS: [u8; 5] = [0x10, 0x11, 0x12, 0x5b, 0x5c];

impl PasteKeys {
    fn intercept(&mut self, message: &Outgoing, request: impl FnOnce(PasteRequest)) -> bool {
        let (MsgType::KeyEvent, [0, vk, 0, down]) = (message.kind, message.payload.as_slice())
        else {
            return false;
        };
        let down = *down != 0;
        if let Some(index) = MODIFIERS.iter().position(|key| key == vk) {
            let bit = 1 << index;
            self.modifiers = if down {
                self.modifiers | bit
            } else {
                self.modifiers & !bit
            };
        }
        let bit = match vk {
            0x56 => 1,
            0x2d => 2,
            _ => return false,
        };
        if down {
            if let Some(version) = self.armed.take() {
                self.intercepted |= bit;
                request(PasteRequest {
                    version,
                    stroke: PasteStroke {
                        input_epoch: message.input_epoch,
                        vk: *vk,
                        modifiers: self.modifiers,
                    },
                });
                return true;
            }
            self.intercepted &= !bit;
            self.held |= bit;
        } else if self.intercepted & bit != 0 && self.held & bit == 0 {
            self.intercepted &= !bit;
            return true;
        } else {
            self.intercepted &= !bit;
            self.held &= !bit;
        }
        false
    }

    fn replay<E>(
        &self,
        stroke: PasteStroke,
        mut key: impl FnMut(u8, bool) -> Result<(), E>,
    ) -> Result<(), E> {
        let changed = self.modifiers ^ stroke.modifiers;
        for (index, vk) in MODIFIERS.iter().enumerate() {
            let bit = 1 << index;
            if changed & bit != 0 {
                key(*vk, stroke.modifiers & bit != 0)?;
            }
        }
        key(stroke.vk, true)?;
        let bit = if stroke.vk == 0x56 { 1 } else { 2 };
        if self.held & bit == 0 {
            key(stroke.vk, false)?;
        }
        for (index, vk) in MODIFIERS.iter().enumerate().rev() {
            let bit = 1 << index;
            if changed & bit != 0 {
                key(*vk, self.modifiers & bit != 0)?;
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
fn clipboard_file_batch(
    cached: &mut Option<(ClipboardVersion, u32)>,
    version: ClipboardVersion,
    paste: bool,
    send: impl FnOnce() -> Result<u32, String>,
    prepare: impl Fn(u32) -> Result<(), ()>,
) -> Result<u32, String> {
    if let Some((_, id)) = cached.filter(|(sent, _)| *sent == version) {
        if !paste || prepare(id).is_ok() {
            return Ok(id);
        }
    }
    // A staged file batch can still exist after Windows replaced the clipboard.
    // Re-send once for this explicit paste, then keep only the accepted batch.
    *cached = None;
    let id = send()?;
    if paste && prepare(id).is_err() {
        return Err(tr!("被控端无法确认文件剪贴板。", "The remote device could not confirm the file clipboard.").into());
    }
    *cached = Some((version, id));
    Ok(id)
}

fn clipboard_worker(
    out: &Outbox,
    session: u64,
    clipboard: &Mutex<ClipboardSync>,
    requests: mpsc::Receiver<PasteRequest>,
    events: &Sender<NetEvent>,
    bulk_stream: bool,
    #[cfg(windows)] transfers: &Transfers,
) {
    let mut sent_image: Option<ClipboardVersion> = None;
    let mut transfer = 0;
    #[cfg(windows)]
    let mut files_seen = SystemClipboard.paste_sequence();
    #[cfg(windows)]
    let mut file_sequence = None;
    #[cfg(windows)]
    let mut sent_files = None::<(ClipboardVersion, u32)>;
    let cancelled = |message: &str| emit(events, NetEvent::Error(tr!(format!("粘贴已取消：{message}"), format!("Paste cancelled  {message}"))));
    while !out.closed.load(Ordering::Acquire) {
        let request = match requests.recv_timeout(crate::clip_sync::POLL) {
            Ok(request) => Some(request),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let epoch = out.clipboard_epoch.load(Ordering::Acquire);
        if request
            .as_ref()
            .is_some_and(|r| r.version.peer_epoch != epoch)
        {
            cancelled(tr!("对端剪贴板或同步状态已更改。", "The remote clipboard or sync state changed."));
            continue;
        }
        let mut sync = clipboard.lock().unwrap();
        while request.is_some() && sync.awaiting_image_reply() {
            drop(sync);
            std::thread::sleep(Duration::from_millis(12));
            sync = clipboard.lock().unwrap();
        }
        drop(sync);
        #[cfg(windows)]
        if bulk_stream && out.clipboard_files_enabled.load(Ordering::Acquire) {
            let focus_epoch = CLIPBOARD_FOCUS.lock().unwrap().active_epoch(session);
            let mut observed = files_seen;
            let files = if let Some(request) = &request {
                let sequence = request.version.local;
                let Some(paths) = clip_files::paste_paths(sequence) else {
                    cancelled(tr!("无法读取快捷键按下时的剪贴板内容。", "Could not read the clipboard when the shortcut was pressed."));
                    continue;
                };
                paths.map(|paths| (sequence, paths))
            } else if focus_epoch.is_some() && out.clipboard_files.load(Ordering::Acquire) {
                clip_files::local_change(&mut observed)
            } else {
                None
            };
            if let Some((local, paths)) = files {
                if request.is_none() {
                    file_sequence = Some(local);
                }
                let Some((upload_id, replies)) = transfers.start_upload(out, clip_files::FLAG)
                else {
                    if request.is_some() {
                        cancelled(tr!(
                            "请等待当前文件传输完成。",
                            "Wait for the current file transfer to finish."
                        ));
                    }
                    // Leave an automatic copy pending while a manual transfer owns the slot.
                    continue;
                };
                if request.is_none() {
                    files_seen = observed;
                }
                let version = ClipboardVersion { local, peer_epoch: epoch };
                let still_active = || {
                    focus_epoch.is_some()
                        && CLIPBOARD_FOCUS.lock().unwrap().active_epoch(session) == focus_epoch
                };
                let validate = || {
                    if transfers.cancel.load(Ordering::Acquire) {
                        Err(tr!("文件传输已取消", "File transfer cancelled").into())
                    } else if !still_active() {
                        Err(tr!("活动会话已切换。", "The active session changed.").into())
                    } else if !out.clipboard_files.load(Ordering::Acquire) {
                        Err(tr!("请更新被控端以支持文件剪贴板。", "Update the remote device to sync clipboard files.").into())
                    } else if SystemClipboard.paste_sequence() != local
                        || out.clipboard_epoch.load(Ordering::Acquire) != epoch
                    {
                        Err(tr!("文件传输期间剪贴板已更改。", "The clipboard changed during transfer.").into())
                    } else {
                        Ok(())
                    }
                };
                let result = validate().and_then(|()| {
                    let send = || {
                        transfers.send_clipboard_files(out, upload_id, replies, paths, &validate)
                    };
                    clipboard_file_batch(&mut sent_files, version, request.is_some(), send, |id| {
                        out.write_clipboard(ClipboardWork::Prepare(id), epoch)
                    })
                }).and_then(|id| {
                    if let Some(request) = &request {
                        validate()?;
                        if out.write_clipboard(ClipboardWork::Paste(request.stroke, id), epoch).is_err() {
                            sent_files = None;
                            return Err(tr!("被控端无法确认文件剪贴板。", "The remote device could not confirm the file clipboard.").into());
                        }
                    }
                    Ok(())
                });
                transfers.replies.lock().unwrap().take();
                match result {
                    Ok(()) => {}
                    Err(error) if request.is_some() => cancelled(&error),
                    Err(message) => emit(events, NetEvent::FileStatus { session, message }),
                }
                continue;
            }
            files_seen = observed;
            // Explorer can also expose text for these files even when the batch failed.
            if request.is_none() {
                let local = SystemClipboard.paste_sequence();
                if file_sequence == Some(local)
                    || sent_files.is_some_and(|(version, _)| version.peer_epoch == epoch && version.local == local)
                {
                    continue;
                }
            }
        }
        let mut sync = clipboard.lock().unwrap();
        let bound = sync.can_bind_paste();
        if request.is_some() && !bound {
            cancelled(tr!("请先更新被控端，以便确认剪贴板写入结果。", "Upgrade the remote device to confirm clipboard writes."));
            continue;
        }
        let mut focus = *CLIPBOARD_FOCUS.lock().unwrap();
        let packet = if let Some(request) = &request {
            let reusable = sent_image
                .filter(|sent| {
                    sent.peer_epoch == epoch
                        && transfer != 0
                        && out.cached_image_transfer.load(Ordering::Acquire) == transfer
                })
                .map(|sent| sent.local);
            focus.prepare_paste(session, &mut sync, request.version.local, reusable)
        } else {
            Some(focus.poll(session, &mut sync))
        };
        let multipart = sync.multipart();
        drop(sync);
        let Some(packet) = packet else {
            if request.is_some() {
                cancelled(tr!("无法读取快捷键按下时的剪贴板内容。", "Could not read the clipboard when the shortcut was pressed."));
            }
            continue;
        };
        if packet.is_none() && request.is_none() {
            continue;
        }
        if !CLIPBOARD_FOCUS.lock().unwrap().confirm(session, focus) {
            if request.is_some() {
                cancelled(tr!("活动会话已切换。", "The active session changed."));
            }
            continue;
        }
        if let Some((kind, bytes)) = packet {
            sent_image = None;
            // The low two wire bits remain the single/first/more/last part code.
            transfer = if bound {
                transfer % MAX_BOUND_TRANSFER + 1
            } else {
                0
            };
            let sent = send_scheduled_parts(kind, bytes, multipart, |seq, part| {
                out.write_clipboard(
                    ClipboardWork::Part(Frame::new(kind, (transfer << 2) | seq, part)),
                    epoch,
                )
            });
            if sent.is_err() {
                if request.is_some() {
                    cancelled(tr!("传输期间对端剪贴板或连接状态已更改。", "The remote clipboard or connection changed during transfer."));
                }
                continue;
            }
            if kind == MsgType::ClipboardImage && bound {
                out.cached_image_transfer.store(transfer, Ordering::Release);
                sent_image = focus.forwarded_sequence().map(|local| ClipboardVersion {
                    local,
                    peer_epoch: epoch,
                });
            }
        }
        if let Some(request) = request {
            if bulk_stream && transfer != 0
                && out.write_clipboard(ClipboardWork::Prepare(transfer), epoch).is_err()
            {
                cancelled(tr!("被控端无法确认剪贴板内容。", "The remote device could not confirm the clipboard contents."));
                continue;
            }
            if out
                .write_clipboard(ClipboardWork::Paste(request.stroke, transfer), epoch)
                .is_err()
            {
                cancelled(tr!("传输期间对端剪贴板或连接状态已更改。", "The remote clipboard or connection changed during transfer."));
            }
        }
    }
}

impl Outbox {
    fn select_video_codec(&self, mode: u8) {
        let request = self.video_codec_request.load(Ordering::Relaxed).wrapping_add(1).max(1);
        self.video_codec_request.store(request, Ordering::Release);
        self.send_tagged(MsgType::VideoCodec, request, vec![mode]);
        // The host only requests a keyframe if the codec selection changes.
        self.send(MsgType::RequestKeyFrame, Vec::new());
    }

    // A decode failure belongs to one selection. The host's downgrade notice
    // carries no attempt ID and applies to the current selection.
    fn fallback_h264(
        &self,
        failed_attempt: Option<Instant>,
        request_keyframe: bool,
        events: &Sender<NetEvent>,
    ) -> bool {
        self.fallback_video(failed_attempt, None, request_keyframe, events, false)
    }

    fn fallback_video(
        &self,
        failed_attempt: Option<Instant>,
        host_request: Option<u32>,
        request_keyframe: bool,
        events: &Sender<NetEvent>,
        stalled: bool,
    ) -> bool {
        let mut selection = self.video_codec.lock().unwrap();
        if host_request.is_some_and(|id| id != self.video_codec_request.load(Ordering::Acquire)) {
            return false;
        }
        let Some(attempt) = selection.attempt() else { return false };
        if failed_attempt.is_some_and(|failed| failed != attempt) {
            return false;
        }
        let codec = self.modes.wire.load(Ordering::Acquire);
        let requested = *self.modes.requested.lock().unwrap();
        if requested == VideoMode::Auto || codec != VIDEO_CODEC_H264 {
            self.modes.mark_failed(codec);
        }
        *selection = VideoCodecSelection::Fallback;
        self.modes.wire.store(VIDEO_CODEC_DESKTOP, Ordering::Release);
        if requested == VideoMode::Auto {
            self.choose_with_selection(VideoMode::Auto, &mut selection);
        } else if stalled && codec != VIDEO_CODEC_H264 {
            *self.modes.requested.lock().unwrap() = VideoMode::Desktop;
            self.choose_with_selection(VideoMode::H264, &mut selection);
        } else if codec == VIDEO_CODEC_H264 {
            self.modes.fallback();
        } else {
            *self.modes.requested.lock().unwrap() = VideoMode::Desktop;
        }
        let source = if stalled { "stalled" } else if failed_attempt.is_some() { "decoder" } else { "host" };
        crate::telemetry::codec::fallback(
            codec, self.modes.wire.load(Ordering::Acquire), failed_attempt.is_some(), attempt.elapsed(),
        );
        rcremote::warn2!("video_fallback source={source} codec={codec} elapsed_ms={} next={}",
            attempt.elapsed().as_millis(), self.modes.wire.load(Ordering::Acquire));
        if self.modes.wire.load(Ordering::Acquire) == VIDEO_CODEC_DESKTOP {
            if failed_attempt.is_some() {
                self.select_video_codec(VIDEO_CODEC_DESKTOP);
            } else if request_keyframe {
                self.send(MsgType::RequestKeyFrame, Vec::new());
            }
        }
        drop(selection);
        emit(events, NetEvent::HardwareVideoFallback);
        true
    }

    fn submit_h264(
        &self,
        attempt: Instant,
        presentation: &mut Presentation,
        frame: FrameInfo,
        events: &Sender<NetEvent>,
        wake: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Option<bool> {
        let mut selection = self.video_codec.lock().unwrap();
        if selection.attempt() != Some(attempt) {
            return None;
        }
        #[cfg(windows)]
        if frame.gpu_texture.is_some() && !self.gpu_decode_enabled.load(Ordering::Acquire) {
            return None;
        }
        *selection = VideoCodecSelection::H264(attempt);
        self.modes.active.store(self.modes.wire.load(Ordering::Acquire), Ordering::Release);
        let (replaced, _frame) = presentation.submit(frame, events, wake);
        drop(selection);
        #[cfg(windows)]
        presentation.notify_sink(self, &_frame);
        Some(replaced)
    }

    #[cfg(windows)]
    fn notify_video_sink(&self, frame: Option<&FrameInfo>) {
        let sink = self.video_sink.lock().unwrap().clone();
        if let Some(sink) = sink {
            sink(frame);
        }
    }

    fn send(&self, kind: MsgType, payload: Vec<u8>) {
        self.send_tagged(kind, 0, payload);
    }

    fn send_tagged(&self, kind: MsgType, seq: u32, payload: Vec<u8>) {
        self.enqueue(kind, seq, payload, None);
    }

    fn enqueue(&self, kind: MsgType, seq: u32, payload: Vec<u8>, flushed: Option<SyncSender<()>>) {
        self.enqueue_scoped(kind, seq, payload, flushed, None);
    }

    fn enqueue_scoped(&self, kind: MsgType, seq: u32, payload: Vec<u8>, flushed: Option<SyncSender<()>>, pointer_scope: Option<u32>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut queue = self.queue.lock().unwrap();
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        let queued = Instant::now();
        let input_epoch = pointer_scope.unwrap_or_else(|| self.input_epoch.load(Ordering::Acquire));
        if is_input(kind) && input_epoch == u32::MAX {
            return;
        }
        if queue_message(
            &mut queue,
            Outgoing {
                kind,
                seq,
                input_epoch,
                payload,
                queued,
                flushed,
            },
        ) {
            self.merged.fetch_add(1, Ordering::Relaxed);
        }
        self.ready.notify_one();
    }

    fn write_file(
        &self,
        kind: MsgType,
        seq: u32,
        payload: Vec<u8>,
        cancelled: &AtomicBool,
        validate: impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let lost = || tr!("发送文件的连接已中断", "Connection lost while sending the file").into();
        let stopped = || tr!("文件传输已取消", "File transfer cancelled").into();
        if kind == MsgType::FileChunk {
            self.file_credit
                .wait(|| self.closed.load(Ordering::Acquire) || cancelled.load(Ordering::Acquire))
                .map_err(|_| {
                    if cancelled.load(Ordering::Acquire) {
                        stopped()
                    } else {
                        lost()
                    }
                })?;
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(stopped());
        }
        validate()?;
        let (flushed_tx, flushed_rx) = mpsc::sync_channel(1);
        self.enqueue(kind, seq, payload, Some(flushed_tx));
        flushed_rx.recv_timeout(BULK_WRITE_TIMEOUT).map_err(|_| lost())
    }

    // At most one clipboard item per session can be queued or in write_all.
    // Disconnect/close drops its receipt and wakes the producer.
    fn write_clipboard(&self, work: ClipboardWork, epoch: u64) -> Result<(), ()> {
        let prepare = match &work {
            ClipboardWork::Prepare(transfer) => Some(*transfer),
            _ => None,
        };
        let (done, receipt) = mpsc::sync_channel(1);
        let mut queue = self.queue.lock().unwrap();
        if self.closed.load(Ordering::Acquire)
            || self.clipboard_epoch.load(Ordering::Acquire) != epoch
        {
            return Err(());
        }
        queue.push_back(Command::Clipboard(work, epoch, done));
        self.ready.notify_one();
        drop(queue);
        let Some(transfer) = prepare else { return receipt.recv().map_err(|_| ()); };
        if receipt.recv_timeout(BULK_WRITE_TIMEOUT).is_ok() {
            return Ok(());
        }
        let mut pending = self.clipboard_prepare.lock().unwrap();
        if pending.as_ref().is_some_and(|(expected, _)| *expected == transfer) {
            pending.take();
        }
        // A retry sends the clipboard under a new transfer ID. A late reply
        // for the expired request cannot authorize the next paste.
        let _ = self.cached_image_transfer.compare_exchange(transfer, 0, Ordering::AcqRel, Ordering::Acquire);
        Err(())
    }

    fn next_command(&self, input_bypasses: &mut usize, pointer_due: Instant) -> Option<Command> {
        let mut queue = self.queue.lock().unwrap();
        queue = self
            .ready
            .wait_while(queue, |q| {
                q.is_empty() && !self.closed.load(Ordering::Acquire)
            })
            .unwrap();
        let wait = pointer_due.saturating_duration_since(Instant::now());
        if !wait.is_zero() && is_only_mouse_move(&queue) {
            queue = self
                .ready
                .wait_timeout_while(queue, wait, |queue| is_only_mouse_move(queue))
                .unwrap()
                .0;
        }

        // Live input can pass unsent file chunks and clipboard work. Keep
        // other commands (including file boundaries) ahead of later input.
        let first_ordered = queue.iter().position(|command| {
            !matches!(
                command,
                Command::Send(Outgoing { kind: MsgType::FileChunk, .. }) | Command::Clipboard(..)
            )
        });
        if let Some(index) = first_ordered.filter(|&index| {
            index > 0
                && match &queue[index] {
                    Command::Send(message) => is_input(message.kind) || message.kind == MsgType::Ping,
                    Command::RefreshForPaste(_) => true,
                    Command::Clipboard(..) => false,
                }
        }) {
            if *input_bypasses < MAX_INPUT_BYPASSES {
                *input_bypasses += 1;
                return queue.remove(index);
            }
        } else if queue.len() > 1 && matches!(queue.front(), Some(Command::Clipboard(..))) {
            // Keep the budget used so far while the same clipboard item waits.
            return queue.remove(1);
        }

        *input_bypasses = 0;
        queue.pop_front()
    }

    fn bulk_pong(&self, seq: u32) {
        if seq & FILE_PING != 0 {
            self.file_credit.pong(seq);
            return;
        }
        let mut ping = self.clipboard_ping.lock().unwrap();
        if ping.as_ref().is_some_and(|(expected, _)| *expected == seq) {
            if let Some((_, done)) = ping.take() {
                let _ = done.send(());
            }
        }
    }

    fn close(&self) {
        let mut queue = self.queue.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        queue.clear();
        self.file_credit.reset();
        self.clipboard_ping.lock().unwrap().take();
        self.clipboard_prepare.lock().unwrap().take();
        self.ready.notify_one();
    }

    fn write(
        &self,
        mut writer: ConnWriter,
        bulk_writer: Option<ConnWriter>,
        session: u64,
        clipboard: &Mutex<ClipboardSync>,
        events: &Sender<NetEvent>,
        #[cfg(windows)] transfers: &Transfers,
    ) -> Result<(), String> {
        std::thread::scope(|scope| {
            let (requests, rx) = mpsc::channel();
            let separate = bulk_writer.is_some();
            let bulk = bulk_writer.map(|mut bulk_writer| {
                let (tx, rx) = mpsc::sync_channel::<Frame>(32);
                scope.spawn(move || {
                    while let Ok(frame) = rx.recv() {
                        if self.closed.load(Ordering::Acquire) {
                            break;
                        }
                        if bulk_writer.send(&frame).is_err() {
                            self.close();
                            bulk_writer.shutdown();
                            break;
                        }
                    }
                });
                tx
            });
            scope.spawn(move || clipboard_worker(
                self, session, clipboard, rx, events, separate,
                #[cfg(windows)]
                transfers,
            ));
            let result = self.write_commands(requests, |f| {
                if let Some(tx) = bulk.as_ref().filter(|_| f.uses_bulk_stream()) {
                    tx.try_send(f).map_err(|_| std::io::Error::other("QUIC bulk writer is unavailable"))
                } else {
                    writer.send(&f)
                }
            });
            drop(bulk);
            if matches!(result, Ok(true)) {
                writer.finish_write();
            }
            self.close();
            writer.shutdown();
            result.map(|_| ()).map_err(|e| e.to_string())
        })
    }

    /// Returns true when the disconnect frame was written and the stream can finish gracefully.
    fn write_commands(
        &self,
        requests: Sender<PasteRequest>,
        mut send: impl FnMut(Frame) -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        let mut keys = PasteKeys::default();
        let mut part_ping = BULK_PING;
        let mut file_ping = BULK_PING | FILE_PING;
        let mut file_chunks = 0;
        let mut input_bypasses = 0;
        let mut pointer_due = Instant::now();
        while let Some(command) = self.next_command(&mut input_bypasses, pointer_due) {
            let message = match command {
                Command::RefreshForPaste(version) => {
                    keys.armed = Some(version);
                    continue;
                }
                Command::Clipboard(work, epoch, done) => {
                    if epoch == self.clipboard_epoch.load(Ordering::Acquire) {
                        match work {
                            ClipboardWork::Part(frame) => {
                                if frame.msg_type == MsgType::ClipboardImage as u16
                                    && matches!(frame.seq & 3, 1 | 2)
                                {
                                    send(frame)?;
                                    // QUIC write_all can accept megabytes before they reach the
                                    // peer. An echoed ping bounds the queued image to one part.
                                    // Only the clipboard producer waits for it.
                                    part_ping = next_bulk_ping(part_ping);
                                    *self.clipboard_ping.lock().unwrap() = Some((part_ping, done));
                                    send(Frame::new(MsgType::Ping, part_ping, Vec::new()))?;
                                    continue;
                                }
                                send(frame)?;
                            }
                            ClipboardWork::Prepare(transfer) => {
                                *self.clipboard_prepare.lock().unwrap() = Some((transfer, done));
                                send(Frame::new(MsgType::PreparePaste, transfer, Vec::new()))?;
                                continue;
                            }
                            ClipboardWork::Paste(stroke, transfer) => {
                                if stroke.input_epoch != self.input_epoch.load(Ordering::Acquire) {
                                    let _ = done.send(());
                                    continue;
                                }
                                keys.replay(stroke, |vk, down| {
                                    let seq = if vk == stroke.vk && down { transfer } else { 0 };
                                    send(input_frame(
                                        MsgType::KeyEvent,
                                        seq,
                                        vec![0, vk, 0, u8::from(down)],
                                        stroke.input_epoch,
                                    ))
                                })?
                            }
                        }
                        let _ = done.send(());
                    }
                    continue;
                }
                Command::Send(message) => message,
            };
            if keys.intercept(&message, |r| {
                let _ = requests.send(r);
            }) {
                continue;
            }
            let mut seq = message.seq;
            if message.kind == MsgType::Ping {
                seq = u32::from_le_bytes(message.payload[..4].try_into().unwrap());
            }
            #[cfg(all(test, target_os = "macos"))]
            let measured = self.input_writes.get().filter(|_| is_input(message.kind))
                .map(|samples| (samples, message.payload.clone()));
            let write_started = Instant::now();
            send(input_frame(message.kind, seq, message.payload, message.input_epoch))?;
            if message.kind == MsgType::MouseMove {
                pointer_due = Instant::now() + POINTER_WRITE_INTERVAL;
            }
            if message.kind == MsgType::FileChunk {
                file_chunks += 1;
                if file_chunks == FILE_WINDOW_CHUNKS {
                    // write_all only queues bytes in Quinn. The ordered pong
                    // confirms the host has consumed this window before we add another.
                    file_ping = next_bulk_ping(file_ping);
                    self.file_credit.expect_pong(file_ping);
                    send(Frame::new(MsgType::Ping, file_ping, Vec::new()))?;
                    file_chunks = 0;
                }
            }
            if let Some(flushed) = message.flushed {
                let _ = flushed.send(());
            }
            if message.kind == MsgType::Disconnect {
                return Ok(true);
            }
            if is_input(message.kind) {
                let write_time = write_started.elapsed();
                #[cfg(all(test, target_os = "macos"))]
                if let Some((samples, payload)) = measured {
                    let _ = samples.send(InputWriteSample {
                        kind: message.kind,
                        payload,
                        queued: message.queued,
                        started: write_started,
                        finished: write_started + write_time,
                    });
                }
                let mut sent = self.sent.lock().unwrap();
                sent.moves += u64::from(message.kind == MsgType::MouseMove);
                sent.queue.record(write_started.duration_since(message.queued));
                sent.write.record(write_time);
            }
        }
        Ok(false)
    }
}

#[derive(Default)]
struct Transfers {
    replies: Mutex<Option<(u32, Sender<crate::transfer::Reply>)>>,
    download: Mutex<DownloadState>,
    next: AtomicU32,
    cancel: AtomicBool,
}

impl Transfers {
    fn next_id(&self) -> u32 {
        self.next.fetch_add(1, Ordering::Relaxed) % ((DOWNLOAD_FLAG >> 1) - 1) + 1
    }

    fn start_upload(
        &self,
        out: &Outbox,
        flags: u32,
    ) -> Option<(u32, mpsc::Receiver<transfer::Reply>)> {
        let mut replies = self.replies.lock().unwrap();
        let download = self.download.lock().unwrap();
        if replies.is_some() || download.busy() || out.closed.load(Ordering::Acquire) {
            return None;
        }
        let id = self.next_id() | flags;
        let (tx, rx) = mpsc::channel();
        self.cancel.store(false, Ordering::Release);
        *replies = Some((id, tx));
        Some((id, rx))
    }

    #[cfg(windows)]
    fn send_clipboard_files(
        &self,
        out: &Outbox,
        id: u32,
        replies: mpsc::Receiver<transfer::Reply>,
        paths: Vec<PathBuf>,
        validate: impl Fn() -> Result<(), String>,
    ) -> Result<u32, String> {
        let send = |kind, payload| {
            if kind == MsgType::FileCancel {
                out.send_tagged(kind, id, payload);
                return Ok(());
            }
            let result = out.write_file(kind, id, payload, &self.cancel, &validate);
            if kind == MsgType::ClipboardFiles && result.is_err() {
                out.send_tagged(MsgType::FileCancel, id, Vec::new());
            }
            result
        };
        clip_files::send_batch(paths, send, replies, &self.cancel)
            .map(|()| id)
            .map_err(|error| validate().err().unwrap_or(error))
    }

    fn stop_download(
        &self,
        out: &Outbox,
        events: &Sender<NetEvent>,
        session: u64,
        reason: impl FnOnce(&IncomingFile) -> Option<&'static str>,
    ) {
        let (mut job, reason) = {
            let mut download = self.download.lock().unwrap();
            let Some(reason) = download.active.as_ref().and_then(reason) else {
                return;
            };
            let job = download.active.take().unwrap();
            download.cancelling = Some(job.id);
            download.status = None;
            out.send_tagged(MsgType::FileCancel, job.id, Vec::new());
            (job, reason)
        };

        let message = match job.recv.cancel_checked() {
            Ok(()) => reason.into(),
            Err(_) => tr!(
                format!("{reason}。未能删除接收目录中的未完成文件"),
                format!("{reason}. The partial file is still in the Received folder.")
            ),
        };
        let mut download = self.download.lock().unwrap();
        if download.cancelling == Some(job.id) {
            download.cancelling = None;
            download.publish(events, session, job.id, message);
        }
    }
}

#[derive(Default)]
struct DownloadState {
    active: Option<IncomingFile>,
    // Reserve the receive slot until the old file has been closed and removed.
    cancelling: Option<u32>,
    // Keep the latest status after the job ends, until a new download replaces it.
    status: Option<(u32, String)>,
}

impl DownloadState {
    fn busy(&self) -> bool {
        self.active.is_some() || self.cancelling.is_some()
    }

    fn publish(&mut self, events: &Sender<NetEvent>, session: u64, id: u32, message: String) {
        self.status = Some((id, message));
        emit(events, NetEvent::DownloadStatus { session, id });
    }
}

struct IncomingFile {
    id: u32,
    name: String,
    recv: RecvState,
    last: Instant,
    phase: DownloadPhase,
}

enum DownloadPhase {
    Preparing { checked: Option<u64> },
    Receiving { size: u64, received: u64, percent: u64 },
}

impl IncomingFile {
    fn timeout(&self, now: Instant) -> Option<&'static str> {
        let idle = now.duration_since(self.last);
        match self.phase {
            // Legacy hosts can be silent until the checksum is complete.
            DownloadPhase::Preparing { .. } if idle >= Duration::from_secs(300) => {
                Some(tr!("远端准备下载文件超时", "Remote file preparation timed out"))
            }
            DownloadPhase::Receiving { .. } if idle >= Duration::from_secs(60) => {
                Some(tr!("文件下载停滞，已超时", "Download timed out waiting for file data"))
            }
            _ => None,
        }
    }
}

struct Playback {
    id: u32,
    running: Arc<AtomicBool>,
    packets: SyncSender<Vec<u8>>,
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
    }
}

pub struct ClientHandle {
    out: Arc<Outbox>,
    caret: Arc<Mutex<caret::State>>,
    pending: Arc<ConnectAttempt>,
    disconnecting: Arc<AtomicBool>,
    clipboard: Arc<Mutex<ClipboardSync>>,
    clipboard_enabled: AtomicBool,
    transfers: Arc<Transfers>,
    audio: Arc<Mutex<Option<Playback>>>,
    #[cfg(windows)]
    audio_id: AtomicU32,
    events: Sender<NetEvent>,
    pub session: u64,
}

static CLIPBOARD_FOCUS: std::sync::LazyLock<Arc<Mutex<ControllerClipboard>>> =
    std::sync::LazyLock::new(Default::default);

impl ClientHandle {
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn capture_input_writes(&self, samples: Sender<InputWriteSample>) {
        assert!(self.out.input_writes.set(samples).is_ok());
    }

    fn send(&self, kind: MsgType, payload: Vec<u8>) {
        self.out.send(kind, payload);
    }

    pub(crate) fn list_windows(&self) {
        self.out.send_tagged(MsgType::WindowList, 1, Vec::new());
    }

    pub(crate) fn select_window(&self, request: u32, id: u32) {
        self.out.send_tagged(MsgType::SelectWindow, request, id.to_le_bytes().to_vec());
    }

    pub(crate) fn resize_window(&self, epoch: u32, [width, height]: [u32; 2]) {
        let mut wire = Writer::new();
        wire.u32(width).u32(height);
        self.out.send_tagged(MsgType::WindowResize, epoch, wire.finish());
    }

    pub(crate) fn focus_window(&self, epoch: u32) {
        self.out.send_tagged(MsgType::WindowFocus, epoch, Vec::new());
    }

    pub(crate) fn open_window(&self, request: u32, id: u32) {
        self.out.send_tagged(MsgType::WindowWorkspace, request, id.to_le_bytes().to_vec());
    }

    pub(crate) fn close_window(&self, request: u32) {
        self.out.send_tagged(MsgType::WindowWorkspace, request, Vec::new());
    }

    pub(crate) fn restore_window(&self, request: u32) {
        self.out.send_tagged(MsgType::WindowWorkspace, request, vec![1]);
    }

    pub(crate) fn set_input_epoch(&self, epoch: u32) {
        if self.out.input_epoch.swap(epoch, Ordering::AcqRel) != epoch {
            self.out.clipboard_epoch.fetch_add(1, Ordering::AcqRel);
            self.track_window_cursor(None);
        }
    }

    pub(crate) fn pointer_epoch(&self) -> u32 {
        self.out.input_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn track_window_cursor(&self, viewport: Option<eframe::egui::ViewportId>) -> bool {
        let epoch = self.out.input_epoch.load(Ordering::Acquire);
        self.track_pointer(epoch, viewport)
    }

    pub(crate) fn track_pointer(&self, epoch: u32, viewport: Option<eframe::egui::ViewportId>) -> bool {
        let target = viewport.filter(|_| epoch != u32::MAX).map(|id| (epoch, id));
        let mut cursor = self.out.window_cursor.lock().unwrap();
        let Some(seq) = cursor.track(target) else { return false };
        let payload = target.map_or_else(Vec::new, |(epoch, _)| epoch.to_le_bytes().to_vec());
        self.out.send_tagged(MsgType::WindowCursor, seq, payload);
        target.is_some()
    }

    pub(crate) fn leave_pointer(&self, viewport: eframe::egui::ViewportId) {
        let mut state = self.out.window_cursor.lock().unwrap();
        if let Some(seq) = state.leave(viewport) {
            self.out.send_tagged(MsgType::WindowCursor, seq, Vec::new());
        }
    }

    pub(crate) fn window_cursor(&self) -> WindowCursor {
        self.out.window_cursor.lock().unwrap().shape()
    }

    pub(crate) fn set_ime_tracking(&self, enabled: bool) {
        let mut caret = self.caret.lock().unwrap();
        if let Some(seq) = caret.set_tracking(enabled) {
            self.out.send_tagged(MsgType::ImeCaret, seq, vec![u8::from(enabled)]);
        }
    }

    pub(crate) fn remote_caret(&self, screen_size: [u32; 2]) -> Option<[f32; 4]> {
        let caret = self.caret.lock().unwrap();
        if (crate::window_workspace::EXTRA_EPOCH_START..u32::MAX).contains(&self.out.input_epoch.load(Ordering::Acquire)) {
            caret.normalized_window(screen_size)
        } else {
            caret.normalized(screen_size)
        }
    }

    pub fn send_mouse_move(&self, x: i32, y: i32) {
        self.pointer_move(x, y, None);
    }

    pub(crate) fn pointer_move(&self, x: i32, y: i32, scope: Option<u32>) {
        let mut w = Writer::new();
        w.i32(x).i32(y);
        self.out.enqueue_scoped(MsgType::MouseMove, 0, w.finish(), None, scope);
    }

    #[cfg(windows)]
    pub(crate) fn take_picture_interaction(&self) -> bool {
        self.out.picture_interaction.swap(false, Ordering::AcqRel)
    }

    pub fn send_mouse_button(&self, b: u8, down: bool) {
        #[cfg(windows)]
        if down {
            self.out.picture_interaction.store(true, Ordering::Release);
        }
        let mut w = Writer::new();
        w.u8(b).u8(u8::from(down));
        self.send(MsgType::MouseButton, w.finish());
    }

    pub fn send_wheel(&self, delta: i16, horizontal: bool) {
        self.pointer_wheel(delta, horizontal, None);
    }

    pub(crate) fn pointer_wheel(&self, delta: i16, horizontal: bool, scope: Option<u32>) {
        #[cfg(windows)]
        self.out.picture_interaction.store(true, Ordering::Release);
        let mut w = Writer::new();
        w.i16(delta).u8(u8::from(horizontal));
        self.out.enqueue_scoped(MsgType::MouseWheel, 0, w.finish(), None, scope);
    }

    pub fn send_key(&self, vk: u16, down: bool) {
        let mut w = Writer::new();
        w.u8(0).u16(vk).u8(u8::from(down));
        self.send(MsgType::KeyEvent, w.finish());
    }

    pub fn send_text(&self, units: &[u16]) {
        let mut w = Writer::new();
        w.u8(1).u32((units.len() * 2) as u32);
        for &unit in units {
            w.u16(unit);
        }
        self.send(MsgType::KeyEvent, w.finish());
    }

    pub fn set_quality(
        &self,
        quality: u32,
        fps: u32,
        kbps: u32,
        true_color: bool,
        lock_after_disconnect: bool,
        profile: rcremote::rate::adaptive::Profile,
    ) {
        self.set_stream_quality(quality, fps, fps, kbps, true_color, lock_after_disconnect, profile);
    }

    pub(crate) fn set_stream_quality(
        &self, quality: u32, fps: u32, display_hz: u32, kbps: u32,
        true_color: bool, lock_after_disconnect: bool, profile: rcremote::rate::adaptive::Profile,
    ) {
        self.out.target_fps.store(fps, Ordering::Relaxed);
        let mut w = Writer::new();
        w.u32(quality)
            .u32(fps)
            .u32(kbps)
            .u8(u8::from(true_color))
            .u8(u8::from(lock_after_disconnect))
            .u8(profile as u8)
            .u32(display_hz);
        rcremote::info!(
            "[client:{:016x}] settings target_fps={fps} display_hz={display_hz} bitrate_kbps={kbps} true_color={true_color}",
            self.session
        );
        self.send(MsgType::SetQuality, w.finish());
    }

    pub fn select_monitor(&self, idx: u8) {
        self.send(MsgType::SelectMonitor, vec![idx]);
    }

    pub fn set_display_mode(&self, monitor: u8, resolution: crate::display::Resolution) {
        let mut writer = Writer::new();
        writer.u8(monitor);
        resolution.write(&mut writer);
        self.send(MsgType::SetDisplayMode, writer.finish());
    }

    #[cfg(windows)]
    pub(crate) fn reset_picture(&self) {
        self.out.reset_picture.store(true, Ordering::Release);
        self.set_video_mode(VideoMode::Desktop);
    }

    pub fn request_keyframe(&self) {
        self.send(MsgType::RequestKeyFrame, Vec::new());
    }

    /// Installs a receive-thread callback for future frames and invalidations.
    /// It should hand off work promptly and clone any data it needs to retain.
    #[cfg(windows)]
    pub(crate) fn set_video_sink(&self, sink: Option<VideoSink>) {
        let previous = std::mem::replace(&mut *self.out.video_sink.lock().unwrap(), sink);
        drop(previous);
    }

    /// Opt in only after the renderer can import D3D11 textures.
    #[cfg(windows)]
    pub fn set_gpu_decode_enabled(&self, enabled: bool) {
        if self.out.gpu_decode_enabled.swap(enabled, Ordering::AcqRel) == enabled { return; }
        if self.out.peer_accepts_video_decoder_caps.load(Ordering::Acquire) {
            self.out.report_video_decoders();
        }
        if self.video_mode() == VideoMode::Auto {
            self.out.choose(VideoMode::Auto);
        }
        if enabled && (self.supports_mode(VideoMode::Hevc) || self.supports_mode(VideoMode::Av1)) {
            // The capability may have arrived before the session window was ready.
            emit(&self.events, NetEvent::HardwareVideoAvailable);
        }
        if self.out.video_codec.lock().unwrap().attempt().is_some() {
            self.request_keyframe();
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn gpu_surface_formats(&self) -> u8 {
        self.out.gpu_surface_formats.load(Ordering::Acquire)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn set_gpu_surface_formats(&self, formats: u8) {
        if self.out.gpu_surface_formats.swap(formats, Ordering::AcqRel) != formats {
            self.request_keyframe();
        }
    }

    /// Keep H.264 selected and resume with CPU pixels at an IDR.
    #[cfg(windows)]
    pub fn gpu_decode_failed(&self) {
        self.set_gpu_decode_enabled(false);
    }

    pub(crate) fn accepts_video_frame(&self, ready_at: Instant) -> bool {
        self.out.video_codec.lock().unwrap().attempt_at(ready_at).is_some()
    }

    pub fn set_clipboard_sync(&self, enabled: bool) {
        let mut clipboard = self.clipboard.lock().unwrap();
        clipboard.set_enabled(enabled);
        #[cfg(windows)]
        {
            self.out.clipboard_files_enabled.store(enabled, Ordering::Release);
            if !enabled {
                self.out.clipboard_files.store(false, Ordering::Release);
                *self.out.incoming_clipboard_files.lock().unwrap() = clip_files::Incoming::default();
                if self.transfers.replies.lock().unwrap().as_ref().is_some_and(|(id, _)| clip_files::has_flag(*id)) {
                    self.transfers.cancel.store(true, Ordering::Release);
                }
            }
        }
        if self.clipboard_enabled.swap(enabled, Ordering::AcqRel) != enabled {
            self.out.clipboard_epoch.fetch_add(1, Ordering::AcqRel);
        }
        self.send(MsgType::ClipboardMode, vec![u8::from(enabled)]);
        if let Some(capability) = clipboard.image_capability() {
            #[cfg(windows)]
            self.send(MsgType::ClipboardImageCapability, clip_files::CAPABILITY.to_vec());
            self.send(MsgType::ClipboardImageCapability, BOUND_PASTE_CAPABILITY.to_vec());
            self.send(
                MsgType::ClipboardImageCapability,
                MULTIPART_CAPABILITY.to_vec(),
            );
            self.send(MsgType::ClipboardImageCapability, capability.to_vec());
        }
    }

    pub(crate) fn set_clipboard_active(&self, active: bool) {
        CLIPBOARD_FOCUS.lock().unwrap().set_active(self.session, active);
    }

    pub(crate) fn flush_clipboard_for_paste(&self) {
        if !self.clipboard_enabled.load(Ordering::Acquire) {
            return;
        }
        let version = ClipboardVersion {
            peer_epoch: self.out.clipboard_epoch.load(Ordering::Acquire),
            local: SystemClipboard.paste_sequence(),
        };
        let mut queue = self.out.queue.lock().unwrap();
        if !self.out.closed.load(Ordering::Acquire) {
            queue.push_back(Command::RefreshForPaste(version));
            self.out.ready.notify_one();
        }
    }

    #[cfg(windows)]
    pub fn set_audio(&self, enabled: bool) {
        let id = self
            .audio_id
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let mut audio = self.audio.lock().unwrap();
        *audio = enabled.then(|| {
            let (packets, rx) = mpsc::sync_channel(4);
            let running = Arc::new(AtomicBool::new(true));
            let worker = running.clone();
            let events = self.events.clone();
            let session = self.session;
            std::thread::spawn(move || {
                if let Err(error) = crate::audio::play(&worker, rx) {
                    rcremote::warn2!("[client] audio_playback_error {error}");
                    if worker.load(Ordering::Acquire) {
                        emit(
                            &events,
                            NetEvent::AudioFailed {
                                session,
                                id,
                                message: tr!("本机无法播放远端声音", "This device cannot play remote audio"),
                            },
                        );
                    }
                }
            });
            Playback {
                id,
                running,
                packets,
            }
        });
        self.out
            .send_tagged(MsgType::AudioMode, id, vec![u8::from(enabled)]);
    }

    #[cfg(windows)]
    pub fn audio_failed(&self, id: u32) -> bool {
        if self.audio_id.load(Ordering::Relaxed) == id {
            self.set_audio(false);
            true
        } else {
            false
        }
    }

    pub fn transferring(&self) -> bool {
        self.transfers.replies.lock().unwrap().is_some()
            || self.transfers.download.lock().unwrap().busy()
    }

    pub fn cancel_files(&self) {
        self.transfers.cancel.store(true, Ordering::Release);
        self.transfers.stop_download(&self.out, &self.events, self.session, |_| {
            Some(tr!("文件下载已取消", "Download cancelled"))
        });
    }

    pub fn query_shared_files(&self) {
        self.send(MsgType::FileQuery, Vec::new());
    }

    pub fn download_file(&self, name: String) -> bool {
        // Use the same lock order as upload admission and keep both locks until reserved.
        let replies = self.transfers.replies.lock().unwrap();
        let mut download = self.transfers.download.lock().unwrap();
        if replies.is_some() || download.busy() || self.out.closed.load(Ordering::Acquire) {
            return false;
        }
        let id = self.transfers.next_id() | DOWNLOAD_FLAG;
        download.active = Some(IncomingFile {
            id,
            name: name.clone(),
            recv: RecvState::new(crate::paths::direct_dir()),
            last: Instant::now(),
            phase: DownloadPhase::Preparing { checked: None },
        });
        // Older hosts ignore the nonempty query and still answer the unmodified request.
        self.out.send_tagged(MsgType::FileQuery, id, DOWNLOAD_PROGRESS_QUERY.to_vec());
        self.out
            .send_tagged(MsgType::FileRequest, id, name.into_bytes());
        download.publish(
            &self.events,
            self.session,
            id,
            tr!("等待远端准备文件", "Waiting for the remote device to prepare the file").into(),
        );
        true
    }

    pub(crate) fn download_progress(&self) -> Option<String> {
        let download = self.transfers.download.lock().unwrap();
        let job = download.active.as_ref()?;
        let (id, message) = download.status.as_ref()?;
        (*id == job.id).then(|| message.clone())
    }

    pub(crate) fn download_result(&self, session: u64, id: u32) -> Option<String> {
        if session != self.session {
            return None;
        }
        let download = self.transfers.download.lock().unwrap();
        let (latest, message) = download.status.as_ref()?;
        (download.active.is_none() && *latest == id).then(|| message.clone())
    }

    pub fn send_files(&self, paths: Vec<PathBuf>) -> bool {
        if paths.is_empty() {
            return false;
        }
        let Some((id, replies_rx)) = self.transfers.start_upload(&self.out, 0) else {
            return false;
        };
        let transfers = self.transfers.clone();
        let out = self.out.clone();
        let events = self.events.clone();
        let session = self.session;
        std::thread::spawn(move || {
            let message = crate::transfer::run(
                paths,
                |kind, payload| out.write_file(kind, id, payload, &transfers.cancel, || Ok(())),
                replies_rx,
                || out.send_tagged(MsgType::FileCancel, id, Vec::new()),
                &transfers.cancel,
                |message| emit(&events, NetEvent::FileStatus { session, message }),
            );
            *transfers.replies.lock().unwrap() = None;
            emit(&events, NetEvent::FileStatus { session, message });
        });
        true
    }

    pub fn disconnect(&self) {
        if !self.disconnecting.swap(true, Ordering::AcqRel) {
            self.cancel_files();
            self.send(MsgType::Disconnect, Vec::new());
        }
    }

    pub fn cancel_connection(&self) {
        self.pending.cancel();
    }
}

static WAKE: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

pub fn set_event_wake(wake: fn()) {
    let _ = WAKE.set(wake);
}

fn emit(tx: &Sender<NetEvent>, event: NetEvent) {
    if tx.send(event).is_ok() {
        if let Some(wake) = WAKE.get() {
            wake();
        }
    }
}

pub fn start(addr: String, token: String, encrypt: bool, events: Sender<NetEvent>) -> ClientHandle {
    start_with(events, None, move |events, pending| connect(&addr, &token, encrypt, events, pending))
}

pub(crate) fn start_with_frame_wake(
    addr: String,
    token: String,
    encrypt: bool,
    events: Sender<NetEvent>,
    frame_wake: Arc<dyn Fn() + Send + Sync>,
) -> ClientHandle {
    start_with(events, Some(frame_wake), move |events, pending| {
        connect(&addr, &token, encrypt, events, pending)
    })
}

pub(crate) fn start_organization_with_frame_wake(
    route: rcremote::hub::Dial,
    token: String,
    events: Sender<NetEvent>,
    frame_wake: Arc<dyn Fn() + Send + Sync>,
) -> ClientHandle {
    use rcremote::hub::Path;
    use rcremote::{quic, transport::Transport};
    start_with(events, Some(frame_wake), move |events, pending| match route.path {
        Path::Relay { relay, room } => connect(
            &format!("rcr-relay://{}/{room}", relay.address),
            &token,
            true,
            events,
            pending,
        ),
        Path::Direct { addresses } => {
            emit(events, NetEvent::Connecting(tr!("正在验证直连线路", "Verifying direct route…").into()));
            let mut error = tr!("直连地址不可达", "Direct address unreachable").to_string();
            for (index, address) in addresses.into_iter().take(4).enumerate() {
                if pending.is_cancelled() {
                    return Err(tr!("已取消连接", "Connection cancelled").into());
                }
                let started = Instant::now();
                let established =
                    quic::QuicTransport::connect_organization(address.into(), &route.id, &token, pending)
                        .and_then(|transport| Conn::new(Box::new(transport) as Box<dyn Transport>))
                        .map_err(|e| e.to_string());
                let auth = Instant::now();
                match established.and_then(|conn| authenticate(conn, &token, true)) {
                    Ok((conn, peer, identity)) => {
                        let version = peer.version.as_deref().unwrap_or("unknown");
                        let transport_ms = (auth - started).as_millis();
                        let attempts = index + 1;
                        rcremote::info!("[client:{:016x}] connected transport={:?} managed=true host_version={version} encrypted=true attempts={attempts} transport_ms={transport_ms} auth_ms={}",
                            conn.session_id, conn.kind, auth.elapsed().as_millis());
                        return Ok((conn, peer, identity));
                    }
                    Err(reason) => {
                        error = reason;
                        pending.finish();
                    }
                }
            }
            if let Some(transport) = crate::hub::punch::dial(&route.id, &token, pending) {
                let conn = Conn::new(Box::new(transport) as Box<dyn Transport>).map_err(|e| e.to_string())?;
                let authenticated = authenticate(conn, &token, true)?;
                rcremote::info!("[client] authenticated managed direct UDP rendezvous");
                return Ok(authenticated);
            }
            Err(tr!(format!("直连失败  {error}"), format!("Direct connection failed  {error}")))
        }
    })
}

type Established = (Conn, rcremote::peer::PeerInfo, Option<(DeviceId, SessionLease)>);

#[cfg(all(test, any(windows, target_os = "macos")))]
pub(crate) fn start_authenticated_for_test(
    conn: Conn,
    version: String,
    events: Sender<NetEvent>,
) -> ClientHandle {
    start_with(events, None, move |_, _| {
        let peer = rcremote::peer::PeerInfo::new(version, conn.wire_protocol());
        Ok((conn, peer, None))
    })
}

fn authenticate(mut conn: Conn, token: &str, encrypt: bool) -> Result<Established, String> {
    let (version, identity) = rcremote::session::authenticate_client_with_identity(
        &mut conn,
        "RCRemote",
        token,
        encrypt,
        device::key,
        |peer| device::register(peer, Direction::Outbound).map(|lease| (peer, lease)),
    )?;
    let peer = rcremote::peer::PeerInfo::new(version, conn.wire_protocol());
    Ok((conn, peer, identity))
}

fn start_with(
    events: Sender<NetEvent>,
    frame_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    establish: impl FnOnce(&Sender<NetEvent>, &ConnectAttempt) -> Result<Established, String>
        + Send
        + 'static,
) -> ClientHandle {
    static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
    let session = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    let handle_events = events.clone();
    let transfers = Arc::new(Transfers::default());
    let worker_transfers = transfers.clone();
    let out = Arc::new(Outbox::default());
    let caret = Arc::new(Mutex::new(caret::State::default()));
    let worker_caret = caret.clone();
    let pending = Arc::new(ConnectAttempt::default());
    let disconnecting = Arc::new(AtomicBool::new(false));
    let clipboard = Arc::new(Mutex::new(
        ClipboardSync::new(false).for_controller(session, CLIPBOARD_FOCUS.clone()),
    ));
    let worker_clipboard = clipboard.clone();
    let audio = Arc::new(Mutex::new(None));
    let worker_audio = audio.clone();
    let worker_out = out.clone();
    let worker_disconnect = disconnecting.clone();
    let worker_pending = pending.clone();
    std::thread::spawn(move || {
        let connection = establish(&events, &worker_pending);
        if worker_pending.is_cancelled() {
            worker_out.close();
            #[cfg(windows)]
            worker_out.notify_video_sink(None);
            return;
        }
        let event = match connection {
            Ok((conn, peer, identity)) => {
                if let Some((id, _)) = &identity {
                    // Queue both events before waking the GUI.
                    let _ = events.send(NetEvent::DeviceIdentified(*id));
                }
                emit(&events, NetEvent::Connected(conn.kind, peer));
                NetEvent::Disconnected(receive(
                    conn,
                    session,
                    worker_out,
                    &worker_disconnect,
                    &events,
                    &worker_caret,
                    &worker_clipboard,
                    &worker_transfers,
                    &worker_audio,
                    frame_wake.as_deref(),
                ))
            }
            Err(error) => {
                worker_out.close();
                #[cfg(windows)]
                worker_out.notify_video_sink(None);
                NetEvent::ConnectionFailed(error)
            }
        };
        worker_pending.finish();
        emit(&events, event);
    });
    ClientHandle {
        out,
        caret,
        pending,
        disconnecting,
        clipboard,
        clipboard_enabled: AtomicBool::new(false),
        transfers,
        events: handle_events,
        session,
        audio,
        #[cfg(windows)]
        audio_id: AtomicU32::new(0),
    }
}

fn connect(
    addr: &str,
    token: &str,
    encrypt: bool,
    events: &Sender<NetEvent>,
    pending: &ConnectAttempt,
) -> Result<Established, String> {
    let start = Instant::now();
    let endpoints = build_endpoints(addr)?;
    let mut attempts = 0;
    let mut last_error = None;
    let mut transport = None;
    for endpoint in &endpoints {
        if pending.is_cancelled() {
            return Err(tr!("已取消连接", "Connection cancelled").into());
        }
        attempts += 1;
        let mode = match endpoint {
            rcremote::transport::Endpoint::Direct(_) => tr!("直连", "direct connection"),
            rcremote::transport::Endpoint::Relay { .. }
            | rcremote::transport::Endpoint::PrivateRelay { .. } => tr!("中继", "relay connection"),
        };
        let attempt_start = Instant::now();
        emit(events, NetEvent::Connecting(tr!(format!("正在尝试{mode}"), format!("Trying {mode}…"))));
        let timeout = if endpoints.len() > 1 && attempts == 1 {
            Duration::from_millis(700)
        } else {
            Duration::from_secs(8)
        };
        match rcremote::quic::connect_endpoint(endpoint, timeout, pending) {
            Ok(connected) => {
                transport = Some(connected);
                break;
            }
            Err(error) => {
                rcremote::warn2!(
                    "[client] route_failed attempt={attempts} mode={mode} elapsed_ms={}",
                    attempt_start.elapsed().as_millis()
                );
                last_error = Some(error);
            }
        }
    }
    let transport =
        transport.ok_or_else(|| last_error.unwrap_or_else(|| tr!("无可用连接方式", "No connection route available").into()))?;
    let transport_ms = start.elapsed().as_millis();
    let conn = Conn::new(transport).map_err(|e| e.to_string())?;
    let auth = Instant::now();
    let (conn, peer, identity) = authenticate(conn, token, encrypt).inspect_err(|_| {
        rcremote::warn2!(
            "[client] authentication_failed elapsed_ms={}",
            auth.elapsed().as_millis()
        );
    })?;
    let version = peer.version.as_deref().unwrap_or("unknown");
    rcremote::info!("[client:{:016x}] connected transport={:?} host_version={version} encrypted={encrypt} attempts={attempts} transport_ms={transport_ms} auth_ms={}",
        conn.session_id, conn.kind, auth.elapsed().as_millis());
    Ok((conn, peer, identity))
}

#[derive(Default)]
struct ReceiveWindow {
    quic_read: Timing,
    decode_wait: Timing,
    decode: Timing,
    frames: u64,
    bytes: u64,
    replaced_frames: u64,
    gap_recoveries: u64,
    invalid: u64,
    packets: u64,
    keyframes: u64,
    buffered: u64,
    rejected: u64,
    needs_keyframe: u64,
}

// An idle desktop is allowed to stop sending video. Only sustained incoming
// video or recovery traffic without a decoded picture counts as a stall.
#[derive(Default)]
struct VideoStall(Option<(u32, Instant, Instant)>);

impl VideoStall {
    const MAX_IDLE: Duration = Duration::from_secs(1);
    const LIMIT: Duration = Duration::from_secs(2);

    fn input(&mut self, request: u32, now: Instant) {
        self.0 = Some(match self.0 {
            Some((current, since, last)) if request == current && now - last < Self::MAX_IDLE => {
                (current, since, now)
            }
            _ => (request, now, now),
        });
    }

    fn stalled(&self, request: u32, now: Instant) -> Option<Duration> {
        let (current, since, last) = self.0?;
        let elapsed = now - since;
        (current == request && now - last < Self::MAX_IDLE && elapsed >= Self::LIMIT).then_some(elapsed)
    }

    fn reset(&mut self) {
        self.0 = None;
    }
}

#[test]
fn stall_requires_recent_input_for_the_same_selection() {
    let mut stall = VideoStall::default();
    let start = Instant::now();
    for at in [0, 600, 1200, 1800] {
        stall.input(3, start + Duration::from_millis(at));
    }
    assert_eq!(stall.stalled(3, start + VideoStall::LIMIT), Some(VideoStall::LIMIT));
    assert_eq!(stall.stalled(4, start + VideoStall::LIMIT), None);
    assert_eq!(stall.stalled(3, start + Duration::from_secs(3)), None);
    stall.input(3, start + Duration::from_secs(4));
    assert_eq!(stall.stalled(3, start + Duration::from_secs(4)), None);
    stall.reset();
    assert_eq!(stall.stalled(3, start + Duration::from_secs(4)), None);
}

fn parse_server_stat(payload: &[u8]) -> Option<NetEvent> {
    let mut r = Reader::new(payload);
    r.u64().ok()?; // Frames sent.
    r.u64().ok()?; // Bytes sent.
    let fps = r.u32().ok()?;
    let kbps = r.u32().ok()?;
    let limited = r.u8().unwrap_or(0) == 1;
    let dropped = r.u64().unwrap_or(0);
    let bitrate_cap = r.u32().ok();
    let timings = bitrate_cap
        .and_then(|_| HostTimings::read_stat_tail(&mut r))
        .unwrap_or_default();
    Some(NetEvent::ServerStat { fps, kbps, limited, dropped, bitrate_cap, timings })
}

fn matches_video_selection(
    begin: &codec::FrameBegin,
    codec: u8,
    request: u32,
    epoch: u32,
    codec_epochs: bool,
    confirmed: Option<(u32, u8, u32)>,
) -> bool {
    begin.video_codec() == Some(codec)
        && (!codec_epochs || confirmed == Some((request, codec, epoch)))
}

fn take_video(
    receiver: &mut video::Receiver,
    waiting: &mut Option<video::Packet>,
    epoch: u32,
) -> Option<video::Packet> {
    let packet = waiting.take().or_else(|| receiver.try_recv())?;
    if packet.epoch == epoch && epoch != 0 {
        return Some(packet);
    }
    if packet.epoch.wrapping_sub(epoch) < 0x8000_0000 {
        // ScreenInfo is delivered independently and establishes the new viewport.
        *waiting = Some(packet);
    }
    None
}

struct Presentation {
    latest: LatestFrame,
    notified: Option<Instant>,
    damage: DamageHistory,
    frames: u64,
    #[cfg(windows)]
    sink_source: Option<(bool, bool)>,
}

impl Presentation {
    fn new() -> Self {
        Self {
            latest: LatestFrame::default(),
            notified: None,
            damage: DamageHistory::default(),
            frames: 0,
            #[cfg(windows)]
            sink_source: None,
        }
    }

    fn invalidate(&mut self) {
        self.latest.lock().unwrap().take();
        self.latest = LatestFrame::default();
        self.notified = None;
        self.damage.clear();
    }

    #[cfg(windows)]
    fn clear_sink(&mut self, out: &Outbox) {
        self.sink_source = None;
        out.notify_video_sink(None);
    }

    #[cfg(windows)]
    fn notify_sink(&mut self, out: &Outbox, frame: &FrameInfo) {
        let source = (frame.hardware_video, frame.gpu_texture.is_some());
        if self.sink_source.is_some_and(|previous| previous != source) {
            self.clear_sink(out);
        }
        self.sink_source = Some(source);
        out.notify_video_sink(Some(frame));
    }

    fn submit(&mut self, mut frame: FrameInfo, events: &Sender<NetEvent>, wake: Option<&(dyn Fn() + Send + Sync)>) -> (bool, Arc<FrameInfo>) {
        self.frames += 1;
        frame.damage = self.damage;
        frame.record_damage(self.frames);
        self.damage = frame.damage;
        let frame = Arc::new(frame);
        let replaced = self.latest.lock().unwrap().replace(Arc::clone(&frame)).is_some();
        // A viewport change can discard the pending notification while the
        // slot stays populated. Re-arm it without queueing individual images.
        if !replaced || self.notified.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
            self.notified = Some(Instant::now());
            if replaced {
                rcremote::info!("video_viewport_rewake session={:016x} epoch={} frame={}", frame.session, frame.epoch, frame.frame_id);
            }
            if let Some(wake) = wake {
                if events.send(NetEvent::Frame(self.latest.clone())).is_ok() {
                    wake();
                }
            } else {
                emit(events, NetEvent::Frame(self.latest.clone()));
            }
        }
        (replaced, frame)
    }
}

fn codec_label(begin: &codec::FrameBegin) -> &'static str {
    if begin.video_codec() == Some(VIDEO_CODEC_H264_444) { "h264_444" }
    else if begin.video_codec() == Some(VIDEO_CODEC_AVC444) { "avc444" }
    else if begin.is_av1() { "av1" }
    else if begin.is_hevc() { "hevc" }
    else if begin.is_h264() { "h264" }
    else if begin.fmt == codec::FMT_BGRA && begin.comp == 0 { "raw" }
    else if begin.fmt == codec::FMT_BGRA { "lossless" }
    else { "desktop" }
}

fn ready_frame(
    begin: &codec::FrameBegin,
    pixels: FramePixels,
    session: u64,
    epoch: u32,
    frame_id: u32,
    tiles: Vec<codec::TileDesc>,
) -> FrameInfo {
    #[cfg(windows)]
    let (data, gpu_texture) = match pixels {
        FramePixels::Cpu(data) => (data, None),
        FramePixels::Gpu(texture) => (Arc::default(), Some(texture)),
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let (data, gpu_surface) = match pixels {
        FramePixels::Cpu(data) => (data, None),
        FramePixels::Surface(surface) => (Arc::default(), Some(surface)),
    };
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    let FramePixels::Cpu(data) = pixels;
    FrameInfo {
        width: begin.width.into(),
        height: begin.height.into(),
        stride: usize::from(begin.width) * 4,
        data,
        #[cfg(windows)]
        gpu_texture,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        gpu_surface,
        monitor: begin.monitor,
        true_color: (!begin.is_video() && begin.fmt == codec::FMT_BGRA) || matches!(begin.video_codec(), Some(VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444)),
        hardware_video: begin.is_video(),
        codec_label: codec_label(begin),
        session,
        epoch,
        frame_id,
        tiles,
        damage: DamageHistory::default(),
        ready_at: Instant::now(),
    }
}

fn receive(
    mut conn: Conn,
    event_session: u64,
    out: Arc<Outbox>,
    disconnecting: &AtomicBool,
    events: &Sender<NetEvent>,
    caret: &Mutex<caret::State>,
    clipboard: &Arc<Mutex<ClipboardSync>>,
    transfers: &Arc<Transfers>,
    audio: &Mutex<Option<Playback>>,
    frame_wake: Option<&(dyn Fn() + Send + Sync)>,
) -> String {
    let direct = conn.kind == rcremote::transport::TransportKind::Direct;
    let session = conn.session_id;
    let bulk_stream = conn.take_bulk();
    let separated = bulk_stream.is_some();
    let (bulk_reader, bulk_writer) = match bulk_stream {
        Some((reader, writer)) => (Some(reader), Some(writer)),
        None => (None, None),
    };
    let (mut reader, writer) = conn.into_split();
    let Some(mut video) = reader.video_receiver() else {
        #[cfg(windows)]
        out.notify_video_sink(None);
        return tr!("画面需要 QUIC 会话", "Video requires a QUIC session").into();
    };
    let mut video_epoch = 0;
    let mut workspace_attempted = false;
    let mut codec_epochs = false;
    let mut confirmed_codec_epoch = None;
    let mut blocked_epoch = None;
    let mut waiting_video = None;
    let mut prefer_video = false;
    let tx = out.clone();
    let outbound_clipboard = clipboard.clone();
    #[cfg(windows)]
    let outbound_transfers = transfers.clone();
    let writer_events = events.clone();
    let bulk_thread = bulk_reader.map(|reader| {
        let (out, clipboard, transfers, events) =
            (out.clone(), clipboard.clone(), transfers.clone(), events.clone());
        std::thread::spawn(move || bulk::receive(reader, &out, &transfers, &clipboard, &events, event_session))
    });
    let write_thread = std::thread::spawn(move || {
        tx.write(
            writer, bulk_writer, event_session, &outbound_clipboard, &writer_events,
            #[cfg(windows)]
            &outbound_transfers,
        )
    });
    let start = Instant::now();
    let video_session = session as u32;
    let mut decoder = VideoDecoder::for_session(video_session);
    let mut presentation = Presentation::new();
    let mut last_h264 = None::<(codec::FrameBegin, Instant)>;
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    let mut last_unsupported_h264 = None::<Instant>;
    let mut last_rx = start;
    let mut report = start;
    let mut pings = PingSamples::default();
    let mut last_ping = start - PING_INTERVAL;
    let mut ping_seq = 0u32;
    let mut last_recovery = start - Duration::from_secs(1);
    let mut window = ReceiveWindow::default();
    let mut video_codec = "-";
    let mut stall = VideoStall::default();
    let mut first_picture = false;
    rcremote::info!("video_receiver_started video_session=0x{video_session:08x} transport={}", u8::from(direct));

    let mut reason = loop {
        if util::is_shutdown() {
            break tr!("程序退出", "Application exited").into();
        }
        if last_ping.elapsed() >= PING_INTERVAL {
            last_ping = Instant::now();
            ping_seq = ping_seq.wrapping_add(1) & REGULAR_PING_MASK;
            pings.sent(ping_seq, last_ping);
            out.send(MsgType::Ping, u64::from(ping_seq).to_le_bytes().to_vec());
        }
        if !separated {
            transfers.stop_download(&out, events, event_session, |job| job.timeout(Instant::now()));
        }
        if report.elapsed() >= Duration::from_secs(2) {
            let elapsed = report.elapsed();
            let rtt = pings.latest(Instant::now());
            video.tune_stream_credit(out.target_fps.load(Ordering::Relaxed).clamp(1, 120));
            let fps = (window.frames as f64 / elapsed.as_secs_f64()).round() as u32;
            let kbps = (window.bytes as f64 * 0.008 / elapsed.as_secs_f64()).round() as u32;
            let input = std::mem::take(&mut *out.sent.lock().unwrap());
            let merged = out.merged.swap(0, Ordering::Relaxed);
            rcremote::info!("[client:{session:016x}] receive window_ms={} frames={} fps={fps} kbps={kbps} rtt_ms={} quic_rtt_ms={} codec={video_codec} invalid={} replaced={} gap_recoveries={} receive_ms={} decode_wait_ms={} decode_ms={} inputs={} mouse_moves={} merged_moves={merged} input_queue_ms={} input_write_ms={}",
                elapsed.as_millis(), window.frames, rtt.map_or("-".into(), |ms: u32| ms.to_string()), video.rtt().as_millis(),
                window.invalid, window.replaced_frames, window.gap_recoveries, window.quic_read, window.decode_wait, window.decode,
                input.queue.count(), input.moves, input.queue, input.write);
            rcremote::info!("[client:{session:016x}] receive_p90_p99_ms assembly={} decode_wait={} decode={} input_queue={} input_write={}",
                window.quic_read.tails(), window.decode_wait.tails(), window.decode.tails(), input.queue.tails(), input.write.tails());
            let codec = out.modes.wire.load(Ordering::Acquire);
            let request = out.video_codec_request.load(Ordering::Acquire);
            rcremote::info!("video_receive video_session=0x{video_session:08x} codec={codec} request={request} epoch={video_epoch} packets={} keyframe={} frames={} buffered={} rejected={} invalid={} recoveries={} replaced={} bytes={} quic_rtt_ms={} assembly_us={} decode_wait_us={} decode_us={} needs_keyframe={}",
                window.packets, window.keyframes, window.frames, window.buffered, window.rejected, window.invalid,
                window.gap_recoveries, window.replaced_frames, window.bytes, video.rtt().as_millis(),
                window.quic_read.average_us().unwrap_or(0), window.decode_wait.average_us().unwrap_or(0),
                window.decode.average_us().unwrap_or(0), window.needs_keyframe);
            emit(
                events,
                NetEvent::Stat {
                    fps,
                    kbps,
                    rtt,
                    sample_codec: video_codec,
                    sample_target: out.target_fps.load(Ordering::Relaxed),
                    quic_rtt_ms: video.rtt().as_millis().min(u128::from(u32::MAX)) as u32,
                    discarded: window.replaced_frames.saturating_add(window.invalid).min(u64::from(u32::MAX)) as u32,
                    quic_read_us: window.quic_read.average_us(),
                    decode_us: window.decode.average_us(),
                },
            );
            window = ReceiveWindow::default();
            report = Instant::now();
        }

        let now = Instant::now();
        let (selection, wire, request) = {
            let selection = out.video_codec.lock().unwrap();
            (*selection, out.modes.wire.load(Ordering::Acquire), out.video_codec_request.load(Ordering::Acquire))
        };
        if let Some((elapsed, attempt)) = stall.stalled(request, now).zip(selection.attempt()) {
            stall.reset();
            emit(events, NetEvent::Error(DECODE_RECOVERY.into()));
            if decoder.try_staged_output(wire) {
                last_h264 = None;
                last_recovery = now;
                out.send(MsgType::RequestKeyFrame, Vec::new());
                rcremote::warn2!("video_stall_retry_readback video_session=0x{video_session:08x} codec={wire} request={request} epoch={video_epoch} elapsed_ms={}", elapsed.as_millis());
            } else if out.fallback_video(Some(attempt), None, true, events, true) {
                last_h264 = None;
                decoder.discard_h264();
                rcremote::warn2!("video_stall_fallback video_session=0x{video_session:08x} codec={wire} request={request} epoch={video_epoch} elapsed_ms={} next={}", elapsed.as_millis(), out.modes.wire.load(Ordering::Acquire));
            }
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        decoder.set_surface_formats(out.gpu_surface_formats.load(Ordering::Acquire));
        #[cfg(windows)]
        if out.reset_picture.swap(false, Ordering::AcqRel) {
            presentation.invalidate();
            presentation.clear_sink(&out);
            decoder.reset_stream();
            last_h264 = None;
            first_picture = false;
            stall.reset();
            out.send(MsgType::RequestKeyFrame, Vec::new());
            rcremote::info!("video_manual_recovery video_session=0x{video_session:08x} epoch={video_epoch}");
        }
        #[cfg(windows)]
        if decoder.set_gpu_enabled(out.gpu_decode_enabled.load(Ordering::Acquire)) {
            presentation.invalidate();
            presentation.clear_sink(&out);
            last_h264 = None;
        }
        if last_h264.as_ref().is_some_and(|(_, attempt)| out.video_codec.lock().unwrap().attempt() != Some(*attempt)) {
            decoder.discard_h264();
            presentation.damage.clear();
            #[cfg(windows)]
            if presentation.sink_source.is_some_and(|(h264, _)| h264) {
                presentation.clear_sink(&out);
            }
            last_h264 = None;
        }
        if let Some((begin, attempt)) = last_h264.as_ref().filter(|_| decoder.readback_wake_at().is_some_and(|at| now >= at)) {
            let attempt = *attempt;
            match decoder.poll_readback(now) {
                Ok(Decoded::Frame(pixels)) => {
                    if let Some(id) = decoder.output_frame_id {
                        let frame = ready_frame(begin, pixels, session, video_epoch, id, Vec::new());
                        if let Some(replaced) = out.submit_h264(attempt, &mut presentation, frame, events, frame_wake) {
                            stall.reset();
                            if !std::mem::replace(&mut first_picture, true) {
                                rcremote::info!("video_first_picture_readback video_session=0x{video_session:08x} codec={} request={request} epoch={video_epoch} frame_id={id}", begin.video_codec().unwrap_or(0));
                            }
                            window.frames += 1;
                            video_codec = codec_label(begin);
                            window.replaced_frames += u64::from(replaced);
                        }
                    }
                }
                Ok(Decoded::HardwareNeedsKeyframe | Decoded::NeedsKeyframe) => {
                    presentation.damage.clear();
                    #[cfg(windows)]
                    presentation.clear_sink(&out);
                    last_recovery = now;
                    out.send(MsgType::RequestKeyFrame, Vec::new());
                }
                Err(_) => {
                    decoder.reset();
                    presentation.damage.clear();
                    let failed_codec = codec_label(begin);
                    last_h264 = None;
                    if out.fallback_h264(Some(attempt), true, events) {
                        #[cfg(windows)]
                        presentation.clear_sink(&out);
                        rcremote::warn2!("[client:{session:016x}] video_decoder_unavailable codec={failed_codec} stage=readback");
                    }
                }
                Ok(Decoded::Buffered) => {}
            }
            window.decode.record(now.elapsed());
        }

        let mut packet = prefer_video.then(|| take_video(&mut video, &mut waiting_video, video_epoch)).flatten();
        let control = if packet.is_some() {
            None
        } else {
            // A held future-epoch packet needs ScreenInfo on the control stream.
            let received = if video_epoch != 0 && waiting_video.is_none() {
                video.with_control_deadline(last_h264.as_ref().and_then(|_| decoder.readback_wake_at()), || reader.recv())
            } else {
                reader.recv()
            };
            match received {
                Ok(Some(frame)) => Some(frame),
                Ok(None) if last_rx.elapsed() > Duration::from_secs(30) => {
                    break tr!("与被控端失联（30 秒无响应）", "Lost connection to the remote device after 30 seconds").into()
                }
                Ok(None) => {
                    packet = take_video(&mut video, &mut waiting_video, video_epoch);
                    None
                }
                Err(error) => break error.to_string(),
            }
        };
        if let Some(packet) = packet {
            prefer_video = false;
            if blocked_epoch == Some(packet.epoch) {
                continue;
            }
            let b = &packet.begin;
            if codec_epochs && !b.is_video() {
                let request = out.video_codec_request.load(Ordering::Acquire);
                let codec = out.modes.wire.load(Ordering::Acquire);
                if request != 0
                    && (matches!(codec, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC | VIDEO_CODEC_AV1 | VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444)
                        || confirmed_codec_epoch != Some((request, codec, packet.epoch)))
                {
                    continue;
                }
            }
            if decoder.last_packet.is_some_and(|last| {
                let advance = b.frame_id.wrapping_sub(last);
                advance == 0 || advance >= 0x8000_0000
            }) {
                continue;
            }
            #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
            if b.is_video() {
                // Recover even if a peer sends H.264 without a codec request.
                let now = Instant::now();
                if last_unsupported_h264.is_none_or(|last| now - last >= Duration::from_secs(1)) {
                    last_unsupported_h264 = Some(now);
                    out.select_video_codec(VIDEO_CODEC_DESKTOP);
                }
                continue;
            }
            let h264_attempt = if b.is_video() {
                // Reject streams whose receive began before the new selection.
                let received_at = packet.assembled_at - packet.assembled_in;
                let (selection, codec, request) = {
                    let selection = out.video_codec.lock().unwrap();
                    (*selection, out.modes.wire.load(Ordering::Acquire), out.video_codec_request.load(Ordering::Acquire))
                };
                if !matches_video_selection(b, codec, request, packet.epoch, codec_epochs, confirmed_codec_epoch) {
                    if window.rejected == 0 {
                        let (confirmed_request, _, confirmed_epoch) = confirmed_codec_epoch.unwrap_or((0, 0, 0));
                        rcremote::warn2!("video_selection_mismatch video_session=0x{video_session:08x} codec={codec} next={} request={request} epoch={} confirmed_request={confirmed_request} confirmed_epoch={confirmed_epoch} frame_id={} keyframe={}",
                            b.video_codec().unwrap_or(0), packet.epoch, b.frame_id, u8::from(b.is_keyframe()));
                    }
                    window.rejected += 1;
                    continue;
                }
                let Some(attempt) = selection.attempt_at(received_at) else {
                    window.rejected += 1;
                    continue;
                };
                if matches!(codec, VIDEO_CODEC_HEVC | VIDEO_CODEC_AV1 | VIDEO_CODEC_H264) {
                    stall.input(request, Instant::now());
                }
                video_codec = codec_label(b);
                if b.is_keyframe() {
                    rcremote::info!("video_keyframe_received video_session=0x{video_session:08x} codec={codec} request={request} epoch={} frame_id={} width={} height={} bytes={} assembly_us={}",
                        packet.epoch, b.frame_id, b.width, b.height, packet.payload().len(), packet.assembled_in.as_micros());
                }
                if last_h264.as_ref().is_some_and(|(_, previous)| *previous != attempt) {
                    decoder.discard_h264();
                    presentation.damage.clear();
                    #[cfg(windows)]
                    presentation.clear_sink(&out);
                }
                Some(attempt)
            } else {
                None
            };
            let payload = packet.payload();
            window.packets += 1;
            window.keyframes += u64::from(b.is_keyframe());
            // The packet timer covers QUIC read_to_end, including receive wait.
            window.quic_read.record(packet.assembled_in);
            window.bytes += payload.len() as u64;
            let started = Instant::now();
            window.decode_wait.record(started.saturating_duration_since(packet.assembled_at));
            last_h264 = h264_attempt.map(|attempt| (b.clone(), attempt));
            let result = decoder.decode(&packet);
            window.decode.record(started.elapsed());
            if let Ok(Decoded::Frame(pixels)) = result {
                if let Some(id) = decoder.output_frame_id {
                    let frame = ready_frame(b, pixels, session, video_epoch, id, packet.tiles);
                    let replaced = if let Some(attempt) = h264_attempt {
                        let Some(replaced) = out.submit_h264(attempt, &mut presentation, frame, events, frame_wake) else { continue };
                        stall.reset();
                        if !std::mem::replace(&mut first_picture, true) {
                            rcremote::info!("video_first_picture video_session=0x{video_session:08x} codec={} request={request} epoch={video_epoch} frame_id={id}", b.video_codec().unwrap_or(0));
                        }
                        video_codec = codec_label(b);
                        replaced
                    } else {
                        video_codec = codec_label(b);
                        let wire = out.modes.wire.load(Ordering::Acquire);
                        let active = match (wire, video_codec) {
                            (VIDEO_CODEC_RAW, "raw") => VIDEO_CODEC_RAW,
                            (VIDEO_CODEC_LOSSLESS, "raw" | "lossless") => VIDEO_CODEC_LOSSLESS,
                            _ => VIDEO_CODEC_DESKTOP,
                        };
                        out.modes.active.store(active, Ordering::Release);
                        let (replaced, _frame) = presentation.submit(frame, events, frame_wake);
                        #[cfg(windows)]
                        presentation.notify_sink(&out, &_frame);
                        replaced
                    };
                    window.frames += 1;
                    window.replaced_frames += u64::from(replaced);
                }
            } else if matches!(result, Ok(Decoded::HardwareNeedsKeyframe)) {
                // A decoder output change needs an IDR to rebuild references.
                presentation.damage.clear();
                #[cfg(windows)]
                presentation.clear_sink(&out);
                last_recovery = Instant::now();
                out.send(MsgType::RequestKeyFrame, Vec::new());
                rcremote::warn2!("video_decoder_requested_keyframe video_session=0x{video_session:08x} codec={} request={request} epoch={video_epoch} frame_id={}", b.video_codec().unwrap_or(0), b.frame_id);
                window.needs_keyframe += 1;
            } else if matches!(result, Ok(Decoded::Buffered)) {
                window.buffered += 1;
            } else {
                window.needs_keyframe += u64::from(matches!(result, Ok(Decoded::NeedsKeyframe)));
                window.invalid += 1;
                decoder.reset();
                presentation.damage.clear();
                if matches!(result, Err(DecodeError::HardwareUnavailable)) {
                    last_h264 = None;
                    if let Some(attempt) = h264_attempt {
                        if out.fallback_h264(Some(attempt), true, events) {
                            #[cfg(windows)]
                            presentation.clear_sink(&out);
                            rcremote::warn2!("[client:{session:016x}] video_decoder_unavailable codec={} stage=packet", codec_label(b));
                        }
                    }
                } else if last_recovery.elapsed() >= Duration::from_secs(1) {
                    if let Err(DecodeError::BadFrame(error)) = result {
                        rcremote::warn2!("video_frame_rejected video_session=0x{video_session:08x} codec={} request={request} epoch={video_epoch} frame_id={} keyframe={} error={error}",
                            b.video_codec().unwrap_or(0), b.frame_id, u8::from(b.is_keyframe()));
                    }
                    last_recovery = Instant::now();
                    out.send(MsgType::RequestKeyFrame, Vec::new());
                }
            }
            continue;
        }
        if video_epoch != 0 && blocked_epoch != Some(video_epoch) && video.take_session_recovery(video_session) {
            window.gap_recoveries += 1;
            if matches!(wire, VIDEO_CODEC_HEVC | VIDEO_CODEC_AV1) {
                stall.input(request, Instant::now());
                // The queue drained every usable packet before asking for a
                // new keyframe. Let the decoder finish any pending output.
            } else {
                // A gap breaks decoder references, but the last decoded frame
                // still belongs to this screen epoch and can stay on screen.
                decoder.reset();
                presentation.damage.clear();
            }
            last_recovery = Instant::now();
            out.send(MsgType::RequestKeyFrame, Vec::new());
        }
        let Some(f) = control else { continue };
        prefer_video = true;
        last_rx = Instant::now();
        if f.uses_bulk_stream() {
            if !separated {
                bulk::dispatch(f, &out, transfers, clipboard, events, event_session);
            }
            continue;
        }
        match MsgType::from_u16(f.msg_type) {
            Some(MsgType::VideoCodec) => match f.payload.as_slice() {
                [VIDEO_CODEC_EPOCH, 0] => {
                    codec_epochs = true;
                    if !out.peer_accepts_video_decoder_caps.swap(true, Ordering::AcqRel) {
                        out.report_video_decoders();
                    }
                }
                [VIDEO_CODEC_EPOCH, codec, a, b, c, d] if codec_epochs => {
                    let epoch = u32::from_le_bytes([*a, *b, *c, *d]);
                    confirmed_codec_epoch = Some((f.seq, *codec, epoch));
                    rcremote::info!("video_epoch_confirmed video_session=0x{video_session:08x} codec={codec} request={} epoch={epoch}", f.seq);
                }
                [id] if out.modes.advertise(*id,direct) => {
                    if matches!(*id, VIDEO_CODEC_AV1 | VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444)
                        && !out.peer_accepts_video_decoder_caps.swap(true, Ordering::AcqRel)
                    {
                        out.report_video_decoders();
                    }
                    emit(events, NetEvent::HardwareVideoAvailable);
                }
                [VIDEO_CODEC_DESKTOP] => {
                    let host_request = (codec_epochs || f.seq != 0).then_some(f.seq);
                    if host_request.is_none_or(|id| id == out.video_codec_request.load(Ordering::Acquire))
                        && out.modes.wire.load(Ordering::Acquire) == VIDEO_CODEC_RAW
                    {
                        out.modes.fallback();
                    }
                    if out.fallback_video(None, host_request, blocked_epoch != Some(video_epoch), events, false) {
                        #[cfg(windows)]
                        presentation.clear_sink(&out);
                    }
                }
                _ => {}
            },
            Some(MsgType::DisplayModes) => {
                if let Ok(modes) = crate::display::DisplayModes::read(&f.payload) {
                    emit(events, NetEvent::DisplayModes(modes));
                }
            }
            Some(MsgType::WindowList) if f.seq == 0 && f.payload.is_empty() => {
                emit(events, NetEvent::WindowModeAvailable);
            }
            Some(MsgType::WindowWorkspace) if f.seq == 0 && f.payload.is_empty() && !workspace_attempted => {
                workspace_attempted = true;
                out.send_tagged(MsgType::WindowWorkspace, 0, Vec::new());
                if let Ok((reader, writer)) = reader.open_window_workspace(true) {
                    let events = events.clone();
                    emit(&events, NetEvent::WindowWorkspaceAvailable(true));
                    std::thread::spawn(move || {
                        crate::window_workspace::receive(reader, writer, |latest| emit(&events, NetEvent::WindowPictures(latest)));
                        emit(&events, NetEvent::WindowWorkspaceAvailable(false));
                    });
                }
            }
            Some(MsgType::WindowWorkspace) if f.seq != 0 && f.payload.as_slice() == [0] => {
                emit(events, NetEvent::WindowWorkspaceRejected(f.seq));
            }
            Some(MsgType::WindowList) if f.seq == 1 => {
                let mut reader = Reader::new(&f.payload);
                if let Ok(count @ 0..=96) = reader.u16() {
                    let windows = (0..count).map(|_| Ok((reader.u32()?, reader.str()?)))
                        .collect::<Result<Vec<_>, String>>();
                    if let Ok(windows) = windows {
                        if reader.remaining() == 0 {
                            emit(events, NetEvent::RemoteWindows(windows));
                        }
                    }
                }
            }
            Some(MsgType::WindowSurface) => {
                let mut reader = Reader::new(&f.payload);
                if let (Ok(request), Ok(title)) = (reader.u32(), reader.str()) {
                    emit(events, NetEvent::WindowSurface { request, epoch: f.seq, title });
                }
            }
            Some(MsgType::ScreenInfo) => {
                let mut r = Reader::new(&f.payload);
                if let (Ok(w), Ok(h), Ok(_), Ok(monitor)) = (r.u16(), r.u16(), r.u8(), r.u16()) {
                    video_epoch = f.seq;
                    stall.reset();
                    presentation.invalidate();
                    #[cfg(windows)]
                    presentation.clear_sink(&out);
                    decoder.reset_stream();
                    last_h264 = None;
                    first_picture = false;
                    video_codec = "-";
                    out.modes.active.store(VIDEO_CODEC_DESKTOP, Ordering::Release);
                    let monitors = r.u8().unwrap_or(1) as usize;
                    caret.lock().unwrap().set_viewport([w.into(), h.into()], monitors, r);
                    rcremote::info!("video_screen video_session=0x{video_session:08x} epoch={video_epoch} monitor={monitor} count={monitors} width={w} height={h}");
                    emit(
                        events,
                        NetEvent::ScreenInfo {
                            w: w.into(),
                            h: h.into(),
                            monitor: monitor as u8,
                            monitors,
                        },
                    );
                }
            }
            Some(MsgType::ImeCaret) => {
                let updated = caret.lock().unwrap().update(f.seq, &f.payload);
                if updated {
                    if let Some(wake) = WAKE.get() {
                        wake();
                    }
                }
            }
            Some(MsgType::WindowCursor) => {
                let repaint = out.window_cursor.lock().unwrap().update(f.seq, &f.payload);
                if let Some(viewport) = repaint {
                    crate::gui::wake_viewport(viewport);
                }
            }
            Some(MsgType::Pong) => pings.pong(f.seq, Instant::now()),
            Some(MsgType::Ping) => out.send(MsgType::Pong, util::now_ms().to_le_bytes().to_vec()),
            Some(MsgType::AudioData) => {
                let audio = audio.lock().unwrap();
                if let Some(selected) = audio.as_ref().filter(|selected| selected.id == f.seq) {
                    if f.payload.len() <= 128 * 1024 + 4 {
                        let _ = selected.packets.try_send(f.payload);
                    }
                }
            }
            Some(MsgType::AudioMode) if f.payload == [0] => {
                emit(
                    events,
                    NetEvent::AudioFailed {
                        session: event_session,
                        id: f.seq,
                        message: tr!("被控端无法捕获系统声音", "The remote device cannot capture system audio"),
                    },
                );
            }
            Some(MsgType::Stat) => {
                if let Some(event) = parse_server_stat(&f.payload) {
                    emit(events, event);
                }
            }
            Some(MsgType::DesktopAvailable) => {
                if let [available @ 0..=1] = f.payload.as_slice() {
                    if *available == 0 {
                        stall.reset();
                        blocked_epoch = Some(video_epoch);
                        decoder.reset_stream();
                        last_h264 = None;
                        presentation.invalidate();
                        #[cfg(windows)]
                        presentation.clear_sink(&out);
                    } else if blocked_epoch == Some(video_epoch) {
                        blocked_epoch = None;
                        out.send(MsgType::RequestKeyFrame, Vec::new());
                    }
                    emit(events, NetEvent::DesktopAvailable(*available == 1));
                }
            }
            Some(MsgType::HostUpdating) => {
                if let [active] = f.payload.as_slice() {
                    if *active <= 1 {
                        emit(events, NetEvent::HostUpdating(*active == 1));
                    }
                }
            }
            Some(MsgType::DesktopPauseHint) => {
                match f.payload.as_slice() {
                    // [0, label]: the host is streaming a Winlogon secure desktop
                    // through its SYSTEM bridge. The picture is live; label it.
                    [0, label @ 1..=3] => emit(events, NetEvent::SecureDesktop(*label)),
                    [0, 0] => emit(events, NetEvent::SecureDesktop(0)),
                    // [uac]: the host cannot capture; a UAC prompt may be present.
                    [uac @ 0..=1] if blocked_epoch.is_some() => {
                        emit(events, NetEvent::DesktopPauseHint(*uac == 1));
                    }
                    _ => {}
                }
            }
            Some(MsgType::Error) => {
                if f.seq != 0 {
                    // A failed host write must be retransmitted on the next paste.
                    let _ = out.cached_image_transfer.compare_exchange(
                        f.seq, 0, Ordering::AcqRel, Ordering::Acquire,
                    );
                }
                if let Ok(message) = Reader::new(&f.payload).str() {
                    emit(events, NetEvent::Error(message));
                }
            }
            Some(MsgType::Disconnect) => break tr!("被控端主动断开", "The remote device disconnected").into(),
            _ => {}
        }
    };

    transfers.cancel.store(true, Ordering::Release);
    out.close();
    #[cfg(windows)]
    presentation.clear_sink(&out);
    reader.shutdown();
    if let Some(thread) = bulk_thread {
        let _ = thread.join();
    }
    #[cfg(windows)]
    {
        *out.incoming_clipboard_files.lock().unwrap() = clip_files::Incoming::default();
    }
    *transfers.download.lock().unwrap() = DownloadState::default();
    audio.lock().unwrap().take();
    let write_result = write_thread.join();
    if disconnecting.load(Ordering::Acquire) {
        reason = tr!("主控端主动断开", "The controller disconnected").into();
    } else if let Ok(Err(error)) = write_result {
        reason = error;
    }
    rcremote::info!(
        "[client:{session:016x}] disconnected seconds={:.1} frames={} reason={reason}",
        start.elapsed().as_secs_f64(), presentation.frames,
    );
    reason
}

fn download_frame(
    active: &mut Option<IncomingFile>,
    out: &Outbox,
    kind: MsgType,
    frame: Frame,
) -> Option<String> {
    let file = active.as_mut().filter(|job| job.id == frame.seq)?;
    let id = file.id;
    match kind {
        MsgType::FilePreparing => {
            let DownloadPhase::Preparing { checked } = &mut file.phase else {
                return None;
            };
            let bytes = u64::from_le_bytes(frame.payload.as_slice().try_into().ok()?);
            if checked.is_some_and(|previous| bytes <= previous) {
                return None;
            }
            *checked = Some(bytes);
            file.last = Instant::now();
            Some(tr!(
                format!("远端正在准备文件  已校验 {bytes} 字节"),
                format!("Preparing remote file  {bytes} bytes checksummed")
            ))
        }
        MsgType::FileOffer if matches!(file.phase, DownloadPhase::Preparing { .. }) => {
            let offered = Reader::new(&frame.payload).str().ok();
            let size = if offered.as_deref() == Some(file.name.as_str()) {
                file.recv.begin(&frame.payload).ok().map(|(_, size)| size)
            } else {
                None
            };
            let message = if let Some(size) = size {
                file.phase = DownloadPhase::Receiving { size, received: 0, percent: 0 };
                file.last = Instant::now();
                tr!("正在下载文件  /  0%", "Downloading file / 0%")
            } else {
                active.take();
                tr!("无法保存下载文件，请检查写入权限及可用空间", "Could not save the download. Check permissions and free space.")
            };
            out.send_tagged(
                MsgType::FileAccept,
                id,
                transfer::response(size.is_some(), message, true),
            );
            Some(message.into())
        }
        MsgType::FileChunk => {
            if let (DownloadPhase::Receiving { size, received, percent: last_percent }, Ok(bytes)) =
                (&mut file.phase, file.recv.write_chunk(&frame.payload))
            {
                file.last = Instant::now();
                *received += bytes as u64;
                let percent = received.saturating_mul(100) / (*size).max(1);
                if percent == *last_percent {
                    return None;
                }
                *last_percent = percent;
                Some(tr!(format!("正在下载文件  /  {percent}%"), format!("Downloading file / {percent}%")))
            } else {
                active.take();
                out.send_tagged(
                    MsgType::FileResult,
                    id,
                    transfer::response(false, tr!("本机文件写入失败", "Could not write the local file"), false),
                );
                Some(tr!("本机文件写入失败", "Could not write the local file").into())
            }
        }
        MsgType::FileDone => {
            let receipt = file.recv.finish(&frame.payload);
            let saved = receipt.is_ok();
            active.take();
            let message = match receipt {
                Ok(path) => format!("{} {}", tr!("已保存到本机", "Saved locally to"), transfer::location(&path)),
                Err(_) => tr!("下载文件校验或保存失败", "Download verification or save failed").to_owned(),
            };
            out.send_tagged(
                MsgType::FileResult,
                id,
                transfer::response(saved, &message, false),
            );
            Some(message)
        }
        MsgType::FileResult => {
            let transfer::Reply::Failed(error) = transfer::reply(kind, &frame.payload) else {
                return None;
            };
            active.take();
            Some(error)
        }
        MsgType::FileCancel => {
            let mut file = active.take().unwrap();
            let message = match file.recv.cancel_checked() {
                Ok(()) => tr!("远端取消了下载", "The remote device cancelled the download"),
                Err(_) => tr!("远端取消了下载，未能删除未完成文件", "The remote device cancelled the download. The partial file could not be removed."),
            };
            Some(message.into())
        }
        _ => None,
    }
}

/// 解析中继和直连地址；格式有误时不悄悄退成另一个目标。
#[cfg(test)]
mod tests {
    use super::{
        parse_server_stat, start, Conn, Duration, HostTimings, Instant, MsgType, Mutex, NetEvent,
        Ordering, Writer,
    };
    use rcremote::session::authenticate_host;
    use rcremote::quic::Listener;
    use rcremote::transport::TransportKind;
    use std::{net::UdpSocket, sync::mpsc};

    #[cfg(windows)]
    #[test]
    fn file_paste_resends_a_stale_batch_once_and_uses_only_the_confirmed_batch() {
        use super::{clipboard_file_batch, ClipboardVersion};
        use std::cell::RefCell;

        let version = ClipboardVersion { local: 1, peer_epoch: 2 };
        let mut cached = Some((version, 3));
        let prepared = RefCell::new(Vec::new());
        let id = clipboard_file_batch(&mut cached, version, true, || Ok(4), |id| {
            prepared.borrow_mut().push(id);
            if id == 3 { Err(()) } else { Ok(()) }
        });
        assert_eq!(id, Ok(4));
        assert_eq!(*prepared.borrow(), [3, 4]);
        assert!(cached.is_some_and(|(_, id)| id == 4));

        prepared.borrow_mut().clear();
        let id = clipboard_file_batch(&mut cached, version, true, || Ok(5), |id| {
            prepared.borrow_mut().push(id);
            Err(())
        });
        assert!(id.is_err());
        assert_eq!(*prepared.borrow(), [4, 5]);
        assert!(cached.is_none());
    }

    #[test]
    fn av1_reselect_rejects_old_epochs_and_other_codecs() {
        use rcremote::codec::{FrameBegin, FrameMode};
        use rcremote::proto::{VIDEO_CODEC_AV1, VIDEO_CODEC_H264};

        let mut bytes = [0; 34];
        bytes[29] = FrameMode::Av1Key as u8;
        let av1 = FrameBegin::decode(&bytes).unwrap();
        let confirmed = Some((3, VIDEO_CODEC_AV1, 7));
        let accepts = |begin, codec, request, epoch| {
            super::matches_video_selection(begin, codec, request, epoch, true, confirmed)
        };

        assert!(accepts(&av1, VIDEO_CODEC_AV1, 3, 7));
        assert!(!accepts(&av1, VIDEO_CODEC_AV1, 4, 7));
        assert!(!accepts(&av1, VIDEO_CODEC_AV1, 3, 6));
        assert!(!accepts(&av1, VIDEO_CODEC_H264, 3, 7));
        let h264 = FrameBegin { mode: FrameMode::H264Key as u8, ..av1 };
        assert!(!accepts(&h264, VIDEO_CODEC_AV1, 3, 7));
        assert!(super::matches_video_selection(&h264, VIDEO_CODEC_H264, 0, 1, false, None));
    }

    #[test]
    fn auto_fallback_advances_and_reports_av1_decoder_before_requesting_it() {
        use super::{Command, Outbox, VideoMode, VIDEO_CODEC_AV1, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC,
            VIDEO_CODEC_DESKTOP, VIDEO_DECODER_CAPABILITIES, VIDEO_DECODER_MASK};

        let out = Outbox::default();
        let (events, _) = mpsc::channel();
        out.modes.test_caps(VIDEO_DECODER_MASK);
        out.choose(VideoMode::Auto);
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_H264);
        let h264 = out.video_codec.lock().unwrap().attempt().unwrap();
        assert!(out.fallback_video(Some(h264), None, true, &events, true));
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_HEVC);
        let hevc = out.video_codec.lock().unwrap().attempt().unwrap();
        out.queue.lock().unwrap().clear();

        assert!(out.fallback_h264(Some(hevc), true, &events));
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_AV1);
        let payloads: Vec<_> = out.queue.lock().unwrap().drain(..).filter_map(|command| match command {
            Command::Send(message) if message.kind == MsgType::VideoCodec => Some(message.payload),
            _ => None,
        }).collect();
        assert_eq!(payloads.last(), Some(&vec![VIDEO_CODEC_AV1]));
        assert_eq!(payloads[0][0], VIDEO_DECODER_CAPABILITIES);
        assert_ne!(payloads[0][1] & (1 << VIDEO_CODEC_AV1), 0);
        let av1_request = out.video_codec_request.load(Ordering::Acquire);
        assert!(!out.fallback_video(None, Some(av1_request - 1), true, &events, false));
        assert!(out.fallback_video(None, Some(av1_request), true, &events, false));
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_DESKTOP);
        out.choose(VideoMode::Auto);
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_DESKTOP);
    }

    #[test]
    fn stalled_h264_switches_to_desktop_instead_of_retrying_the_same_codec() {
        use super::{Outbox, VideoMode, VIDEO_CODEC_H264, VIDEO_CODEC_DESKTOP};
        let out = Outbox::default();
        let (events, _) = mpsc::channel();
        out.modes.test_caps(1 << VIDEO_CODEC_H264);
        out.choose(VideoMode::H264);
        let attempt = out.video_codec.lock().unwrap().attempt().unwrap();
        assert!(out.fallback_video(Some(attempt), None, true, &events, true));
        assert_eq!(out.modes.wire.load(Ordering::Acquire), VIDEO_CODEC_DESKTOP);
        assert!(out.video_codec.lock().unwrap().attempt().is_none());
    }

    #[test]
    fn h264_fallback_and_manual_reselect_only_accept_the_current_attempt() {
        use super::{codec, Command, Outbox, Presentation, VideoCodecSelection, VIDEO_CODEC_DESKTOP, VIDEO_CODEC_H264};

        let out = std::sync::Arc::new(Outbox::default());
        #[cfg(windows)]
        let (sink_events, sink_frames) = mpsc::channel();
        #[cfg(windows)]
        {
            let out_ref = std::sync::Arc::downgrade(&out);
            *out.video_sink.lock().unwrap() = Some(std::sync::Arc::new(move |frame| {
                let out = out_ref.upgrade().unwrap();
                assert!(out.video_codec.try_lock().is_ok());
                assert!(out.video_sink.try_lock().is_ok());
                sink_events.send(frame.map(|frame| frame.frame_id)).unwrap();
            }));
        }
        let (events, incoming) = mpsc::channel();
        let commands = || {
            out.queue.lock().unwrap().drain(..).map(|command| {
                let Command::Send(message) = command else { panic!("expected a video control message") };
                (message.kind, message.payload)
            }).collect::<Vec<_>>()
        };
        let codec_commands = |mode| {
            [(MsgType::VideoCodec, vec![mode]), (MsgType::RequestKeyFrame, Vec::new())]
        };
        let selection = || *out.video_codec.lock().unwrap();

        out.modes.test_caps(1 << VIDEO_CODEC_H264);
        out.choose(super::VideoMode::H264);
        let first = selection().attempt().unwrap();
        assert_eq!(commands(), codec_commands(VIDEO_CODEC_H264));
        assert!(out.fallback_h264(Some(first), true, &events));
        assert!(!out.fallback_h264(Some(first), true, &events));
        assert_eq!(selection(), VideoCodecSelection::Fallback);
        assert_eq!(commands(), codec_commands(VIDEO_CODEC_DESKTOP));
        assert!(matches!(incoming.try_recv(), Ok(NetEvent::HardwareVideoFallback)));
        assert!(incoming.try_recv().is_err());

        out.choose(super::VideoMode::H264);
        let retry = selection().attempt().unwrap();
        assert_eq!(selection(), VideoCodecSelection::Starting(retry));
        assert_eq!(commands(), codec_commands(VIDEO_CODEC_H264));
        assert!(selection().attempt_at(first).is_none());
        assert!(!out.fallback_h264(Some(first), true, &events));

        let mut presentation = Presentation::new();
        let make_frame = || super::ready_frame(
            &codec::FrameBegin {
                frame_id: 1,
                width: 1,
                height: 1,
                stride: 4,
                fmt: codec::FMT_BGRA,
                chunks: 0,
                comp: 0,
                crc: 0,
                monitor: 0,
                ts_ms: 0,
                mode: codec::FrameMode::H264Key as u8,
                tile: codec::TILE as u16,
                tile_count: 0,
            },
            super::FramePixels::Cpu(std::sync::Arc::new(vec![0, 0, 0, 255])), 1, 1, 1, Vec::new(),
        );
        // A late decode or readback from before the reselect must never publish.
        assert_eq!(out.submit_h264(first, &mut presentation, make_frame(), &events, None), None);
        assert_eq!(out.submit_h264(retry, &mut presentation, make_frame(), &events, None), Some(false));
        assert_eq!(selection(), VideoCodecSelection::H264(retry));
        assert!(matches!(incoming.try_recv(), Ok(NetEvent::Frame(_))));
        #[cfg(windows)]
        {
            assert_eq!(sink_frames.try_recv(), Ok(Some(1)));
            assert!(sink_frames.try_recv().is_err());
            presentation.clear_sink(&out);
            assert_eq!(sink_frames.try_recv(), Ok(None));
        }

        // Losing the first UI notification must not strand the shared slot.
        presentation.submit(make_frame(), &events, None);
        assert!(incoming.try_recv().is_err());
        presentation.notified = Some(std::time::Instant::now() - Duration::from_secs(2));
        presentation.submit(make_frame(), &events, None);
        let Ok(NetEvent::Frame(slot)) = incoming.try_recv() else { panic!("missing viewport retry") };
        assert!(std::sync::Arc::ptr_eq(&slot, &presentation.latest));
        presentation.invalidate();
        assert!(slot.lock().unwrap().is_none());

        // The host has already switched codecs. While paused, wait for the
        // existing desktop-resume path to request an independent frame.
        assert!(out.fallback_h264(None, false, &events));
        assert!(commands().is_empty());
        assert!(matches!(incoming.try_recv(), Ok(NetEvent::HardwareVideoFallback)));
        out.choose(super::VideoMode::H264);
        assert_eq!(commands(), codec_commands(VIDEO_CODEC_H264));
        out.modes.test_caps(0);
        out.choose(super::VideoMode::Auto);
        assert_eq!(selection(), VideoCodecSelection::Desktop);
        assert_eq!(commands(), codec_commands(VIDEO_CODEC_DESKTOP));
    }

    #[test]
    fn server_stat_accepts_legacy_payloads() {
        let mut payload = Writer::new();
        payload.u64(180).u64(350_000).u32(60).u32(8500).u8(1).u64(3).u32(20_000);
        assert!(parse_server_stat(&payload.buf[..23]).is_none());
        for (length, expected) in [
            (24, (false, 0, None)),
            (25, (true, 0, None)),
            (33, (true, 3, None)),
            (37, (true, 3, Some(20_000))),
        ] {
            let Some(NetEvent::ServerStat { fps, kbps, limited, dropped, bitrate_cap, timings }) =
                parse_server_stat(&payload.buf[..length])
            else {
                panic!("missing legacy Stat");
            };
            assert_eq!((fps, kbps), (60, 8500));
            assert_eq!((limited, dropped, bitrate_cap), expected);
            assert_eq!(timings, HostTimings::default());
        }
    }

    #[test]
    fn server_stat_decodes_supported_timing_tail_without_requiring_it() {
        let mut payload = Writer::new();
        payload.u64(180).u64(350_000).u32(60).u32(8500).u8(1).u64(0).u32(20_000);
        let legacy = payload.buf.clone();
        HostTimings::default().write_stat_tail(&mut payload);
        assert_eq!(payload.buf, legacy);

        let samples = HostTimings {
            capture_us: Some(1800),
            encode_us: Some(2500),
            enqueue_us: Some(0),
            confirm_us: None,
            capture_fps_tenths: Some(171),
            display_hz: Some(17),
        };
        samples.write_stat_tail(&mut payload);
        assert!(payload.buf.starts_with(&legacy));
        let complete = payload.finish();
        let mut unknown_version = complete.clone();
        unknown_version[legacy.len()] = 2;
        for (bytes, expected) in [
            (complete.as_slice(), samples),
            (&complete[..complete.len() - 1], HostTimings::default()),
            (unknown_version.as_slice(), HostTimings::default()),
        ] {
            let Some(NetEvent::ServerStat { fps, kbps, limited, dropped, bitrate_cap, timings }) =
                parse_server_stat(bytes)
            else {
                panic!("missing Stat with timing tail");
            };
            assert_eq!((fps, kbps, limited, dropped, bitrate_cap), (60, 8500, true, 0, Some(20_000)));
            assert_eq!(timings, expected);
        }
    }

    #[test]
    fn verified_device_identity_precedes_connected_and_keeps_its_lease() {
        use rcremote::session::{authenticate_host_with_identity, DeviceKey};

        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "LOCAL-TEST-TOKEN";
        let timeout = Duration::from_secs(5);
        let key = DeviceKey::from_seed(&[42; 32]).unwrap();
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(addr.to_string(), token.into(), true, events_tx);
        let (transport, _) = listener.accept(timeout).unwrap().establish(TransportKind::Direct).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        assert!(matches!(events_rx.recv_timeout(timeout).unwrap(), NetEvent::Connecting(_)));

        authenticate_host_with_identity(&mut host, &Mutex::new(token.into()), true, || Ok(&key), |_| Ok(()))
            .unwrap()
            .unwrap();
        let expected = key.public_key();
        assert!(matches!(
            events_rx.recv_timeout(timeout).unwrap(),
            NetEvent::DeviceIdentified(id) if id == expected
        ));
        assert!(matches!(
            events_rx.recv_timeout(timeout).unwrap(),
            NetEvent::Connected(TransportKind::Direct, _)
        ));
        assert!(super::device::register(expected, super::Direction::Inbound).is_err());

        handle.disconnect();
        wait_event(&events_rx, timeout, |event| {
            assert!(!matches!(event, NetEvent::DeviceIdentified(_)));
            matches!(event, NetEvent::Disconnected(_))
        });
        assert!(super::device::register(expected, super::Direction::Inbound).is_ok());
    }

    #[test]
    fn local_disconnect_completes_while_peer_remains_open() {
        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "LOCAL-TEST-TOKEN";
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(addr.to_string(), token.into(), true, events_tx);
        let (transport, _) = listener.accept(Duration::from_secs(3)).unwrap().establish(TransportKind::Direct).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        authenticate_host(&mut host, &Mutex::new(token.into()), true).unwrap();
        let timeout = Duration::from_secs(5);
        let deadline = Instant::now() + timeout;
        loop {
            match events_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                NetEvent::Connected(..) => break,
                NetEvent::Connecting(_) => {}
                _ => panic!("expected connection to finish"),
            }
        }
        let ping = host.recv_timeout(timeout).unwrap().unwrap();
        assert_eq!(ping.msg_type, MsgType::Ping as u16);

        let text: Vec<_> = "你好𠮷".encode_utf16().collect();
        handle.send_text(&text);
        let input = host.recv_timeout(timeout).unwrap().unwrap();
        assert_eq!(input.msg_type, MsgType::KeyEvent as u16);
        let mut payload = super::Reader::new(&input.payload);
        assert_eq!(payload.u8().unwrap(), 1);
        assert_eq!(payload.u32().unwrap() as usize, text.len() * 2);
        for unit in text {
            assert_eq!(payload.u16().unwrap(), unit);
        }
        assert_eq!(payload.remaining(), 0);

        handle.disconnect();
        let disconnect = host.recv_timeout(timeout).unwrap().unwrap();
        assert_eq!(disconnect.msg_type, MsgType::Disconnect as u16);
        let deadline = Instant::now() + timeout;
        loop {
            match events_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                NetEvent::Disconnected(_) => break,
                NetEvent::Stat { .. } => {}
                _ => panic!("expected local disconnect to finish"),
            }
        }
        assert!(handle.out.closed.load(Ordering::Acquire));
    }

    #[test]
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    fn quic_av1_negotiates_and_recovers_to_desktop_after_decode_rejection() {
        use super::{VideoMode, VIDEO_CODEC_AV1, VIDEO_CODEC_DESKTOP, VIDEO_CODEC_EPOCH,
            VIDEO_DECODER_CAPABILITIES, VIDEO_DECODER_MASK};
        use rcremote::{codec, proto::Frame, util};

        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let timeout = Duration::from_secs(5);
        let token = "LOCAL-TEST-TOKEN";
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(listener.local_addr().unwrap().to_string(), token.into(), true, events_tx);
        handle.out.modes.test_local_caps(VIDEO_DECODER_MASK);
        #[cfg(windows)]
        handle.out.gpu_decode_enabled.store(true, Ordering::Release);
        let (transport, _) = listener.accept(timeout).unwrap().establish(TransportKind::Direct).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        authenticate_host(&mut host, &Mutex::new(token.into()), true).unwrap();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::Connected(..)));
        assert_eq!(handle.mode_support(VideoMode::Av1), (true, false));
        let (mut control, mut writer) = host.into_split();
        let sender = writer.video_sender().unwrap();

        let mut recv_codec = || {
            let deadline = Instant::now() + timeout;
            loop {
                let frame = control.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap().unwrap();
                if frame.msg_type == MsgType::VideoCodec as u16 {
                    break frame;
                }
            }
        };
        writer.send(&Frame::new(MsgType::VideoCodec, 0, vec![VIDEO_CODEC_EPOCH, 0])).unwrap();
        writer.send(&Frame::new(MsgType::VideoCodec, 0, vec![VIDEO_CODEC_AV1])).unwrap();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::HardwareVideoAvailable));
        assert_eq!(handle.mode_support(VideoMode::Av1), (true, true));
        assert_eq!(recv_codec().payload, [VIDEO_DECODER_CAPABILITIES, VIDEO_DECODER_MASK]);

        handle.set_video_mode(VideoMode::Auto);
        assert_eq!(recv_codec().payload, [VIDEO_DECODER_CAPABILITIES, VIDEO_DECODER_MASK]);
        let av1 = recv_codec();
        assert_eq!(av1.payload, [VIDEO_CODEC_AV1]);
        assert_ne!(av1.seq, 0);

        let mut announce_epoch = |request, codec, epoch: u32| {
            let mut confirmation = vec![VIDEO_CODEC_EPOCH, codec];
            confirmation.extend_from_slice(&epoch.to_le_bytes());
            writer.send(&Frame::new(MsgType::VideoCodec, request, confirmation)).unwrap();
            let mut screen = Writer::new();
            screen.u16(1).u16(1).u8(0).u16(0).u8(0);
            writer.send(&Frame::new(MsgType::ScreenInfo, epoch, screen.finish())).unwrap();
            wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::ScreenInfo { .. }));
        };
        let send_picture = |mode: codec::FrameMode, epoch, frame_id, payload: &[u8]| {
            let begin = codec::FrameBegin {
                frame_id,
                width: 1,
                height: 1,
                stride: 4,
                fmt: codec::FMT_BGRA,
                chunks: 0,
                comp: 0,
                crc: util::crc32(payload),
                monitor: 0,
                ts_ms: 0,
                mode: mode as u8,
                tile: if mode == codec::FrameMode::Full { codec::TILE as u16 } else { 0 },
                tile_count: 0,
            };
            assert!(sender.send(epoch, &begin, &[], payload, timeout, true).unwrap().delivered);
        };
        announce_epoch(av1.seq, VIDEO_CODEC_AV1, 1);
        // The header passes the transport checks, but 1x1 fails decoder size validation
        // before touching a native decoder or the local desktop.
        send_picture(codec::FrameMode::Av1Key, 1, 1, &[1]);
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::HardwareVideoFallback));
        assert!(handle.video_mode_failed(VideoMode::Av1));
        let desktop = recv_codec();
        assert_eq!(desktop.payload, [VIDEO_CODEC_DESKTOP]);
        assert_ne!(desktop.seq, av1.seq);

        announce_epoch(desktop.seq, VIDEO_CODEC_DESKTOP, 2);
        send_picture(codec::FrameMode::Full, 2, 2, &[1, 2, 3, 255]);
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::Frame(_)));
        assert_eq!(handle.active_video_codec(), VIDEO_CODEC_DESKTOP);

        // Retry over the same connection. A second genuine rejection must still
        // fall back instead of leaving a retry loop or a stale selection.
        handle.select_video_mode_from_menu(VideoMode::Av1);
        assert!(!handle.video_mode_failed(VideoMode::Av1));
        assert_eq!(recv_codec().payload, [VIDEO_DECODER_CAPABILITIES, VIDEO_DECODER_MASK]);
        let retry = recv_codec();
        assert_eq!(retry.payload, [VIDEO_CODEC_AV1]);
        assert_ne!(retry.seq, av1.seq);
        announce_epoch(retry.seq, VIDEO_CODEC_AV1, 3);
        send_picture(codec::FrameMode::Av1Key, 3, 3, &[1]);
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::HardwareVideoFallback));
        assert_eq!(handle.video_mode(), VideoMode::Desktop);
        assert!(handle.video_mode_failed(VideoMode::Av1));
        assert_eq!(recv_codec().payload, [VIDEO_CODEC_DESKTOP]);
        handle.disconnect();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::Disconnected(_)));
    }

    #[test]
    fn future_epoch_video_waits_for_screen_info_and_control_can_disconnect() {
        use rcremote::{codec, proto::Frame, util};

        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let token = "LOCAL-TEST-TOKEN";
        let timeout = Duration::from_secs(5);
        let (events_tx, events_rx) = mpsc::channel();
        let _handle = start(listener.local_addr().unwrap().to_string(), token.into(), true, events_tx);
        let (transport, _) = listener.accept(timeout).unwrap().establish(TransportKind::Direct).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        authenticate_host(&mut host, &Mutex::new(token.into()), true).unwrap();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::Connected(..)));
        let (mut control, mut writer) = host.into_split();
        let sender = writer.video_sender().unwrap();

        let mut screen = Writer::new();
        screen.u16(1).u16(1).u8(0).u16(0).u8(0);
        let screen = screen.finish();
        writer.send(&Frame::new(MsgType::ScreenInfo, 1, screen.clone())).unwrap();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::ScreenInfo { .. }));

        let pixels = [1, 2, 3, 255];
        let send_video = |epoch, frame_id| {
            let begin = codec::FrameBegin {
                frame_id,
                width: 1,
                height: 1,
                stride: 4,
                fmt: codec::FMT_BGRA,
                chunks: 0,
                comp: 0,
                crc: util::crc32(&pixels),
                monitor: 0,
                ts_ms: 0,
                mode: codec::FrameMode::Full as u8,
                tile: codec::TILE as u16,
                tile_count: 0,
            };
            assert!(sender.send(epoch, &begin, &[], &pixels, timeout, true).unwrap().delivered);
        };
        send_video(2, 1);
        send_video(2, 2);
        writer.send(&Frame::new(MsgType::Ping, 0, Vec::new())).unwrap();
        let deadline = Instant::now() + timeout;
        loop {
            let frame = control.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap().unwrap();
            if frame.msg_type == MsgType::Pong as u16 {
                break;
            }
        }
        writer.send(&Frame::new(MsgType::ScreenInfo, 2, screen)).unwrap();
        wait_event(&events_rx, timeout, |event| {
            assert!(!matches!(event, NetEvent::Frame(_)));
            matches!(event, NetEvent::ScreenInfo { .. })
        });
        wait_event(&events_rx, timeout, |event| {
            let NetEvent::Frame(latest) = event else { return false };
            let frame = latest.lock().unwrap();
            let frame = frame.as_ref().unwrap();
            assert_eq!(frame.epoch, 2);
            assert_eq!(frame.data.as_slice(), pixels);
            true
        });

        #[cfg(windows)]
        {
            // Recover in-place with an unconsumed picture in the old slot.
            _handle.reset_picture();
            let deadline = Instant::now() + timeout;
            loop {
                let message = control.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap().unwrap();
                if message.msg_type == MsgType::RequestKeyFrame as u16
                    && !_handle.out.reset_picture.load(Ordering::Acquire) {
                    break;
                }
            }
            send_video(2, 3);
            wait_event(&events_rx, timeout, |event| {
                let NetEvent::Frame(slot) = event else { return false };
                slot.lock().unwrap().as_ref().is_some_and(|frame| frame.epoch == 2 && frame.frame_id == 3)
            });
        }

        send_video(3, 1);
        writer.send(&Frame::new(MsgType::Disconnect, 0, Vec::new())).unwrap();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::Disconnected(_)));
    }

    #[cfg(windows)]
    #[test]
    fn quic_video_gap_keeps_the_presented_frame_until_recovery() {
        use rcremote::{codec, proto::Frame, util};

        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let token = "LOCAL-TEST-TOKEN";
        let timeout = Duration::from_secs(5);
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(listener.local_addr().unwrap().to_string(), token.into(), true, events_tx);
        let (sink_tx, sink_rx) = mpsc::channel();
        handle.set_video_sink(Some(std::sync::Arc::new(move |frame| {
            let _ = sink_tx.send(frame.map(|frame| (frame.epoch, frame.frame_id)));
        })));
        let (transport, _) = listener.accept(timeout).unwrap().establish(TransportKind::Direct).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        authenticate_host(&mut host, &Mutex::new(token.into()), true).unwrap();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::Connected(..)));
        let (mut control, mut writer) = host.into_split();
        let sender = writer.video_sender().unwrap();

        let mut screen = Writer::new();
        screen.u16(1).u16(1).u8(0).u16(0).u8(0);
        let screen = screen.finish();
        writer.send(&Frame::new(MsgType::ScreenInfo, 1, screen.clone())).unwrap();
        assert_eq!(sink_rx.recv_timeout(timeout).unwrap(), None);

        let send_video = |frame_id, mode: codec::FrameMode, pixels: &[u8; 4], tiles: &[codec::TileDesc]| {
            let begin = codec::FrameBegin {
                frame_id,
                width: 1,
                height: 1,
                stride: 4,
                fmt: codec::FMT_BGRA,
                chunks: 0,
                comp: 0,
                crc: util::crc32(pixels),
                monitor: 0,
                ts_ms: 0,
                mode: mode as u8,
                tile: codec::TILE as u16,
                tile_count: tiles.len() as u16,
            };
            assert!(sender.send(1, &begin, tiles, pixels, timeout, true).unwrap().delivered);
        };
        send_video(1, codec::FrameMode::Full, &[1, 2, 3, 255], &[]);
        assert_eq!(sink_rx.recv_timeout(timeout).unwrap(), Some((1, 1)));

        // Skip frame 2 so the receive queue expires frame 3 behind the gap.
        let tile = codec::TileDesc { x: 0, y: 0, w: 1, h: 1, off: 0, len: 4 };
        send_video(3, codec::FrameMode::Tiles, &[4, 5, 6, 255], &[tile]);
        let deadline = Instant::now() + timeout;
        loop {
            let frame = control.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap().unwrap();
            if frame.msg_type == MsgType::RequestKeyFrame as u16 {
                break;
            }
        }
        assert_eq!(sink_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        send_video(4, codec::FrameMode::Full, &[7, 8, 9, 255], &[]);
        assert_eq!(sink_rx.recv_timeout(timeout).unwrap(), Some((1, 4)));
        writer.send(&Frame::new(MsgType::ScreenInfo, 2, screen)).unwrap();
        assert_eq!(sink_rx.recv_timeout(timeout).unwrap(), None);

        handle.disconnect();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::Disconnected(_)));
    }

    #[test]
    fn caret_metadata_is_opt_in_and_mapped_over_quic() {
        use super::{DesktopCaret, Frame, Writer};

        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let token = "LOCAL-TEST-TOKEN";
        let timeout = Duration::from_secs(5);
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(listener.local_addr().unwrap().to_string(), token.into(), true, events_tx);
        let (transport, _) = listener.accept(timeout).unwrap().establish(TransportKind::Direct).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        authenticate_host(&mut host, &Mutex::new(token.into()), true).unwrap();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::Connected(..)));

        let mut screen = Writer::new();
        screen.u16(800).u16(400).u8(0).u16(0).u8(0).i32(-800).i32(0);
        let screen = Frame::new(MsgType::ScreenInfo, 1, screen.finish());
        host.send(&screen).unwrap();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::ScreenInfo { .. }));
        let size = [800, 400];
        assert!(handle.remote_caret(size).is_none());

        let request = |host: &mut Conn| loop {
            let frame = host.recv_timeout(timeout).unwrap().unwrap();
            if frame.msg_type != MsgType::Ping as u16 {
                return frame;
            }
        };
        handle.set_ime_tracking(true);
        let enable = request(&mut host);
        assert_eq!(enable.msg_type, MsgType::ImeCaret as u16);
        assert_eq!(enable.payload, [1]);
        let caret = DesktopCaret { left: -600, top: 100, right: -596, bottom: 120 };
        host.send(&Frame::new(MsgType::ImeCaret, enable.seq, caret.encode())).unwrap();
        host.send(&screen).unwrap();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::ScreenInfo { .. }));
        assert_eq!(handle.remote_caret(size), Some([0.25, 0.25, 0.255, 0.30]));

        handle.set_ime_tracking(false);
        let disable = request(&mut host);
        assert_eq!(disable.msg_type, MsgType::ImeCaret as u16);
        assert_eq!(disable.payload, [0]);
        assert_ne!(disable.seq, enable.seq);
        assert!(handle.remote_caret(size).is_none());
        handle.disconnect();
        wait_event(&events_rx, timeout, |event| matches!(event, NetEvent::Disconnected(..)));
    }

    #[test]
    fn cancelling_a_pending_relay_closes_the_socket_without_connecting() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(
            format!("relay://{addr}/TEST"),
            "LOCAL-TEST-TOKEN".into(),
            true,
            events_tx,
        );
        listener.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut handshake = [0; 256];
        let size = listener.recv(&mut handshake).unwrap();
        assert!(handshake[..size].windows(4).any(|bytes| bytes == b"TEST"));
        handle.cancel_connection();
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            NetEvent::Connecting(_)
        ));
        let out = handle.out.clone();
        drop(handle);
        assert!(matches!(
            events_rx.recv_timeout(Duration::from_secs(3)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(out.closed.load(Ordering::Acquire));
    }

    #[test]
    fn upload_admission_waits_for_download_cleanup() {
        use super::{Outbox, Transfers, DOWNLOAD_FLAG};

        let out = Outbox::default();
        let transfers = Transfers::default();
        let download_id = DOWNLOAD_FLAG | 42;
        transfers.download.lock().unwrap().cancelling = Some(download_id);
        assert!(transfers.start_upload(&out, 0).is_none());
        #[cfg(windows)]
        assert!(transfers.start_upload(&out, crate::clip_files::FLAG).is_none());

        transfers.download.lock().unwrap().cancelling = None;
        let (id, _replies) = transfers.start_upload(&out, 0).unwrap();
        assert!(transfers.start_upload(&out, 0).is_none());
        transfers.replies.lock().unwrap().take();
        let (next, _replies) = transfers.start_upload(&out, 0).unwrap();
        assert_ne!(next, id);
    }

    #[test]
    fn remote_download_cancel_only_removes_the_matching_partial_file() {
        use super::{
            bulk, ClipboardSync, DownloadPhase, Frame, IncomingFile, Outbox, RecvState,
            Transfers, DOWNLOAD_FLAG,
        };

        let dir = tempfile::tempdir().unwrap();
        let id = DOWNLOAD_FLAG | 42;
        let session = 1;
        let out = Outbox::default();
        let transfers = Transfers::default();
        let clipboard = Mutex::new(ClipboardSync::new(false));
        let (events, _rx) = mpsc::channel();
        let name = "partial.bin";
        transfers.download.lock().unwrap().active = Some(IncomingFile {
            id,
            name: name.into(),
            recv: RecvState::new(dir.path().to_owned()),
            last: Instant::now(),
            phase: DownloadPhase::Preparing { checked: None },
        });
        let dispatch = |kind, id, payload| {
            bulk::dispatch(
                Frame::new(kind, id, payload), &out, &transfers, &clipboard, &events, session,
            );
        };
        let mut offer = Writer::new();
        offer.str(name).u64(512).u32(0);
        dispatch(MsgType::FileOffer, id, offer.finish());
        let mut staged = dir.path().read_dir().unwrap();
        let path = staged.next().unwrap().unwrap().path();
        assert!(staged.next().is_none());
        drop(staged);
        assert!(path.is_file());
        assert!(!dir.path().join(name).exists());

        dispatch(MsgType::FileCancel, id + 1, Vec::new());
        assert!(path.is_file());
        assert!(transfers.start_upload(&out, 0).is_none());

        dispatch(MsgType::FileCancel, id, Vec::new());
        assert!(!path.exists());
        assert!(!transfers.download.lock().unwrap().busy());
        assert!(transfers.start_upload(&out, 0).is_some());
    }

    #[test]
    fn download_preparation_and_data_use_separate_idle_limits() {
        use super::{download_frame, DownloadPhase, Frame, IncomingFile, Outbox, RecvState, DOWNLOAD_FLAG};

        let start = Instant::now() - Duration::from_secs(120);
        let id = DOWNLOAD_FLAG | 42;
        let name = format!("rcr-download-{}.bin", rcremote::crypto::gen_token());
        let mut active = Some(IncomingFile {
            id,
            name: name.clone(),
            recv: RecvState::new(std::env::temp_dir()),
            last: start,
            phase: DownloadPhase::Preparing { checked: None },
        });
        let out = Outbox::default();
        let stalled = |active: &Option<IncomingFile>, now| active.as_ref().unwrap().timeout(now).is_some();
        assert!(!stalled(&active, start + Duration::from_secs(299)));
        assert!(stalled(&active, start + Duration::from_secs(300)));

        let beat = |id, bytes: u64| Frame::new(MsgType::FilePreparing, id, bytes.to_le_bytes().to_vec());
        assert!(download_frame(&mut active, &out, MsgType::FilePreparing, beat(id, 0)).is_some());
        let checked = 0x0102_0304_0506_0708u64;
        let message =
            download_frame(&mut active, &out, MsgType::FilePreparing, beat(id, checked)).unwrap();
        assert!(message.contains(&checked.to_string()));
        assert!(!stalled(&active, start + Duration::from_secs(300)));
        let last = active.as_ref().unwrap().last;
        for frame in [
            beat(id, checked),
            beat(id, checked - 1),
            beat(id + 1, checked + 1),
            Frame::new(MsgType::FilePreparing, id, vec![0; 7]),
            Frame::new(MsgType::FilePreparing, id, vec![0; 9]),
        ] {
            assert!(download_frame(&mut active, &out, MsgType::FilePreparing, frame).is_none());
            assert_eq!(active.as_ref().unwrap().last, last);
        }

        let mut offer = Writer::new();
        offer.str(&name).u64(512).u32(0);
        let offer = Frame::new(MsgType::FileOffer, id, offer.finish());
        assert!(download_frame(&mut active, &out, MsgType::FileOffer, offer).is_some());
        let offered = active.as_ref().unwrap().last;
        assert!(download_frame(&mut active, &out, MsgType::FilePreparing, beat(id, checked + 1)).is_none());
        assert_eq!(active.as_ref().unwrap().last, offered);
        assert!(!stalled(&active, offered + Duration::from_secs(59)));
        assert!(stalled(&active, offered + Duration::from_secs(60)));
    }

    #[test]
    fn encrypted_file_session_handles_multiple_chunks_and_cancels_download() {
        use super::{transfer, Frame, Reader, Writer, BULK_PING, FILE_PING, FILE_WINDOW_CHUNKS};
        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "LOCAL-TEST-TOKEN";
        let (events_tx, events_rx) = mpsc::channel();
        let handle = start(addr.to_string(), token.into(), true, events_tx);
        let (transport, _) = listener.accept(Duration::from_secs(3)).unwrap().establish(TransportKind::Direct).unwrap();
        let mut host = Conn::new(Box::new(transport)).unwrap();
        authenticate_host(&mut host, &Mutex::new(token.into()), true).unwrap();
        let timeout = Duration::from_secs(5);
        wait_event(&events_rx, timeout, |event| {
            matches!(event, NetEvent::Connected(..))
        });

        let root = std::env::temp_dir().join(format!("rcr-{}", rcremote::crypto::gen_token()));
        let name = format!("{}.bin", root.file_name().unwrap().to_string_lossy());
        std::fs::create_dir(&root).unwrap();
        let path = root.join(&name);
        let host_dest = root.join("saved");
        let content: Vec<u8> = (0..(transfer::SEND_CHUNK * FILE_WINDOW_CHUNKS + 17))
            .map(|n| (n % 249) as u8)
            .collect();
        std::fs::write(&path, &content).unwrap();
        let mut host_receiver = rcremote::filetx::RecvState::new(host_dest.clone());
        let receive = |host: &mut Conn, expected: MsgType| loop {
            let frame = host.recv_timeout(timeout).unwrap().unwrap();
            if frame.msg_type == MsgType::Ping as u16 && frame.seq & BULK_PING == 0 {
                continue;
            }
            assert_eq!(frame.msg_type, expected as u16);
            break frame;
        };
        let accept = |host: &mut Conn, id| {
            host.send(&Frame::new(
                MsgType::FileAccept,
                id,
                transfer::response(true, "", true),
            ))
            .unwrap();
        };

        // Stall the upload after its first window without blocking the input writer.
        assert!(handle.send_files(vec![path.clone()]));
        let cancelled = receive(&mut host, MsgType::FileOffer);
        host_receiver.begin(&cancelled.payload).unwrap();
        accept(&mut host, cancelled.seq);
        for _ in 0..FILE_WINDOW_CHUNKS {
            let chunk = receive(&mut host, MsgType::FileChunk);
            assert_eq!(chunk.seq, cancelled.seq);
            assert_eq!(host_receiver.write_chunk(&chunk.payload).unwrap(), transfer::SEND_CHUNK);
        }
        let window = receive(&mut host, MsgType::Ping);
        assert_eq!(window.seq & (BULK_PING | FILE_PING), BULK_PING | FILE_PING);
        host.send(&Frame::new(MsgType::Pong, window.seq - 1, Vec::new())).unwrap();
        handle.send_key(0x41, true);
        handle.send_key(0x41, false);
        assert_eq!(receive(&mut host, MsgType::KeyEvent).payload, [0, 0x41, 0, 1]);
        assert_eq!(receive(&mut host, MsgType::KeyEvent).payload, [0, 0x41, 0, 0]);
        handle.cancel_files();
        assert_eq!(receive(&mut host, MsgType::FileCancel).seq, cancelled.seq);
        host_receiver.cancel();
        assert!(!host_dest.join(&name).exists());
        wait_event(&events_rx, timeout, |event| {
            matches!(event, NetEvent::FileStatus { message, .. } if message.as_str() == crate::tr!("文件传输已取消", "File transfer cancelled"))
        });

        assert!(handle.send_files(vec![path.clone()]));
        let offer = receive(&mut host, MsgType::FileOffer);
        assert_ne!(offer.seq, cancelled.seq);
        host_receiver.begin(&offer.payload).unwrap();
        accept(&mut host, offer.seq);
        // A new offer can be accepted without the cancelled upload's credit Pong.
        for index in 0..content.len().div_ceil(transfer::SEND_CHUNK) {
            if index == FILE_WINDOW_CHUNKS {
                let current = receive(&mut host, MsgType::Ping);
                assert_ne!(current.seq, window.seq);
                host.send(&Frame::new(MsgType::Pong, window.seq, Vec::new())).unwrap();
                handle.send_key(0x42, true);
                assert_eq!(receive(&mut host, MsgType::KeyEvent).payload, [0, 0x42, 0, 1]);
                host.send(&Frame::new(MsgType::Pong, current.seq, Vec::new())).unwrap();
            }
            let chunk = receive(&mut host, MsgType::FileChunk);
            assert_eq!(chunk.seq, offer.seq);
            host_receiver.write_chunk(&chunk.payload).unwrap();
        }
        let done = receive(&mut host, MsgType::FileDone);
        let stored = host_receiver.finish(&done.payload).unwrap();
        assert_eq!(std::fs::read(&stored).unwrap(), content);
        host.send(&Frame::new(
            MsgType::FileResult,
            offer.seq,
            transfer::response(true, "", false),
        ))
        .unwrap();
        wait_event(
            &events_rx,
            timeout,
            |event| matches!(event, NetEvent::FileStatus { message, .. } if message.starts_with("已保存到远端")),
        );
        assert!(!handle.transferring());

        // A legacy host still sends the original chunk size and matching CRC.
        let (size, crc) = rcremote::filetx::file_crc(&path).unwrap();
        let mut legacy_offer = Writer::new();
        legacy_offer.str(&name).u64(size).u32(crc);
        let legacy_offer = legacy_offer.finish();
        let mut legacy_done = Writer::new();
        legacy_done.u64(size).u32(crc);

        handle.query_shared_files();
        assert!(receive(&mut host, MsgType::FileQuery).payload.is_empty());
        let receive_request = |host: &mut Conn| {
            let query = receive(host, MsgType::FileQuery);
            let request = receive(host, MsgType::FileRequest);
            assert_eq!(query.seq, request.seq);
            assert_eq!(query.payload, super::DOWNLOAD_PROGRESS_QUERY);
            assert_eq!(request.payload, name.as_bytes());
            request
        };
        let local = crate::paths::direct_dir().join(&name);
        assert!(handle.download_file(name.clone()));
        let preparing = receive_request(&mut host);
        handle.transfers.download.lock().unwrap().active.as_mut().unwrap().last =
            Instant::now() - Duration::from_secs(120);
        host.send(&Frame::new(
            MsgType::FilePreparing,
            preparing.seq,
            123456u64.to_le_bytes().to_vec(),
        ))
        .unwrap();
        // A pong means the preparation notification is queued; leave it there.
        host.send(&Frame::new(MsgType::Ping, 0, Vec::new())).unwrap();
        receive(&mut host, MsgType::Pong);
        assert!(handle.download_progress().unwrap().contains("123456"));
        assert!(!local.exists());
        handle.cancel_files();
        assert_eq!(receive(&mut host, MsgType::FileCancel).seq, preparing.seq);
        assert!(handle.download_progress().is_none());
        assert_eq!(
            handle.download_result(handle.session, preparing.seq).as_deref(),
            Some(crate::tr!("文件下载已取消", "Download cancelled")),
        );

        // Retry with a legacy host, keeping the first job's notifications queued.
        assert!(handle.download_file(name.clone()));
        let request = receive_request(&mut host);
        assert_ne!(request.seq, preparing.seq);
        host.send(&Frame::new(
            MsgType::FilePreparing,
            preparing.seq,
            999999u64.to_le_bytes().to_vec(),
        ))
        .unwrap();
        host.send(&Frame::new(MsgType::Ping, 0, Vec::new())).unwrap();
        receive(&mut host, MsgType::Pong);
        assert_eq!(
            handle.download_progress().as_deref(),
            Some(crate::tr!("等待远端准备文件", "Waiting for the remote device to prepare the file")),
        );
        let mut old_notices = 0;
        while let Ok(event) = events_rx.try_recv() {
            match event {
                NetEvent::DownloadStatus { session, id } if id == preparing.seq => {
                    old_notices += 1;
                    assert!(handle.download_result(session, id).is_none());
                }
                _ => {}
            }
        }
        assert_eq!(old_notices, 3); // Requested, preparing, cancelled.
        host.send(&Frame::new(
            MsgType::FileOffer,
            request.seq,
            legacy_offer.clone(),
        ))
        .unwrap();
        let accepted = receive(&mut host, MsgType::FileAccept);
        assert_eq!(Reader::new(&accepted.payload).u8().unwrap(), 1);
        assert_eq!(
            handle.download_progress().as_deref(),
            Some(crate::tr!("正在下载文件  /  0%", "Downloading file / 0%")),
        );
        assert!(!local.exists());
        handle.cancel_files();
        assert_eq!(receive(&mut host, MsgType::FileCancel).seq, request.seq);
        assert!(!local.exists());

        assert!(handle.download_file(name.clone()));
        let next = receive_request(&mut host);
        assert_ne!(next.seq, request.seq);
        host.send(&Frame::new(
            MsgType::FileResult,
            request.seq,
            transfer::response(false, "stale", false),
        ))
        .unwrap();
        host.send(&Frame::new(MsgType::FileOffer, next.seq, legacy_offer))
            .unwrap();
        assert_eq!(receive(&mut host, MsgType::FileAccept).seq, next.seq);
        for (index, bytes) in content.chunks(rcremote::filetx::FILE_CHUNK).enumerate() {
            let mut chunk = Writer::new();
            chunk.u32(index as u32).bytes(bytes);
            host.send(&Frame::new(MsgType::FileChunk, next.seq, chunk.finish()))
                .unwrap();
        }
        host.send(&Frame::new(MsgType::FileDone, next.seq, legacy_done.finish()))
            .unwrap();
        let result = receive(&mut host, MsgType::FileResult);
        assert_eq!(result.seq, next.seq);
        assert_eq!(result.payload[0], 1);
        assert_eq!(std::fs::read(&local).unwrap(), content);
        wait_event(&events_rx, timeout, |event| {
            matches!(event, NetEvent::DownloadStatus { session, id } if *id == next.seq
                && handle.download_result(*session, *id).is_some_and(|message| message.ends_with(&name)))
        });
        handle.disconnect();
        assert_eq!(receive(&mut host, MsgType::Disconnect).seq, 0);
        std::fs::remove_file(local).unwrap();
        std::fs::remove_file(stored).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(host_dest).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    fn wait_event(
        events: &mpsc::Receiver<NetEvent>,
        timeout: Duration,
        found: impl Fn(&NetEvent) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if found(&event) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    #[test]
    fn paced_pointer_coalesces_a_flood_and_preserves_button_positions() {
        let out = Outbox::default();
        let (requests, _) = mpsc::channel();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let mut sent = Vec::new();
                assert!(out.write_commands(requests, |frame| {
                    sent.push((MsgType::from_u16(frame.msg_type).unwrap(), frame.payload));
                    Ok(())
                }).unwrap());
                sent
            });
            let start = Instant::now();
            for x in 0..240i32 {
                // Approximate the ~600 moves/s observed in relay sessions.
                std::thread::sleep(
                    (start + Duration::from_micros(x as u64 * 1_650))
                        .saturating_duration_since(Instant::now()),
                );
                let mut position = Writer::new();
                position.i32(x).i32(0);
                out.send(MsgType::MouseMove, position.finish());
                if x == 119 || x == 239 {
                    out.send(MsgType::MouseButton, vec![0, u8::from(x == 119)]);
                }
            }
            let elapsed = start.elapsed();
            out.send(MsgType::Disconnect, vec![]);
            let sent = writer.join().unwrap();
            let moves = sent.iter().filter(|(kind, _)| *kind == MsgType::MouseMove).count();
            let expected_max = elapsed.as_micros() / POINTER_WRITE_INTERVAL.as_micros() + 3;
            assert!(moves as u128 <= expected_max, "wrote {moves} moves in {elapsed:?}");
            println!("240 pointer samples in {elapsed:?}, sent {moves}");
            let button_positions: Vec<_> = sent.windows(2).filter_map(|pair| match pair {
                [(MsgType::MouseMove, position), (MsgType::MouseButton, button)] => {
                    Some((Reader::new(position).i32().unwrap(), button[1]))
                }
                [_, (MsgType::MouseButton, _)] => panic!("button lost its position"),
                _ => None,
            }).collect();
            assert_eq!(button_positions, [(119, 1), (239, 0)]);
        });
    }

    #[test]
    fn live_input_passes_an_unsent_upload_chunk_in_order() {
        use rcremote::filetx::FILE_CHUNK;
        use MsgType::*;

        let out = Outbox::default();
        let id = 42;
        out.send_tagged(FileOffer, id, vec![]);
        let mut chunk = Writer::new();
        chunk.u32(0).bytes(&vec![0; FILE_CHUNK]);
        let (flushed, receipt) = mpsc::sync_channel(1);
        out.enqueue(FileChunk, id, chunk.finish(), Some(flushed));
        for x in [1, 2] {
            let mut position = Writer::new();
            position.i32(x).i32(0);
            out.send(MouseMove, position.finish());
        }
        out.send(MouseButton, vec![0, 1]);
        out.send(MouseWheel, vec![120, 0, 0]);
        out.send(KeyEvent, vec![0, 0x41, 0, 1]);
        out.send(KeyEvent, vec![0, 0x41, 0, 0]);
        out.send(MouseButton, vec![0, 0]);
        out.send(Disconnect, vec![]);

        let (requests, _) = mpsc::channel();
        let mut sent = Vec::new();
        let mut file_bytes = 0;
        assert!(out
            .write_commands(requests, |frame| {
                let kind = MsgType::from_u16(frame.msg_type).unwrap();
                if kind == FileChunk {
                    assert_eq!(frame.seq, id);
                    file_bytes += frame.payload.len() - 4;
                } else if is_input(kind) {
                    assert_eq!(file_bytes, 0, "{kind:?} waited behind queued upload bytes");
                    sent.push((kind, frame.payload.clone()));
                }
                Ok(())
            })
            .unwrap());
        assert_eq!(file_bytes, FILE_CHUNK);
        receipt.try_recv().unwrap();
        assert_eq!(
            sent,
            [
                (MouseMove, vec![2, 0, 0, 0, 0, 0, 0, 0]),
                (MouseButton, vec![0, 1]),
                (MouseWheel, vec![120, 0, 0]),
                (KeyEvent, vec![0, 0x41, 0, 1]),
                (KeyEvent, vec![0, 0x41, 0, 0]),
                (MouseButton, vec![0, 0]),
            ]
        );
    }

    #[test]
    fn input_yields_at_file_and_control_boundaries() {
        use MsgType::*;

        for barrier in [FileDone, FileCancel, SelectMonitor] {
            let out = Outbox::default();
            let queued = [
                (FileOffer, vec![]),
                (FileChunk, vec![0]),
                (FileChunk, vec![1]),
                (KeyEvent, vec![0, 0x41, 0, 1]),
                (FileChunk, vec![2]),
                (barrier, vec![]),
                (KeyEvent, vec![0, 0x41, 0, 0]),
                (Disconnect, vec![]),
            ];
            for (kind, payload) in &queued {
                out.send(*kind, payload.clone());
            }
            let (requests, _) = mpsc::channel();
            let mut sent = Vec::new();
            assert!(out
                .write_commands(requests, |frame| {
                    sent.push((MsgType::from_u16(frame.msg_type).unwrap(), frame.payload.clone()));
                    Ok(())
                })
                .unwrap());
            let [offer, first, second, press, third, barrier, release, disconnect] = queued;
            assert_eq!(sent, [offer, press, first, second, third, barrier, release, disconnect]);
        }
    }

    #[test]
    fn queued_file_and_clipboard_work_progress_under_continuous_input() {
        use MsgType::*;

        let out = Outbox::default();
        let (flushed, file_receipt) = mpsc::sync_channel(1);
        out.enqueue(FileChunk, 42, vec![], Some(flushed));
        let (done, clipboard_receipt) = mpsc::sync_channel(1);
        out.queue.lock().unwrap().push_back(Command::Clipboard(
            ClipboardWork::Part(Frame::new(ClipboardSync, 0, vec![])),
            0,
            done,
        ));

        let (requests, _) = mpsc::channel();
        let mut sent_inputs = 0;
        let mut bulk_writes = Vec::new();
        let total_inputs = MAX_INPUT_BYPASSES * 2 + 1;
        out.send(MouseWheel, vec![120, 0, 0]);
        assert!(out
            .write_commands(requests, |frame| {
                let kind = MsgType::from_u16(frame.msg_type).unwrap();
                match kind {
                    MouseWheel => {
                        sent_inputs += 1;
                        if sent_inputs < total_inputs {
                            out.send(MouseWheel, vec![120, 0, 0]);
                        } else {
                            out.send(Disconnect, vec![]);
                        }
                    }
                    FileChunk | ClipboardSync => bulk_writes.push((kind, sent_inputs)),
                    Disconnect => {}
                    _ => unreachable!(),
                }
                Ok(())
            })
            .unwrap());

        assert_eq!(sent_inputs, total_inputs);
        assert_eq!(
            bulk_writes,
            [
                (FileChunk, MAX_INPUT_BYPASSES),
                (ClipboardSync, MAX_INPUT_BYPASSES * 2),
            ]
        );
        file_receipt.try_recv().unwrap();
        clipboard_receipt.try_recv().unwrap();
    }

    #[test]
    fn image_parts_yield_to_live_input_and_only_the_paste_tap_waits() {
        for (vk, modifier) in [(0x56, 0x11), (0x2d, 0x10)] {
            let out = Outbox::default();
            let (request_tx, request_rx) = mpsc::channel::<PasteRequest>();
            std::thread::scope(|scope| {
                let out = &out;
                scope.spawn(move || {
                    let image = vec![0; 700 * 1024];
                    send_scheduled_parts(MsgType::ClipboardImage, image, true, |part, bytes| {
                        out.write_clipboard(
                            ClipboardWork::Part(Frame::new(MsgType::ClipboardImage, part, bytes)),
                            0,
                        )
                    })
                    .unwrap();
                    let request = request_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert_eq!(request.version.local, 17);
                    out.write_clipboard(ClipboardWork::Paste(request.stroke, 7), 0)
                        .unwrap();
                    out.send(MsgType::Disconnect, vec![]);
                });
                let mut events = Vec::new();
                let mut delayed_pong = None;
                let ended = out
                    .write_commands(request_tx, |frame| {
                        match MsgType::from_u16(frame.msg_type).unwrap() {
                            MsgType::ClipboardImage => {
                                events.push((0, frame.seq as u8));
                                if frame.seq == 1 {
                                    // New inputs arrive while the first write is still in progress.
                                    out.send(MsgType::FileChunk, vec![]);
                                    out.queue
                                        .lock()
                                        .unwrap()
                                        .push_back(Command::RefreshForPaste(ClipboardVersion {
                                            local: 17,
                                            peer_epoch: 0,
                                        }));
                                    for (key, down) in [
                                        (modifier, 1),
                                        (vk, 1),
                                        (modifier, 0),
                                        (vk, 0),
                                        (0x41, 1),
                                        (0x41, 0),
                                    ] {
                                        out.send(MsgType::KeyEvent, vec![0, key, 0, down]);
                                    }
                                    out.send(MsgType::MouseMove, vec![]);
                                }
                            }
                            MsgType::KeyEvent => {
                                let is_paste_press =
                                    frame.payload[1] == vk && frame.payload[3] == 1;
                                assert_eq!(frame.seq, if is_paste_press { 7 } else { 0 });
                                events.push((frame.payload[1], frame.payload[3]));
                            }
                            MsgType::Ping if events.len() == 1 => delayed_pong = Some(frame.seq),
                            MsgType::Ping => out.bulk_pong(frame.seq),
                            MsgType::MouseMove => {
                                events.push((0xfe, 0));
                                out.bulk_pong(delayed_pong.take().unwrap());
                            }
                            MsgType::FileChunk => events.push((0xfd, 0)),
                            MsgType::Disconnect => events.push((0xff, 0)),
                            _ => unreachable!(),
                        }
                        Ok(())
                    })
                    .unwrap();
                assert!(ended);
                assert_eq!(
                    events,
                    [
                        (0, 1),
                        (modifier, 1),
                        (modifier, 0),
                        (0x41, 1),
                        (0x41, 0),
                        (0xfe, 0),
                        (0xfd, 0),
                        (0, 2),
                        (0, 3),
                        (modifier, 1),
                        (vk, 1),
                        (vk, 0),
                        (modifier, 0),
                        (0xff, 0)
                    ]
                );
            });
        }
    }

    #[test]
    fn disconnect_during_first_part_releases_the_producer_without_sending_the_rest() {
        let out = Outbox::default();
        std::thread::scope(|scope| {
            let producer = scope.spawn(|| {
                send_scheduled_parts(
                    MsgType::ClipboardImage,
                    vec![0; 900 * 1024],
                    true,
                    |part, bytes| {
                        out.write_clipboard(
                            ClipboardWork::Part(Frame::new(MsgType::ClipboardImage, part, bytes)),
                            0,
                        )
                    },
                )
            });
            let (requests, _) = mpsc::channel();
            let mut kinds = Vec::new();
            assert!(out
                .write_commands(requests, |frame| {
                    kinds.push(frame.msg_type);
                    if frame.msg_type == MsgType::ClipboardImage as u16 {
                        out.send(MsgType::Disconnect, vec![]);
                    }
                    Ok(())
                })
                .unwrap());
            out.close();
            assert!(producer.join().unwrap().is_err());
            assert_eq!(
                kinds,
                [
                    MsgType::ClipboardImage as u16,
                    MsgType::Ping as u16,
                    MsgType::Disconnect as u16
                ]
            );
        });
    }

    #[test]
    fn only_adjacent_pointer_moves_are_merged() {
        let mut queue = VecDeque::new();
        for (index, kind) in [
            MsgType::MouseMove,
            MsgType::MouseMove,
            MsgType::MouseButton,
            MsgType::MouseMove,
            MsgType::MouseMove,
            MsgType::MouseWheel,
            MsgType::KeyEvent,
        ]
        .into_iter()
        .enumerate()
        {
            queue_message(
                &mut queue,
                Outgoing {
                    kind,
                    seq: 0,
                    input_epoch: 0,
                    payload: vec![index as u8],
                    queued: Instant::now(),
                    flushed: None,
                },
            );
        }
        assert_eq!(
            queue
                .iter()
                .filter_map(|command| match command {
                    Command::Send(m) => Some(m.payload[0]),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [1, 2, 4, 5, 6]
        );
    }
}
