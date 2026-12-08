//! Ordered transfers over the authenticated connection.

use rcremote::filetx::{checksum_with_progress, read_chunk, sanitize_filename, FILE_CHUNK};
use rcremote::proto::{MsgType, Reader, Writer};
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

pub const DOWNLOAD_FLAG: u32 = 1 << 31;
pub const MAX_SHARED_FILES: usize = 200;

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

fn shareable(metadata: &std::fs::Metadata) -> bool {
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

pub enum Reply {
    Accepted { confirmed_save: bool },
    Saved,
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
        (MsgType::FileResult, true) => Reply::Saved,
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
    for (index, path) in paths.iter().enumerate() {
        match send_one(path, &send, &responses, cancelled, |done, size| {
            let percent = done.saturating_mul(100) / size.max(1);
            progress(format!(
                "正在发送文件 {}/{}  /  {percent}%",
                index + 1,
                total
            ));
        }) {
            Ok(false) => unconfirmed += 1,
            Ok(true) => {}
            Err(error) => {
                cancel();
                return error;
            }
        }
    }
    if unconfirmed == 0 {
        format!("已保存到远端  /  {total} 个文件")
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
) -> Result<bool, String> {
    send_one_with_preparation(path, send, responses, cancelled, false, progress)
}

fn preparation_heartbeat(last: &mut Option<Instant>, now: Instant, checked: u64) -> Option<Vec<u8>> {
    if last.is_some_and(|t| now.duration_since(t) < Duration::from_secs(2)) {
        return None;
    }
    *last = Some(now);
    Some(checked.to_le_bytes().to_vec())
}

pub(crate) fn send_one_with_preparation(
    path: &Path,
    send: &impl Fn(MsgType, Vec<u8>) -> Result<(), String>,
    responses: &Receiver<Reply>,
    cancelled: &AtomicBool,
    report_preparation: bool,
    progress: impl Fn(u64, u64),
) -> Result<bool, String> {
    let mut file = File::open(path).map_err(|error| format!("打开文件失败（{error}）"))?;
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("请选择普通文件".into());
    }
    progress(0, 1);
    let is_cancelled = || cancelled.load(Ordering::Acquire);
    let mut last_report = None;
    let (size, crc) = checksum_with_progress(&mut file, is_cancelled, |checked| {
        if report_preparation {
            if let Some(payload) = preparation_heartbeat(&mut last_report, Instant::now(), checked) {
                send(MsgType::FilePreparing, payload).map_err(std::io::Error::other)?;
            }
        }
        Ok(())
    })
    .map_err(|error| {
        if is_cancelled() {
            "文件传输已取消".into()
        } else {
            error.to_string()
        }
    })?;
    file.seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("文件名无法编码")?;
    let mut offer = Writer::new();
    offer.str(&sanitize_filename(name)).u64(size).u32(crc);
    if is_cancelled() {
        return Err("文件传输已取消".into());
    }
    send(MsgType::FileOffer, offer.finish())?;
    let confirmed_save = match wait(responses, cancelled)? {
        Reply::Accepted { confirmed_save } => confirmed_save,
        Reply::Failed(error) => return Err(error),
        Reply::Saved => return Err("收到意外的文件确认".into()),
    };
    let mut buffer = vec![0; FILE_CHUNK];
    let mut seq = 0u32;
    let mut sent = 0u64;
    let mut last_percent = 0;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err("文件传输已取消".into());
        }
        if let Ok(Reply::Failed(error)) = responses.try_recv() {
            return Err(error);
        }
        let n = read_chunk(&mut file, &mut buffer).map_err(|error| error.to_string())?;
        if n == 0 {
            break;
        }
        let mut chunk = Writer::new();
        chunk.u32(seq).bytes(&buffer[..n]);
        send(MsgType::FileChunk, chunk.finish())?;
        seq = seq.wrapping_add(1);
        sent += n as u64;
        let percent = sent.saturating_mul(100) / size.max(1);
        if percent != last_percent {
            progress(sent, size);
            last_percent = percent;
        }
    }
    let mut done = Writer::new();
    done.u64(sent).u32(crc);
    send(MsgType::FileDone, done.finish())?;
    if confirmed_save {
        match wait(responses, cancelled)? {
            Reply::Saved => {}
            Reply::Failed(error) => return Err(error),
            _ => return Err("收到意外的文件确认".into()),
        }
    }
    Ok(confirmed_save)
}

fn wait(responses: &Receiver<Reply>, cancelled: &AtomicBool) -> Result<Reply, String> {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(8) && !cancelled.load(Ordering::Acquire) {
        match responses.recv_timeout(Duration::from_millis(100)) {
            Ok(reply) => return Ok(reply),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Err("文件传输连接已断开".into()),
        }
    }
    Err(if cancelled.load(Ordering::Acquire) {
        "文件传输已取消".into()
    } else {
        "远端文件确认超时".into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_heartbeat_reports_advancing_bytes_without_flooding_the_session() {
        let start = Instant::now();
        let mut last = None;
        for second in 0u64..125 {
            let checked = second * FILE_CHUNK as u64;
            let payload = preparation_heartbeat(&mut last, start + Duration::from_secs(second), checked);
            assert_eq!(payload, (second % 2 == 0).then(|| checked.to_le_bytes().to_vec()));
        }
    }

    #[test]
    fn download_preparation_is_opt_in_and_cancellable_before_offer() {
        let path = std::env::temp_dir().join(format!("rcr-download-{}", rcremote::crypto::gen_token()));
        std::fs::write(&path, b"test file").unwrap();
        let (reply, responses) = std::sync::mpsc::channel();

        for (subscribed, stop) in [(false, false), (true, false), (true, true)] {
            let cancelled = AtomicBool::new(false);
            let kinds = std::cell::RefCell::new(Vec::new());
            let result = send_one_with_preparation(&path, &|kind, payload| {
                kinds.borrow_mut().push(kind);
                match kind {
                    MsgType::FilePreparing => {
                        assert!(subscribed);
                        assert_eq!(payload.len(), 8);
                        if stop {
                            cancelled.store(true, Ordering::Release);
                        }
                    }
                    MsgType::FileOffer => {
                        assert!(reply.send(Reply::Accepted { confirmed_save: false }).is_ok());
                    }
                    _ => {}
                }
                Ok(())
            }, &responses, &cancelled, subscribed, |_, _| {});
            let kinds = kinds.into_inner();
            if stop {
                assert!(result.is_err());
                assert_eq!(kinds, [MsgType::FilePreparing]);
            } else {
                assert!(!result.unwrap());
                let prep_count = kinds.iter().take_while(|&&kind| kind == MsgType::FilePreparing).count();
                assert_eq!(prep_count > 0, subscribed);
                assert_eq!(kinds[prep_count..], [MsgType::FileOffer, MsgType::FileChunk, MsgType::FileDone]);
            }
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
