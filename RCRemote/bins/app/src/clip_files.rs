//! Authenticated file batches for the Windows clipboard.

use crate::transfer::{self, Reply, SendFailure};
use rcremote::clipboard::{self, WriteError, WriteReceipt};
use rcremote::filetx::RecvState;
use rcremote::proto::{Frame, MsgType};
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, mpsc::Receiver};
use std::time::{Duration, Instant};
use std::{cell::Cell, fs};

pub(crate) const CAPABILITY: &[u8] = &[1, 2, 3, 4];
pub(crate) const FLAG: u32 = 1 << 30;
const MAX_FILES: usize = transfer::MAX_SHARED_FILES;
const STALE: &str = "文件传输期间目标剪贴板已更改。";
const BUSY: &str = "目标剪贴板正被占用。";
const STAGING: &str = "无法创建接收临时文件，请检查可用空间及写入权限。";
const WRITING: &str = "无法写入接收文件，请检查可用空间及写入权限。";
const VERIFYING: &str = "接收文件校验或保存失败。";
const PUBLISHING: &str = "无法写入目标剪贴板。";

pub(crate) fn has_flag(seq: u32) -> bool {
    seq & FLAG != 0
}

pub(crate) fn local_change(seen: &mut u32) -> Option<(u32, Vec<PathBuf>)> {
    let sequence = clipboard::sequence_number();
    if *seen == sequence {
        return None;
    }
    let paths = clipboard::observe_file_paths(sequence, true)?;
    *seen = sequence;
    paths.map(|paths| (sequence, paths))
}

pub(crate) fn paste_paths(sequence: u32) -> Option<Option<Vec<PathBuf>>> {
    let deadline = Instant::now() + Duration::from_millis(250);
    while clipboard::sequence_number() == sequence {
        if let Some(paths) = clipboard::observe_file_paths(sequence, false) {
            return Some(paths);
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(12));
    }
    None
}

pub(crate) fn send_batch(
    paths: Vec<PathBuf>,
    send: impl Fn(MsgType, Vec<u8>) -> Result<(), String>,
    replies: Receiver<Reply>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    send_batch_checked(paths, send, replies, cancelled).map_err(|error| {
        if error.reason == "write_failed" {
            // The local writer can report a clipboard revision change while queued.
            error.detail
        } else {
            user_message(&error).to_owned()
        }
    })
}

pub(crate) fn send_batch_checked(
    paths: Vec<PathBuf>,
    send: impl Fn(MsgType, Vec<u8>) -> Result<(), String>,
    replies: Receiver<Reply>,
    cancelled: &AtomicBool,
) -> Result<(), SendFailure> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(SendFailure::new("selection", "file_count", ""));
    }
    for path in &paths {
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| SendFailure::source_io("selection", error))?;
        if !transfer::shareable(&metadata) {
            return Err(SendFailure::new("selection", "unsupported_file", ""));
        }
    }
    let started = Cell::new(false);
    let send_file = |kind, payload| {
        // Start the peer batch only after the first file is ready to offer.
        if !started.get() {
            send(
                MsgType::ClipboardFiles,
                (paths.len() as u16).to_le_bytes().to_vec(),
            )?;
            started.set(true);
        }
        send(kind, payload)
    };
    let result = paths.iter().try_for_each(|path| {
        transfer::send_one_checked(
            path,
            &send_file,
            &replies,
            cancelled,
            false,
            true,
            |_, _| {},
        )
        .map(|_| ())
        .map_err(|mut error| {
            if error.reason == "write_failed" && !started.get() {
                error.stage = "batch";
            }
            error
        })
    });
    if result.is_err() && started.get() {
        let _ = send(MsgType::FileCancel, Vec::new());
    }
    result
}

pub(crate) fn reason(error: &SendFailure) -> &'static str {
    if cfg!(windows) && matches!(error.os_code, Some(32 | 33)) {
        return "source_locked";
    }
    if error.reason != "peer_rejected" {
        return error.reason;
    }
    // The rejection field comes from the peer and may contain names or paths.
    match error.detail.as_str() {
        STALE => "target_changed",
        BUSY => "target_busy",
        STAGING => "target_staging",
        WRITING => "target_write",
        VERIFYING => "target_verify",
        PUBLISHING => "target_publish",
        _ => "peer_rejected",
    }
}

