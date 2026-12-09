use super::{
    accepts_file_frame, reply_ping, send_error, send_file_result, start_download, Download,
};
use crate::clip_sync::{send_parts, ClipboardSync};
use crate::transfer::{self, DOWNLOAD_FLAG};
use rcremote::clipboard::WriteReceipt;
use rcremote::filetx::RecvState;
use rcremote::net::{ConnReader, ConnWriter};
use rcremote::proto::{Frame, MsgType, Writer, DOWNLOAD_PROGRESS_QUERY};
use rcremote::{info, util, warn2};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

struct PasteTicket<R>(Mutex<Option<(u32, R)>>);

impl<R> PasteTicket<R> {
    fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn clear(&self) {
        self.0.lock().unwrap().take();
    }

    fn prepare(
        &self,
        frame: &Frame,
        alive: &AtomicBool,
        prepare: impl FnOnce(u32) -> Result<R, &'static str>,
    ) -> (Frame, Option<&'static str>) {
        let error = if frame.seq == 0 || !frame.payload.is_empty() {
            Some("粘贴已取消：无效的剪贴板准备请求。")
        } else {
            self.clear();
            prepare(frame.seq)
                .and_then(|receipt| {
                    let mut ticket = self.0.lock().unwrap();
                    if !alive.load(Ordering::Acquire) {
                        return Err("粘贴已取消：会话已结束。");
                    }
                    *ticket = Some((frame.seq, receipt));
                    Ok(())
                })
                .err()
        };
        let reply = Frame::new(
            MsgType::PreparePaste,
            frame.seq,
            vec![u8::from(error.is_none())],
        );
        (reply, error)
    }

    fn check(
        &self,
        seq: u32,
        holds_modifier: bool,
        is_current: impl FnOnce(&R) -> Option<bool>,
    ) -> Result<(), &'static str> {
        if seq == 0 {
            return Ok(());
        }
        let receipt = {
            let mut ticket = self.0.lock().unwrap();
            if ticket.as_ref().is_some_and(|(id, _)| *id == seq) {
                ticket.take().map(|(_, receipt)| receipt)
            } else {
                None
            }
        };
        if !holds_modifier {
            return Err("粘贴已取消：快捷键状态已更改。");
        }
        let receipt = receipt.ok_or("粘贴已取消：剪贴板准备票据已失效。")?;
        match is_current(&receipt) {
            Some(true) => Ok(()),
            Some(false) => Err("粘贴已取消：被控端剪贴板已更改。"),
            None => Err("粘贴已取消：被控端剪贴板正被占用，请重试。"),
        }
    }
}

struct PasteContext {
    ticket: Arc<PasteTicket<WriteReceipt>>,
    alive: Arc<AtomicBool>,
    control: Arc<Mutex<ConnWriter>>,
}

pub(super) struct Worker {
    ticket: Arc<PasteTicket<WriteReceipt>>,
    errors: mpsc::Sender<(u32, &'static str)>,
    thread: JoinHandle<()>,
}

impl Worker {
    pub(super) fn start(
        mut reader: ConnReader,
        writer: ConnWriter,
        control: Arc<Mutex<ConnWriter>>,
        alive: Arc<AtomicBool>,
        session: u64,
    ) -> Self {
        let ticket = Arc::new(PasteTicket::new());
        let paste = PasteContext {
            ticket: ticket.clone(),
            alive,
            control,
        };
        let (errors, pending_errors) = mpsc::channel::<(u32, &'static str)>();
        let thread = thread::spawn(move || {
            let writer = Arc::new(Mutex::new(writer));
            let mut traffic = Traffic::new(session);
            let result = traffic.receive(&mut reader, &writer, &paste, &pending_errors);
            let was_alive = paste.alive.swap(false, Ordering::AcqRel);
            paste.ticket.clear();
            reader.shutdown();
            if was_alive {
                if let Err(error) = result {
                    warn2!("[host:{session:016x}] bulk_ended error={error}");
                }
            }
        });
        Self {
            ticket,
            errors,
            thread,
        }
    }

    pub(super) fn check_paste(&self, seq: u32, holds_modifier: bool) -> Result<(), &'static str> {
        self.ticket
            .check(seq, holds_modifier, WriteReceipt::is_current)
    }

    pub(super) fn paste_error(&self, seq: u32, reason: &'static str) {
        let _ = self.errors.send((seq, reason));
    }

    pub(super) fn clear_paste(&self) {
        self.ticket.clear();
    }

