//! Reliable file and clipboard traffic, separate from the input stream.

use super::{download_frame, emit, transfer, ClipboardSync, NetEvent, Outbox, Transfers, DOWNLOAD_FLAG};
use rcremote::net::ConnReader;
use rcremote::proto::{Frame, MsgType};
use std::sync::{atomic::Ordering, mpsc::Sender, Mutex};
use std::time::Instant;

#[cfg(windows)]
use crate::clip_files;

pub(super) fn receive(
    mut reader: ConnReader,
    out: &Outbox,
    transfers: &Transfers,
    clipboard: &Mutex<ClipboardSync>,
    events: &Sender<NetEvent>,
    session: u64,
) {
    while !out.closed.load(Ordering::Acquire) {
        transfers.stop_download(out, events, session, |job| job.timeout(Instant::now()));
        match reader.recv() {
            Ok(Some(frame)) if frame.uses_bulk_stream() => {
                dispatch(frame, out, transfers, clipboard, events, session);
            }
            Ok(Some(_)) | Err(_) => {
                out.close();
                reader.shutdown();
                break;
            }
            Ok(None) => {}
        }
    }
}

pub(super) fn dispatch(
    f: Frame,
    out: &Outbox,
    transfers: &Transfers,
    clipboard: &Mutex<ClipboardSync>,
    events: &Sender<NetEvent>,
    event_session: u64,
) {
    #[cfg(windows)]
    if f.seq & DOWNLOAD_FLAG != 0 && clip_files::has_flag(f.seq)
        && matches!(MsgType::from_u16(f.msg_type), Some(MsgType::ClipboardFiles | MsgType::FileOffer | MsgType::FileChunk | MsgType::FileDone | MsgType::FileCancel))
    {
        let kind = MsgType::from_u16(f.msg_type).unwrap();
        let id = f.seq;
        let mut incoming = out.incoming_clipboard_files.lock().unwrap();
        let enabled = out.clipboard_files_enabled.load(Ordering::Acquire)
            && out.clipboard_files.load(Ordering::Acquire)
            && super::CLIPBOARD_FOCUS.lock().unwrap().can_receive_files(event_session);
        if kind == MsgType::ClipboardFiles && enabled {
            out.clipboard_epoch.fetch_add(1, Ordering::AcqRel);
        }
        if enabled {
            if let Some(reply) = incoming.handle_with(f, |paths, sequence| {
                use rcremote::clipboard::{self, WriteError};
                let focus = super::CLIPBOARD_FOCUS.lock().unwrap();
                if !focus.can_receive_files(event_session) || !out.clipboard_files_enabled.load(Ordering::Acquire) {
                    return Err(WriteError::Stale);
                }
                clipboard::set_synchronized_files(paths, sequence, event_session)
            }) {
                if reply.payload.first() == Some(&0) {
                    emit(events, NetEvent::FileStatus {
                        session: event_session,
                        message: match transfer::reply(MsgType::FileResult, &reply.payload) {
                            transfer::Reply::Failed(message) => message,
                            _ => unreachable!(),
                        },
                    });
                } else if kind == MsgType::FileDone && incoming.receipt(id).is_ok() {
                    emit(events, NetEvent::FileStatus {
                        session: event_session,
                        message: crate::tr!("远端文件已复制，在本机目标位置按 Ctrl+V 粘贴", "Remote files copied. Press Ctrl+V at the local destination.").into(),
                    });
                }
                out.send_tagged(MsgType::from_u16(reply.msg_type).unwrap(), id, reply.payload);
            }
        } else {
            *incoming = clip_files::Incoming::default();
            if !matches!(kind, MsgType::FileCancel) {
                out.send_tagged(MsgType::FileCancel, id, Vec::new());
            }
        }
        return;
    }
    match MsgType::from_u16(f.msg_type) {
        Some(MsgType::Pong) => out.bulk_pong(f.seq),
        Some(MsgType::PreparePaste) => {
            let mut ready = out.clipboard_prepare.lock().unwrap();
            if ready.as_ref().is_some_and(|(transfer, _)| *transfer == f.seq) {
                let (_, receipt) = ready.take().unwrap();
                if f.payload == [1] {
                    let _ = receipt.send(());
                } else {
                    let _ = out.cached_image_transfer.compare_exchange(
                        f.seq, 0, Ordering::AcqRel, Ordering::Acquire,
                    );
                }
            }
        }
        Some(MsgType::FileList) => {
            if let Some(files) = transfer::decode_list(&f.payload) {
                emit(
                    events,
                    NetEvent::SharedFiles {
                        session: event_session,
                        files,
                    },
                );
            }
        }
        Some(
            kind @ (MsgType::FilePreparing
            | MsgType::FileOffer
            | MsgType::FileChunk
            | MsgType::FileDone
            | MsgType::FileCancel
            | MsgType::FileResult),
        ) if f.seq & DOWNLOAD_FLAG != 0 => {
            let mut download = transfers.download.lock().unwrap();
            let id = f.seq;
            if let Some(message) = download_frame(&mut download.active, out, kind, f) {
                download.publish(events, event_session, id, message);
            }
        }
        Some(kind @ (MsgType::FileAccept | MsgType::FileResult | MsgType::FileCancel)) => {
            if let Some((id, tx)) = &*transfers.replies.lock().unwrap() {
                if *id == f.seq {
                    let reply = if kind == MsgType::FileCancel {
                        transfer::Reply::Failed(crate::tr!("远端取消了文件发送", "The remote device cancelled the upload").into())
                    } else {
                        transfer::reply(kind, &f.payload)
                    };
                    let reset_credit = matches!(reply, transfer::Reply::Accepted { .. } | transfer::Reply::Failed(_));
                    let _ = tx.send(reply);
                    if reset_credit {
                        // An accepted offer or a transfer failure supersedes the pending Pong.
                        out.file_credit.reset();
                    }
                }
            }
        }
        Some(MsgType::ClipboardImageCapability) => {
            #[cfg(windows)]
            if f.seq == 0 && f.payload == clip_files::CAPABILITY {
                if out.clipboard_files_enabled.load(Ordering::Acquire) {
                    out.clipboard_files.store(true, Ordering::Release);
                }
                return;
            }
            clipboard.lock().unwrap().accept_image_capability(&f.payload);
        }
        Some(kind @ (MsgType::ClipboardSync | MsgType::ClipboardImage)) => {
            if f.seq & 3 <= 1 {
                // A new remote copy invalidates our last successful upload.
                out.clipboard_epoch.fetch_add(1, Ordering::AcqRel);
            }
            clipboard.lock().unwrap().receive_part(kind, f.seq, &f.payload);
        }
        _ => {}
    }
}
