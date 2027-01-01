//! Ordered transfers over the authenticated connection.

use rcremote::filetx::{checksum_with_buffer, read_chunk_until, roll_crc, sanitize_filename};
use rcremote::proto::{MsgType, Reader, Writer};
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

pub const DOWNLOAD_FLAG: u32 = 1 << 31;
pub const MAX_SHARED_FILES: usize = 200;
// The wire receiver accepts any nonempty chunk up to filetx::FILE_CHUNK.
pub(crate) const SEND_CHUNK: usize = 32 * 1024;

pub fn list_shared(dir: &Path) -> Vec<(String, u64)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
            (valid_shared_name(&name) && shareable(&metadata)).then_some((name, metadata.len()))
        })
        .take(MAX_SHARED_FILES)
        .collect();
    files.sort_unstable_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    files
}

fn valid_shared_name(name: &str) -> bool {
    name.len() <= 1024
        && name != "."
        && name != ".."
        && !name.is_empty()
        && sanitize_filename(name) == name
}

pub(crate) fn shareable(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_file()
}

pub fn shared_file(dir: &Path, name: &str) -> Option<PathBuf> {
    if !valid_shared_name(name) {
        return None;
    }
    let path = dir.join(name);
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    shareable(&metadata).then_some(path)
}

pub fn encode_list(files: &[(String, u64)]) -> Vec<u8> {
    let mut payload = Writer::new();
    payload.u16(files.len() as u16);
    for (name, size) in files {
        payload.str(name).u64(*size);
    }
    payload.finish()
}

pub fn decode_list(data: &[u8]) -> Option<Vec<(String, u64)>> {
    let mut reader = Reader::new(data);
    let count = usize::from(reader.u16().ok()?);
    if count > MAX_SHARED_FILES {
        return None;
    }
    let mut files = Vec::with_capacity(count);
    for _ in 0..count {
        let name = reader.str().ok()?;
        if !valid_shared_name(&name) {
            return None;
        }
        files.push((name, reader.u64().ok()?));
    }
    (reader.remaining() == 0).then_some(files)
}

pub fn response(success: bool, message: &str, accept: bool) -> Vec<u8> {
    let mut data = Writer::new();
    data.u8(u8::from(success)).str(message);
    if success && accept {
        data.u8(1);
    }
    data.finish()
}

pub struct DirectReceive {
    dir: PathBuf,
    active: Option<(rcremote::filetx::RecvState, String)>,
}

impl DirectReceive {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, active: None }
    }

    pub fn begin(&mut self, payload: &[u8]) -> Result<(String, u64), String> {
        if self.active.is_some() {
            return Err("已有文件正在接收".into());
        }
        let mut recv = rcremote::filetx::RecvState::new(self.dir.clone());
        let offer = recv.begin_staged(payload)?;
        self.active = Some((recv, offer.0.clone()));
        Ok(offer)
    }

    pub fn write_chunk(&mut self, payload: &[u8]) -> Result<usize, String> {
        self.active
            .as_mut()
            .ok_or("未收到文件信息")?
            .0
            .write_chunk(payload)
    }

    pub fn cancel_checked(&mut self) -> std::io::Result<()> {
        if let Some((mut recv, _)) = self.active.take() {
            recv.cancel_checked()?;
        }
        Ok(())
    }

    pub fn cancel(&mut self) {
        self.active = None;
    }

    pub fn finish(&mut self, payload: &[u8]) -> Result<String, String> {
        let (mut recv, name) = self.active.take().ok_or("未收到文件信息")?;
        let staged = recv.finish(payload)?;
        let path = Path::new(&name);
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let mut temp = tempfile::TempPath::try_from_path(staged).map_err(|e| e.to_string())?;
        for index in 0..10000 {
            let name = if index == 0 {
                format!("{stem}{ext}")
            } else {
                format!("{stem} ({index}){ext}")
            };
            match temp.persist_noclobber(self.dir.join(&name)) {
                Ok(()) => {
                    let location = if self.dir == crate::paths::received_dir() {
                        "Received"
                    } else {
                        "Desktop"
                    };
                    return Ok(format!("{location}/{name}"));
                }
                Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    temp = err.path
                }
                Err(err) => return Err(err.error.to_string()),
            }
        }
        Err("同名文件过多".into())
    }
}

