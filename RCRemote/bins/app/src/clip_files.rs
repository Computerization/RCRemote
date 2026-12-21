//! Authenticated file batches for the Windows clipboard.

use crate::transfer::{self, Reply};
use rcremote::clipboard::{self, WriteError, WriteReceipt};
use rcremote::filetx::RecvState;
use rcremote::proto::{Frame, MsgType};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, mpsc::Receiver};
use std::time::{Duration, Instant};

pub(crate) const CAPABILITY: &[u8] = &[1, 2, 3, 4];
pub(crate) const FLAG: u32 = 1 << 30;
const MAX_FILES: usize = transfer::MAX_SHARED_FILES;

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
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(crate::tr!("剪贴板文件数量超出支持范围。", "Too many clipboard files.").into());
    }
    for path in &paths {
        let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
        if !transfer::shareable(&metadata) {
            return Err(crate::tr!(
                "剪贴板文件同步支持普通文件。",
                "Clipboard file sync requires regular files."
            )
            .into());
        }
    }
    send(
        MsgType::ClipboardFiles,
        (paths.len() as u16).to_le_bytes().to_vec(),
    )?;
    let result = paths.iter().try_for_each(|path| {
        transfer::send_one(path, &send, &replies, cancelled, |_, _| {}).map(|_| ())
    });
    if result.is_err() {
        let _ = send(MsgType::FileCancel, Vec::new());
    }
    result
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
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let root = parent.join(rcremote::crypto::gen_token());
        fs::create_dir(&root).map_err(|error| error.to_string())?;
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
        fs::create_dir(&dir).map_err(|error| error.to_string())?;
        self.directories.push(dir.clone());
        let mut recv = RecvState::new(dir);
        recv.begin(payload)?;
        self.receiving = Some(recv);
        Ok(())
    }

    fn chunk(&mut self, payload: &[u8]) -> Result<(), String> {
        self.receiving
            .as_mut()
            .ok_or("未收到剪贴板文件信息。")?
            .write_chunk(payload)?;
        Ok(())
    }

    fn finish(&mut self, payload: &[u8]) -> Result<bool, String> {
        let mut recv = self.receiving.take().ok_or("未收到剪贴板文件信息。")?;
        self.files.push(recv.finish(payload)?);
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
                Err(WriteError::Stale) => return Err("文件传输期间目标剪贴板已更改。".into()),
                Err(_) => return Err("无法写入目标剪贴板。".into()),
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