pub(crate) fn user_message(error: &SendFailure) -> &'static str {
    use crate::tr;
    match reason(error) {
        "file_count" => tr!("剪贴板文件数量超出支持范围。", "Too many clipboard files."),
        "unsupported_file" => tr!("请只复制普通文件，剪贴板传输不支持文件夹或链接。", "Copy regular files only. Clipboard transfer does not support folders or links."),
        "source_missing" => tr!("源文件已找不到，请重新复制文件。", "A source file is missing. Copy the files again."),
        "source_locked" => tr!("源文件正被占用，请关闭占用它的程序后重新复制。", "A source file is locked. Close the program using it and copy the files again."),
        "source_access_denied" => tr!("无法读取源文件，请检查读取权限后重新复制。", "Access to a source file was denied. Check read permissions and copy the files again."),
        "source_io" | "invalid_name" => tr!("无法读取源文件或文件名，请检查文件是否可用后重新复制。", "A source file or its name could not be read. Check that the file is available and copy it again."),
        "source_changed" => tr!("源文件在传输中发生了变化，请在保存完成后重新复制。", "A source file changed during transfer. Copy it again after saving it."),
        "ack_timeout" if error.stage == "save" => tr!("未收到对端保存确认，请先检查目标剪贴板，再决定是否重新复制。", "The receiver did not confirm the save. Check its clipboard before copying the files again."),
        "ack_timeout" => tr!("对端未确认接收请求，请确认目标窗口仍处于活动状态后重新复制。", "The receiver did not acknowledge the offer. Activate the destination window and copy the files again."),
        "target_changed" => tr!("传输期间目标剪贴板已更改，请准备粘贴时重新复制。", "The destination clipboard changed during transfer. Copy the files again when ready to paste."),
        "target_busy" => tr!("目标剪贴板正被占用，请稍后重新复制。", "The destination clipboard is busy. Copy the files again in a moment."),
        "target_staging" | "target_write" => tr!("对端无法写入接收文件，请检查可用空间及写入权限。", "The receiver could not write the files. Check available space and write permissions."),
        "target_verify" => tr!("对端无法校验或保存接收文件，请检查可用空间后重新复制。", "The receiver could not verify or save the files. Check available space and copy them again."),
        "target_publish" => tr!("对端无法将接收文件放入剪贴板，请重新复制。", "The receiver could not put the files on its clipboard. Copy the files again."),
        "save_ack_unsupported" | "unexpected_reply" => tr!("对端未提供有效的文件确认，请检查两端版本后重试。", "The receiver did not provide a valid file acknowledgement. Check the versions on both devices and retry."),
        "write_failed" | "disconnected" => tr!("文件传输连接中断，请在连接恢复后重新复制。", "The file transfer connection was interrupted. Copy the files again after reconnecting."),
        "cancelled" => tr!("剪贴板文件传输已取消。", "Clipboard file transfer was cancelled."),
        _ => tr!("对端拒绝了剪贴板文件传输，请确认剪贴板同步已启用后重新复制。", "The receiver rejected the clipboard transfer. Check that clipboard sync is enabled and copy the files again."),
    }
}

#[derive(Default)]
pub(crate) struct Incoming {
    batch: Option<Batch>,
    receipt: Option<(u32, WriteReceipt)>,
}

impl Incoming {
    pub(crate) fn receipt(&self, id: u32) -> Result<WriteReceipt, &'static str> {
        self.receipt
            .as_ref()
            .filter(|(seq, _)| *seq == id)
            .map(|(_, receipt)| receipt.clone())
            .ok_or("粘贴已取消：文件剪贴板尚未同步。")
    }

    pub(crate) fn prepare_paste(&self, id: u32) -> Result<WriteReceipt, &'static str> {
        let receipt = self.receipt(id)?;
        match crate::clip_sync::retry_for_paste(|| receipt.is_current()) {
            Some(true) => Ok(receipt),
            Some(false) => Err("粘贴已取消：被控端剪贴板已更改。"),
            None => Err("粘贴已取消：被控端剪贴板正被占用，请重试。"),
        }
    }

    pub(crate) fn handle(&mut self, frame: Frame, source: u64) -> Option<Frame> {
        self.handle_with(frame, |paths, sequence| {
            clipboard::set_synchronized_files(paths, sequence, source)
        })
    }

    pub(crate) fn handle_with(
        &mut self,
        frame: Frame,
        write: impl Fn(&[PathBuf], u32) -> Result<WriteReceipt, WriteError>,
    ) -> Option<Frame> {
        let kind = MsgType::from_u16(frame.msg_type)?;
        let id = frame.seq;
        if kind == MsgType::ClipboardFiles {
            self.receipt = None;
            self.batch = None;
            return match Batch::new(id, &frame.payload) {
                Ok(batch) => {
                    self.batch = Some(batch);
                    None
                }
                Err(error) => Some(reply(MsgType::FileResult, id, Err(error))),
            };
        }
        let batch = match self.batch.as_mut().filter(|batch| batch.id == id) {
            Some(batch) => batch,
            None if matches!(kind, MsgType::FileOffer) => {
                return Some(reply(
                    MsgType::FileAccept,
                    id,
                    Err("剪贴板文件批次已失效。".into()),
                ));
            }
            None => return None,
        };
        let (kind, result) = match kind {
            MsgType::FileOffer => (MsgType::FileAccept, batch.offer(&frame.payload)),
            MsgType::FileChunk => match batch.chunk(&frame.payload) {
                Ok(()) => return None,
                Err(error) => (MsgType::FileResult, Err(error)),
            },
            MsgType::FileDone => (
                MsgType::FileResult,
                batch.finish(&frame.payload).and_then(|last| {
                    if last {
                        self.receipt = Some((id, batch.publish(write)?));
                    }
                    Ok(())
                }),
            ),
            MsgType::FileCancel => {
                self.batch = None;
                return None;
            }
            _ => return None,
        };
        if result.is_err() || batch.published {
            self.batch = None;
        }
        Some(reply(kind, id, result))
    }
}