pub fn location(receipt: &str) -> String {
    if let Some(name) = receipt.strip_prefix("Desktop/") {
        format!("{}/{name}", crate::tr!("桌面", "Desktop"))
    } else {
        receipt.to_owned()
    }
}

pub enum Reply {
    Accepted { confirmed_save: bool },
    Saved(String),
    Failed(String),
}

pub fn reply(kind: MsgType, data: &[u8]) -> Reply {
    let mut reader = Reader::new(data);
    let success = reader.u8().unwrap_or(0) == 1;
    let message = reader.str().unwrap_or_default();
    match (kind, success) {
        (MsgType::FileAccept, true) => Reply::Accepted {
            confirmed_save: reader.u8().unwrap_or(0) == 1,
        },
        (MsgType::FileResult, true) => Reply::Saved(message),
        _ => Reply::Failed(if message.is_empty() {
            "对方中止了文件传输".into()
        } else {
            message
        }),
    }
}

pub fn run(
    paths: Vec<PathBuf>,
    send: impl Fn(MsgType, Vec<u8>) -> Result<(), String>,
    responses: Receiver<Reply>,
    cancel: impl Fn(),
    cancelled: &AtomicBool,
    progress: impl Fn(String),
) -> String {
    let total = paths.len();
    let mut unconfirmed = 0;
    let mut saved = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        match send_one(path, &send, &responses, cancelled, |done, size| {
            let percent = done.saturating_mul(100) / size.max(1);
            progress(format!(
                "正在发送文件 {}/{}  /  {percent}%",
                index + 1,
                total
            ));
        }) {
            Ok(None) => unconfirmed += 1,
            Ok(Some(path)) => saved.push(location(&path)),
            Err(error) => {
                cancel();
                return error;
            }
        }
    }
    if unconfirmed == 0 {
        if saved.iter().all(String::is_empty) {
            format!("已保存到远端  /  {total} 个文件  旧版未报告保存位置，请查看 Received")
        } else {
            let names = saved.iter().take(3).cloned().collect::<Vec<_>>().join("、");
            format!("已保存到远端  /  {names}    共 {total} 个文件")
        }
    } else {
        format!("文件已发送  /  {unconfirmed} 个文件的保存状态未确认")
    }
}

pub fn send_one(
    path: &Path,
    send: &impl Fn(MsgType, Vec<u8>) -> Result<(), String>,
    responses: &Receiver<Reply>,
    cancelled: &AtomicBool,
    progress: impl Fn(u64, u64),
) -> Result<Option<String>, String> {
    send_one_with_preparation(path, send, responses, cancelled, false, progress)
}

fn preparation_due(last_report: Option<Instant>, now: Instant) -> bool {
    last_report.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(2))
}

pub(crate) fn send_one_with_preparation(
    path: &Path,
    send: &impl Fn(MsgType, Vec<u8>) -> Result<(), String>,
    responses: &Receiver<Reply>,
    cancelled: &AtomicBool,
    report_preparation: bool,
    progress: impl Fn(u64, u64),
) -> Result<Option<String>, String> {
    send_one_checked(
        path,
        send,
        responses,
        cancelled,
        report_preparation,
        false,
        progress,
    )
    .map_err(|error| error.detail)
}

#[derive(Debug)]
pub(crate) struct SendFailure {
    pub(crate) stage: &'static str,
    pub(crate) reason: &'static str,
    pub(crate) detail: String,
    pub(crate) os_code: Option<i32>,
}

