//! Reliable file and clipboard traffic, separate from the input stream.

use super::{download_frame, emit, transfer, ClipboardSync, NetEvent, Outbox, Transfers, DOWNLOAD_FLAG};
use rcremote::net::ConnReader;
use rcremote::proto::{Frame, MsgType};
use std::sync::{atomic::Ordering, mpsc::Sender, Mutex};
use std::time::Instant;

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
            | MsgType::FileResult),
        ) if f.seq & DOWNLOAD_FLAG != 0 => {
            let mut download = transfers.download.lock().unwrap();
            let id = f.seq;
            if let Some(message) = download_frame(&mut download.active, out, kind, f) {
                download.publish(events, event_session, id, message);
            }
        }
        Some(kind @ (MsgType::FileAccept | MsgType::FileResult)) => {
            if let Some((id, tx)) = &*transfers.replies.lock().unwrap() {
                if *id == f.seq {
                    let reply = transfer::reply(kind, &f.payload);
                    if matches!(reply, transfer::Reply::Accepted { .. }) {
                        // The accepted offer follows the previous chunks on the same
                        // ordered stream, even if their credit Pong never arrived.
                        out.file_credit.reset();
                    }
                    let _ = tx.send(reply);
                }
            }
        }
        Some(MsgType::ClipboardImageCapability) => {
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