fn reply(kind: MsgType, seq: u32, result: Result<(), String>) -> Frame {
    let payload = transfer::response(
        result.is_ok(),
        &result.err().unwrap_or_default(),
        kind == MsgType::FileAccept,
    );
    Frame::new(kind, seq, payload)
}

struct Batch {
    id: u32,
    expected: usize,
    sequence: u32,
    root: PathBuf,
    directories: Vec<PathBuf>,
    files: Vec<PathBuf>,
    receiving: Option<RecvState>,
    published: bool,
}

impl Batch {
    fn new(id: u32, payload: &[u8]) -> Result<Self, String> {
        Self::new_in(id, payload, &crate::paths::received_dir().join("Clipboard"))
    }

    fn new_in(id: u32, payload: &[u8], parent: &Path) -> Result<Self, String> {
        let expected =
            u16::from_le_bytes(payload.try_into().map_err(|_| "无效的剪贴板批次。")?) as usize;
        if !(1..=MAX_FILES).contains(&expected) {
            return Err("剪贴板文件数量超出支持范围。".into());
        }
        let sequence = clipboard::sequence_number();
        fs::create_dir_all(parent).map_err(|_| STAGING)?;
        let root = parent.join(rcremote::crypto::gen_token());
        fs::create_dir(&root).map_err(|_| STAGING)?;
        Ok(Self {
            id,
            expected,
            sequence,
            root,
            directories: Vec::new(),
            files: Vec::new(),
            receiving: None,
            published: false,
        })
    }

    fn offer(&mut self, payload: &[u8]) -> Result<(), String> {
        if self.receiving.is_some() || self.files.len() >= self.expected {
            return Err("无效的剪贴板文件顺序。".into());
        }
        // Distinct directories let a single clipboard selection include equal basenames.
        let dir = self.root.join((self.files.len() + 1).to_string());
        fs::create_dir(&dir).map_err(|_| STAGING)?;
        self.directories.push(dir.clone());
        let mut recv = RecvState::new(dir);
        recv.begin(payload).map_err(|_| STAGING)?;
        self.receiving = Some(recv);
        Ok(())
    }

    fn chunk(&mut self, payload: &[u8]) -> Result<(), String> {
        self.receiving
            .as_mut()
            .ok_or("未收到剪贴板文件信息。")?
            .write_chunk(payload)
            .map_err(|_| WRITING)?;
        Ok(())
    }

    fn finish(&mut self, payload: &[u8]) -> Result<bool, String> {
        let mut recv = self.receiving.take().ok_or("未收到剪贴板文件信息。")?;
        self.files
            .push(recv.finish(payload).map_err(|_| VERIFYING)?);
        Ok(self.files.len() == self.expected)
    }