impl SendFailure {
    pub(crate) fn new(
        stage: &'static str,
        reason: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            stage,
            reason,
            detail: detail.into(),
            os_code: None,
        }
    }

    pub(crate) fn source_io(stage: &'static str, error: std::io::Error) -> Self {
        let reason = match error.kind() {
            std::io::ErrorKind::NotFound => "source_missing",
            std::io::ErrorKind::PermissionDenied => "source_access_denied",
            _ => "source_io",
        };
        let os_code = error.raw_os_error();
        Self {
            os_code,
            ..Self::new(stage, reason, error.to_string())
        }
    }
}

pub(crate) fn send_one_checked(
    path: &Path,
    send: &impl Fn(MsgType, Vec<u8>) -> Result<(), String>,
    responses: &Receiver<Reply>,
    cancelled: &AtomicBool,
    report_preparation: bool,
    require_save: bool,
    progress: impl Fn(u64, u64),
) -> Result<Option<String>, SendFailure> {
    let mut file = File::open(path).map_err(|error| {
        let detail = format!("打开文件失败（{error}）");
        SendFailure {
            detail,
            ..SendFailure::source_io("open", error)
        }
    })?;
    if !file
        .metadata()
        .map_err(|error| SendFailure::source_io("metadata", error))?
        .is_file()
    {
        return Err(SendFailure::new(
            "metadata",
            "unsupported_file",
            "请选择普通文件",
        ));
    }
    progress(0, 1);
    let is_cancelled = || cancelled.load(Ordering::Acquire);
    let stopped = || SendFailure::new("send", "cancelled", "文件传输已取消");
    let read_error = |stage, error| {
        if is_cancelled() {
            stopped()
        } else {
            SendFailure::source_io(stage, error)
        }
    };
    let send_frame = |kind, stage, payload| {
        send(kind, payload).map_err(|error| SendFailure::new(stage, "write_failed", error))
    };
    let mut last_report = None;
    let mut buffer = vec![0; SEND_CHUNK];
    let (size, crc) = checksum_with_buffer(&mut file, &mut buffer, is_cancelled, |checked| {
        if report_preparation && preparation_due(last_report, Instant::now()) {
            send(MsgType::FilePreparing, checked.to_le_bytes().to_vec())
                .map_err(std::io::Error::other)?;
            last_report = Some(Instant::now());
        }
        Ok(())
    })
    .map_err(|error| read_error("checksum", error))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|error| SendFailure::source_io("seek", error))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| SendFailure::new("offer", "invalid_name", "文件名无法编码"))?;
    let mut offer = Writer::new();
    offer.str(&sanitize_filename(name)).u64(size).u32(crc);
    if is_cancelled() {
        return Err(stopped());
    }
    send_frame(MsgType::FileOffer, "offer", offer.finish())?;
    let confirmed_save = match wait(responses, cancelled, "accept")? {
        Reply::Accepted { confirmed_save } => confirmed_save,
        Reply::Failed(error) => return Err(SendFailure::new("accept", "peer_rejected", error)),
        Reply::Saved(_) => return Err(unexpected_reply("accept")),
    };
    if require_save && !confirmed_save {
        return Err(SendFailure::new(
            "accept",
            "save_ack_unsupported",
            "对端未承诺确认文件保存",
        ));
    }
    let mut seq = 0u32;
    let mut sent = 0u64;
    let mut sent_crc = 0;
    let mut last_percent = 0;
    loop {
        if let Ok(Reply::Failed(error)) = responses.try_recv() {
            return Err(SendFailure::new("chunk", "peer_rejected", error));
        }
        let n = read_chunk_until(&mut file, &mut buffer, is_cancelled)
            .map_err(|error| read_error("read", error))?;
        if n as u64 != (size - sent).min(SEND_CHUNK as u64) {
            return Err(SendFailure::new(
                "read",
                "source_changed",
                "源文件大小已更改",
            ));
        }
        if n == 0 {
            break;
        }
        sent_crc = roll_crc(sent_crc, &buffer[..n]);
        let mut chunk = Writer {
            buf: Vec::with_capacity(4 + n),
        };
        chunk.u32(seq).bytes(&buffer[..n]);
        if is_cancelled() {
            return Err(stopped());
        }
        send_frame(MsgType::FileChunk, "chunk", chunk.finish())?;
        seq = seq.wrapping_add(1);
        sent += n as u64;
        let percent = sent.saturating_mul(100) / size.max(1);
        if percent != last_percent {
            progress(sent, size);
            last_percent = percent;
        }
    }
    if sent_crc != crc {
        return Err(SendFailure::new(
            "checksum",
            "source_changed",
            "源文件内容已更改",
        ));
    }
    if is_cancelled() {
        return Err(stopped());
    }
    let mut done = Writer::new();
    done.u64(sent).u32(crc);
    send_frame(MsgType::FileDone, "done", done.finish())?;
    if confirmed_save {
        match wait(responses, cancelled, "save")? {
            Reply::Saved(location) => return Ok(Some(location)),
            Reply::Failed(error) => return Err(SendFailure::new("save", "peer_rejected", error)),
            _ => return Err(unexpected_reply("save")),
        }
    }
    Ok(None)
}