    pub(super) fn join(self) {
        let _ = self.thread.join();
    }
}

/// Owned by the bulk worker after negotiation and by the control loop for legacy sessions.
pub(super) struct Traffic {
    session: u64,
    clipboard: ClipboardSync,
    clipboard_mode_seen: bool,
    recv: RecvState,
    receiving_file: Option<u32>,
    download: Arc<Mutex<Option<Download>>>,
    progress_request: Option<u32>,
}

impl Traffic {
    pub(super) fn new(session: u64) -> Self {
        let recv_dir = crate::paths::received_dir();
        let _ = std::fs::create_dir_all(&recv_dir);
        Self::with_recv_dir(session, recv_dir)
    }

    fn with_recv_dir(session: u64, recv_dir: PathBuf) -> Self {
        Self {
            session,
            clipboard: ClipboardSync::new(false).for_host(session),
            clipboard_mode_seen: false,
            recv: RecvState::new(recv_dir),
            receiving_file: None,
            download: Arc::default(),
            progress_request: None,
        }
    }

    pub(super) fn ready_to_paste(&mut self, seq: u32) -> Result<(), &'static str> {
        self.clipboard.ready_to_paste(seq)
    }

    pub(super) fn poll(&mut self, writer: &Mutex<ConnWriter>) -> Result<(), String> {
        if let Some((kind, payload)) = self.clipboard.poll(false) {
            send_parts(kind, payload, |part, bytes| {
                writer.lock().unwrap().send(&Frame::new(kind, part, bytes))
            })
            .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub(super) fn handle_legacy(
        &mut self,
        frame: Frame,
        writer: &Arc<Mutex<ConnWriter>>,
    ) -> Result<(), String> {
        self.handle(frame, writer, None)
    }

    fn receive(
        &mut self,
        reader: &mut ConnReader,
        writer: &Arc<Mutex<ConnWriter>>,
        paste: &PasteContext,
        errors: &mpsc::Receiver<(u32, &'static str)>,
    ) -> Result<(), String> {
        while paste.alive.load(Ordering::Acquire) && !util::is_shutdown() {
            for (seq, reason) in errors.try_iter() {
                send_error(&paste.control, seq, reason)?;
            }
            self.poll(writer)?;
            if let Some(frame) = reader.recv().map_err(|error| error.to_string())? {
                if frame.uses_bulk_stream() && paste.alive.load(Ordering::Acquire) {
                    self.handle(frame, writer, Some(paste))?;
                }
            }
        }
        Ok(())
    }

    fn handle(
        &mut self,
        frame: Frame,
        writer: &Arc<Mutex<ConnWriter>>,
        paste: Option<&PasteContext>,
    ) -> Result<(), String> {
        let Some(kind) = MsgType::from_u16(frame.msg_type) else {
            return Ok(());
        };
        let session = self.session;
        match kind {
            MsgType::Ping => Self::on_bulk(reply_ping(writer, frame.seq), paste)?,
            MsgType::ClipboardMode => {
                if let [mode @ 0..=1] = frame.payload.as_slice() {
                    self.clipboard_mode_seen = true;
                    if *mode == 0 {
                        if let Some(paste) = paste {
                            paste.ticket.clear();
                        }
                    }
                    self.clipboard.set_enabled(*mode == 1);
                }
            }
            MsgType::ClipboardImageCapability => {
                if self.clipboard.accept_image_capability(&frame.payload) {
                    writer
                        .lock()
                        .unwrap()
                        .send(&frame)
                        .map_err(|error| error.to_string())?;
                }
            }
            MsgType::ClipboardSync | MsgType::ClipboardImage => {
                if let Some(paste) = paste {
                    paste.ticket.clear();
                }
                if self.clipboard_mode_seen {
                    self.clipboard.receive_part(kind, frame.seq, &frame.payload);
                } else if kind == MsgType::ClipboardSync {
                    if let Some(text) = crate::clip_sync::decode_text(&frame.payload) {
                        rcremote::clipboard::set_synchronized_text(
                            &text,
                            rcremote::clipboard::sequence_number(),
                        );
                    }
                }
            }
            MsgType::ClipboardRequest if !self.clipboard_mode_seen => {
                if let Some(text) = rcremote::clipboard::get_text() {
                    let mut out = Writer::new();
                    out.str(&text);
                    Self::on_bulk(
                        writer.lock().unwrap().send(&Frame::new(
                            MsgType::ClipboardSync,
                            frame.seq,
                            out.finish(),
                        )),
                        paste,
                    )?;
                }
            }
            MsgType::PreparePaste => {
                if let Some(paste) = paste {
                    let (reply, error) = paste.ticket.prepare(&frame, &paste.alive, |transfer| {
                        self.clipboard.prepare_remote_paste(transfer)
                    });
                    writer
                        .lock()
                        .unwrap()
                        .send(&reply)
                        .map_err(|error| error.to_string())?;
                    if let Some(reason) = error {
                        send_error(&paste.control, frame.seq, reason)?;
                    }
                }
            }
            MsgType::FileQuery if frame.payload.is_empty() => {
                let files = transfer::list_shared(&crate::paths::shared_dir());
                let list = Frame::new(MsgType::FileList, frame.seq, transfer::encode_list(&files));
                writer
                    .lock()
                    .unwrap()
                    .send(&list)
                    .map_err(|error| error.to_string())?;
            }
            MsgType::FileQuery
                if frame.seq & DOWNLOAD_FLAG != 0 && frame.payload == DOWNLOAD_PROGRESS_QUERY =>
            {
                self.progress_request = Some(frame.seq);
            }
            MsgType::FileRequest if frame.seq & DOWNLOAD_FLAG != 0 => {
                let report_preparation = self.progress_request.take() == Some(frame.seq);
                let result = start_download(frame, &self.download, writer, report_preparation);
                if paste.is_some() {
                    result?;
                }
            }
            MsgType::FileAccept | MsgType::FileResult | MsgType::FileCancel
                if frame.seq & DOWNLOAD_FLAG != 0 =>
            {
                if kind == MsgType::FileCancel && self.progress_request == Some(frame.seq) {
                    self.progress_request = None;
                }
                let mut active = self.download.lock().unwrap();
                if let Some(job) = active.as_ref().filter(|job| job.id == frame.seq) {
                    let accepted = if kind == MsgType::FileCancel {
                        false
                    } else {
                        let reply = transfer::reply(kind, &frame.payload);
                        let accepted = matches!(reply, transfer::Reply::Accepted { .. });
                        let _ = job.replies.send(reply);
                        accepted
                    };
                    if !accepted {
                        job.cancelled.store(true, Ordering::Release);
                        active.take();
                    }
                }
            }
            MsgType::FileOffer => {
                let mut out = Writer::new();
                match self.recv.begin(&frame.payload) {
                    Ok((name, size)) => {
                        self.receiving_file = Some(frame.seq);
                        info!("[host:{session:016x}] file_accepted bytes={size}");
                        out.u8(1).str(&name).u8(1);
                    }
                    Err(_) => {
                        warn2!("[host:{session:016x}] file_offer_rejected");
                        out.u8(0).str("远端无法接收文件，可能存在同名文件");
                    }
                }
                Self::on_bulk(
                    writer.lock().unwrap().send(&Frame::new(
                        MsgType::FileAccept,
                        frame.seq,
                        out.finish(),
                    )),
                    paste,
                )?;
            }
            MsgType::FileChunk if accepts_file_frame(self.receiving_file, frame.seq) => {
                if self.recv.write_chunk(&frame.payload).is_err() {
                    self.receiving_file = None;
                    self.recv.cancel();
                    warn2!("[host:{session:016x}] file_chunk_rejected");
                    send_file_result(writer, frame.seq, false, "写入远端文件失败")?;
                }
            }
            MsgType::FileDone if accepts_file_frame(self.receiving_file, frame.seq) => {
                self.receiving_file = None;
                let saved = self.recv.finish(&frame.payload).is_ok();
                if saved {
                    info!("[host:{session:016x}] file_saved");
                } else {
                    warn2!("[host:{session:016x}] file_integrity_check_failed");
                }
                send_file_result(
                    writer,
                    frame.seq,
                    saved,
                    if saved { "" } else { "远端校验失败" },
                )?;
            }
            MsgType::FileCancel if accepts_file_frame(self.receiving_file, frame.seq) => {
                self.receiving_file = None;
                self.recv.cancel();
                info!("对端取消了文件传输");
            }
            _ => {}
        }
        Ok(())
    }

    // Legacy handlers ignored these writes. A negotiated stream cannot
    // keep reading after a partial write has broken its frame boundaries.
    fn on_bulk(result: std::io::Result<()>, paste: Option<&PasteContext>) -> Result<(), String> {
        if paste.is_some() {
            result.map_err(|error| error.to_string())
        } else {
            Ok(())
        }
    }
}

impl Drop for Traffic {
    fn drop(&mut self) {
        if let Some(job) = self.download.lock().unwrap().take() {
            job.cancelled.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests;