    fn publish(
        &mut self,
        write: impl Fn(&[PathBuf], u32) -> Result<WriteReceipt, WriteError>,
    ) -> Result<WriteReceipt, String> {
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match write(&self.files, self.sequence) {
                Ok(receipt) => {
                    self.published = true;
                    return Ok(receipt);
                }
                Err(WriteError::Busy) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(15))
                }
                Err(WriteError::Stale) => return Err(STALE.into()),
                Err(WriteError::Busy) => return Err(BUSY.into()),
                Err(_) => return Err(PUBLISHING.into()),
            }
        }
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        self.receiving = None;
        for path in &self.files {
            let _ = fs::remove_file(path);
        }
        for path in &self.directories {
            let _ = fs::remove_dir(path);
        }
        let _ = fs::remove_dir(&self.root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::proto::Writer;
    use std::{cell::RefCell, sync::mpsc};

    #[test]
    fn missing_save_ack_aborts_batch_and_a_new_attempt_can_succeed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("source.txt");
        fs::write(&path, b"content").unwrap();
        for confirmed_save in [false, true] {
            let (reply, replies) = mpsc::channel();
            let frames = RefCell::new(Vec::new());
            let result = send_batch_checked(
                vec![path.clone()],
                |kind, _| {
                    frames.borrow_mut().push(kind);
                    match kind {
                        MsgType::FileOffer => {
                            reply.send(Reply::Accepted { confirmed_save }).unwrap()
                        }
                        MsgType::FileDone => reply.send(Reply::Saved(String::new())).unwrap(),
                        _ => {}
                    }
                    Ok(())
                },
                replies,
                &AtomicBool::new(false),
            );
            let mut expected = vec![MsgType::ClipboardFiles, MsgType::FileOffer];
            if confirmed_save {
                result.unwrap();
                expected.extend([MsgType::FileChunk, MsgType::FileDone]);
            } else {
                assert_eq!(reason(&result.unwrap_err()), "save_ack_unsupported");
                expected.push(MsgType::FileCancel);
            }
            assert_eq!(frames.into_inner(), expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn locked_first_file_does_not_start_a_peer_batch() {
        use std::os::windows::fs::OpenOptionsExt;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("source.txt");
        fs::write(&path, b"content").unwrap();
        let _lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let (_reply, replies) = mpsc::channel();
        let error = send_batch_checked(
            vec![path],
            |_, _| panic!("an unreadable first file must not start the batch"),
            replies,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(reason(&error), "source_locked");
    }

    #[test]
    fn peer_errors_use_only_recognized_path_free_messages() {
        let private = r"C:\Users\someone\private.txt";
        let error = SendFailure::new("save", "peer_rejected", private);
        assert_eq!(reason(&error), "peer_rejected");
        assert!(!user_message(&error).contains(private));
        let stale = SendFailure::new("save", "peer_rejected", STALE);
        assert_eq!(reason(&stale), "target_changed");
    }

    #[test]
    fn equal_names_are_independent_and_a_stale_clipboard_discards_the_batch() {
        let temp =
            std::env::temp_dir().join(format!("rcr-clipboard-{}", rcremote::crypto::gen_token()));
        let id = FLAG | 1;
        let batch = Batch::new_in(id, &[2, 0], &temp).unwrap();
        let mut incoming = Incoming {
            batch: Some(batch),
            receipt: None,
        };
        let accept = |incoming: &mut Incoming, data: &[u8], stale: bool| {
            let crc = rcremote::filetx::roll_crc(0, data);
            let mut offer = Writer::new();
            offer.str("资料.txt").u64(data.len() as u64).u32(crc);
            assert_eq!(
                incoming
                    .handle_with(
                        Frame::new(MsgType::FileOffer, id, offer.finish()),
                        |_, _| unreachable!()
                    )
                    .unwrap()
                    .payload[0],
                1
            );
            let mut chunk = Writer::new();
            chunk.u32(0).bytes(data);
            assert!(incoming
                .handle_with(
                    Frame::new(MsgType::FileChunk, id, chunk.finish()),
                    |_, _| unreachable!()
                )
                .is_none());
            let mut done = Writer::new();
            done.u64(data.len() as u64).u32(crc);
            let result = incoming.handle_with(
                Frame::new(MsgType::FileDone, id, done.finish()),
                |paths, _| {
                    assert!(stale);
                    assert_eq!(paths.len(), 2);
                    assert_ne!(paths[0], paths[1]);
                    assert_eq!(fs::read(&paths[0]).unwrap(), b"old");
                    assert_eq!(fs::read(&paths[1]).unwrap(), b"new");
                    Err(WriteError::Stale)
                },
            );
            assert_eq!(result.unwrap().payload[0], u8::from(!stale));
        };
        accept(&mut incoming, b"old", false);
        assert!(incoming.receipt(id).is_err());
        accept(&mut incoming, b"new", true);
        assert!(incoming.receipt(id).is_err());
        fs::remove_dir(temp).unwrap();
    }
}