fn unexpected_reply(stage: &'static str) -> SendFailure {
    SendFailure::new(stage, "unexpected_reply", "收到意外的文件确认")
}

fn wait(
    responses: &Receiver<Reply>,
    cancelled: &AtomicBool,
    stage: &'static str,
) -> Result<Reply, SendFailure> {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(8) && !cancelled.load(Ordering::Acquire) {
        match responses.recv_timeout(Duration::from_millis(100)) {
            Ok(reply) => return Ok(reply),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => {
                return Err(SendFailure::new(
                    stage,
                    "disconnected",
                    "文件传输连接已断开",
                ))
            }
        }
    }
    Err(if cancelled.load(Ordering::Acquire) {
        SendFailure::new(stage, "cancelled", "文件传输已取消")
    } else {
        SendFailure::new(stage, "ack_timeout", "远端文件确认超时")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn direct_receive_preserves_collisions_and_cleans_up_failed_transfers() {
        let root = tempfile::tempdir().unwrap();
        let mut recv = DirectReceive::new(root.path().to_owned());
        let data = b"new";
        let crc = roll_crc(0, data);
        let mut offer = Writer::new();
        offer.str("../中文.txt").u64(3).u32(crc);
        let offer = offer.finish();
        let mut chunk = Writer::new();
        chunk.u32(0).bytes(data);
        let chunk = chunk.finish();
        let mut done = Writer::new();
        done.u64(3).u32(crc);
        let done = done.finish();
        recv.begin(&offer).unwrap();
        recv.write_chunk(&chunk).unwrap();
        assert!(!root.path().join("中文.txt").exists());
        std::fs::write(root.path().join("中文.txt"), b"old").unwrap();
        assert_eq!(recv.finish(&done).unwrap(), "Desktop/中文 (1).txt");
        assert_eq!(std::fs::read(root.path().join("中文.txt")).unwrap(), b"old");
        assert_eq!(
            std::fs::read(root.path().join("中文 (1).txt")).unwrap(),
            data
        );
        recv.begin(&offer).unwrap();
        assert!(recv.finish(&done).is_err());
        recv.begin(&offer).unwrap();
        recv.cancel_checked().unwrap();
        assert_eq!(root.path().read_dir().unwrap().count(), 2);
    }

    #[test]
    fn download_preparation_coalesces_reports_within_two_seconds() {
        let start = Instant::now();
        assert!(preparation_due(None, start));
        assert!(!preparation_due(
            Some(start),
            start + Duration::from_millis(1999)
        ));
        assert!(preparation_due(Some(start), start + Duration::from_secs(2)));
    }

    #[test]
    fn download_preparation_is_opt_in_and_cancellable_before_offer() {
        let path =
            std::env::temp_dir().join(format!("rcr-download-{}", rcremote::crypto::gen_token()));
        let size = (2 * SEND_CHUNK + 7) as u64;
        std::fs::write(&path, vec![0x5a; size as usize]).unwrap();
        let mut legacy_offer = Vec::new();

        for (subscribed, stop) in [(false, false), (true, false), (true, true)] {
            let (reply, responses) = std::sync::mpsc::channel();
            let cancelled = AtomicBool::new(false);
            let first_report = Cell::new(None);
            let offer = RefCell::new(None);
            let result = send_one_with_preparation(
                &path,
                &|kind, payload| {
                    match kind {
                        MsgType::FilePreparing => {
                            assert!(subscribed && offer.borrow().is_none());
                            let checked = u64::from_le_bytes(payload.try_into().unwrap());
                            if first_report.get().is_none() {
                                first_report.set(Some(checked));
                            }
                            if stop {
                                cancelled.store(true, Ordering::Release);
                            }
                        }
                        MsgType::FileOffer => {
                            offer.replace(Some(payload));
                            reply
                                .send(Reply::Accepted {
                                    confirmed_save: false,
                                })
                                .unwrap();
                        }
                        _ => assert!(!stop),
                    }
                    Ok(())
                },
                &responses,
                &cancelled,
                subscribed,
                |_, _| {},
            );

            assert_eq!(first_report.get(), subscribed.then_some(0));
            if stop {
                assert_eq!(result.unwrap_err(), "文件传输已取消");
                assert!(offer.into_inner().is_none());
            } else {
                assert!(result.unwrap().is_none());
                let payload = offer.into_inner().unwrap();
                let mut reader = Reader::new(&payload);
                assert!(reader.str().is_ok());
                assert_eq!(reader.u64().unwrap(), size);
                if subscribed {
                    assert_eq!(payload, legacy_offer);
                } else {
                    legacy_offer = payload;
                }
            }
        }

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn changed_source_cancels_legacy_transfer_without_sending_done() {
        let path =
            std::env::temp_dir().join(format!("rcr-changed-{}", rcremote::crypto::gen_token()));
        let original = b"original";
        for (changed, expected_error, expected_bytes) in [
            (&b"short"[..], "源文件大小已更改", 0),
            (&b"original and longer"[..], "源文件大小已更改", 0),
            (&b"modified"[..], "源文件内容已更改", original.len()),
        ] {
            std::fs::write(&path, original).unwrap();
            let (reply, responses) = std::sync::mpsc::channel();
            let sent = Cell::new(0);
            let aborted = Cell::new(false);
            let result = run(
                vec![path.clone()],
                |kind, payload| {
                    match kind {
                        MsgType::FileOffer => {
                            std::fs::write(&path, changed).unwrap();
                            reply
                                .send(Reply::Accepted {
                                    confirmed_save: false,
                                })
                                .unwrap();
                        }
                        MsgType::FileChunk => sent.set(sent.get() + payload.len() - 4),
                        _ => panic!("unexpected file frame: {}", kind as u16),
                    }
                    Ok(())
                },
                responses,
                || aborted.set(true),
                &AtomicBool::new(false),
                |_| {},
            );
            assert_eq!(result, expected_error);
            assert_eq!(sent.get(), expected_bytes);
            assert!(aborted.get());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn shared_catalog_exposes_regular_files_at_its_root() {
        let dir = std::env::temp_dir().join(format!("rcr-share-{}", rcremote::crypto::gen_token()));
        let subdir = dir.join("子目录");
        std::fs::create_dir_all(&subdir).unwrap();
        let document = dir.join("示例.txt");
        std::fs::write(&document, b"test").unwrap();
        let files = list_shared(&dir);
        assert_eq!(files, [("示例.txt".into(), 4)]);
        assert_eq!(decode_list(&encode_list(&files)), Some(files));
        assert_eq!(shared_file(&dir, "示例.txt"), Some(document.clone()));
        for name in ["..\\示例.txt", "子目录", "示例.txt:stream"] {
            assert!(shared_file(&dir, name).is_none());
        }
        std::fs::remove_file(document).unwrap();
        std::fs::remove_dir(subdir).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
