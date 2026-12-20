use super::*;
use rcremote::net::Conn;
use rcremote::proto::{self, Reader, BULK_PING_FLAG};
use rcremote::transport::{Transport, TransportKind};
use std::io;
use std::time::Duration;

#[test]
fn prepared_paste_checks_once_and_only_consumes_the_matching_ticket() {
    let ticket = PasteTicket::new();
    let alive = AtomicBool::new(true);
    let request = Frame::new(MsgType::PreparePaste, 17, Vec::new());
    let (ack, error) = ticket.prepare(&request, &alive, |id| {
        assert_eq!(id, 17);
        assert!(ticket.0.try_lock().is_ok());
        Ok("receipt")
    });
    assert_eq!((ack.msg_type, ack.seq), (MsgType::PreparePaste as u16, 17));
    assert_eq!(ack.payload, [1]);
    assert!(error.is_none());

    assert!(ticket.check(0, false, |_| panic!("native paste")).is_ok());
    assert!(ticket
        .check(18, true, |_| panic!("wrong transfer"))
        .is_err());
    assert!(ticket
        .check(17, true, |receipt| {
            assert!(ticket.0.try_lock().is_ok());
            assert_eq!(*receipt, "receipt");
            Some(true)
        })
        .is_ok());
    assert!(ticket
        .check(17, true, |_| panic!("already consumed"))
        .is_err());

    assert!(ticket
        .prepare(&request, &alive, |_| Ok("receipt"))
        .1
        .is_none());
    assert!(ticket
        .check(17, false, |_| panic!("modifier released"))
        .is_err());
    assert!(ticket
        .check(17, true, |_| panic!("already consumed"))
        .is_err());

    assert!(ticket
        .prepare(&request, &alive, |_| Ok("receipt"))
        .1
        .is_none());
    assert!(ticket.check(17, true, |_| None).is_err());
    assert!(ticket.check(17, true, |_| panic!("no retry")).is_err());
}

#[test]
fn invalid_requests_and_session_shutdown_do_not_install_paste_tickets() {
    let ticket = PasteTicket::<()>::new();
    let alive = AtomicBool::new(true);
    for (seq, payload) in [(0, vec![]), (17, vec![1])] {
        let request = Frame::new(MsgType::PreparePaste, seq, payload);
        let (ack, error) = ticket.prepare(&request, &alive, |_| panic!("invalid request"));
        assert_eq!((ack.seq, ack.payload.as_slice()), (seq, &[0][..]));
        assert!(error.is_some());
    }
    let request = Frame::new(MsgType::PreparePaste, 17, Vec::new());
    assert!(ticket.prepare(&request, &alive, |_| Ok(())).1.is_none());
    ticket.clear();
    assert!(ticket.check(17, true, |_| panic!("cancelled")).is_err());
    let (ack, error) = ticket.prepare(&request, &alive, |_| {
        alive.store(false, Ordering::Release);
        ticket.clear();
        Ok(())
    });
    assert_eq!(ack.payload, [0]);
    assert!(error.is_some());
    assert!(ticket.check(17, true, |_| panic!("session ended")).is_err());
}

const WAIT: Duration = Duration::from_secs(3);

#[derive(Clone)]
struct Fixture {
    input: Arc<Mutex<mpsc::Receiver<Frame>>>,
    output: mpsc::Sender<Frame>,
    stall_file_accept: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
}

impl Transport for Fixture {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let frame = self
            .input
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_millis(5))
            .map_err(|_| io::ErrorKind::TimedOut)?;
        let mut bytes = vec![0; 4];
        frame.encode(&mut bytes);
        let size = (bytes.len() - 4) as u32;
        bytes[..4].copy_from_slice(&size.to_le_bytes());
        buf[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let (frame, size) = proto::decode(&buf[4..]).unwrap().unwrap();
        assert_eq!(size + 4, buf.len());
        let is_file_accept = frame.msg_type == MsgType::FileAccept as u16;
        self.output
            .send(frame)
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        if is_file_accept {
            if let Some(gate) = self.stall_file_accept.lock().unwrap().take() {
                gate.recv_timeout(WAIT)
                    .map_err(|_| io::ErrorKind::TimedOut)?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn set_read_timeout(&mut self, _: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
    fn peer(&self) -> Option<std::net::SocketAddr> {
        None
    }
    fn local(&self) -> Option<std::net::SocketAddr> {
        None
    }
    fn shutdown(&self) {}
    fn kind(&self) -> TransportKind {
        TransportKind::Direct
    }
    fn try_clone_write(&self) -> io::Result<Box<dyn Transport>> {
        Ok(Box::new(self.clone()))
    }
}

fn fixture(gate: Option<mpsc::Receiver<()>>) -> (Conn, mpsc::Sender<Frame>, mpsc::Receiver<Frame>) {
    let (send, input) = mpsc::channel();
    let (output, read) = mpsc::channel();
    let conn = Conn::new(Box::new(Fixture {
        input: Arc::new(Mutex::new(input)),
        output,
        stall_file_accept: Arc::new(Mutex::new(gate)),
    }))
    .unwrap();
    (conn, send, read)
}

fn expect(receiver: &mpsc::Receiver<Frame>, kind: MsgType, seq: u32) -> Frame {
    let frame = receiver.recv_timeout(WAIT).unwrap();
    assert_eq!(frame.msg_type, kind as u16);
    assert_eq!(frame.seq, seq);
    frame
}

#[test]
fn clipboard_file_frames_require_enabled_bulk_and_a_capability_exchange() {
    let (conn, _incoming, replies) = fixture(None);
    let writer = Arc::new(Mutex::new(conn.into_split().1));
    let paste = PasteContext {
        ticket: Arc::new(PasteTicket::new()),
        alive: Arc::new(AtomicBool::new(true)),
        control: writer.clone(),
    };
    let mut traffic = Traffic::with_recv_dir(1, std::env::temp_dir());
    let cap = || {
        Frame::new(
            MsgType::ClipboardImageCapability,
            0,
            clip_files::CAPABILITY.to_vec(),
        )
    };
    let id = clip_files::FLAG | 1;
    let offer = || Frame::new(MsgType::FileOffer, id, vec![]);
    for (enabled, bulk) in [(false, Some(&paste)), (true, None)] {
        traffic
            .handle(
                Frame::new(MsgType::ClipboardMode, 0, vec![u8::from(enabled)]),
                &writer,
                bulk,
            )
            .unwrap();
        traffic.handle(cap(), &writer, bulk).unwrap();
        traffic.handle(offer(), &writer, bulk).unwrap();
        assert!(replies.try_recv().is_err());
    }

    let image_cap = crate::clip_sync::BOUND_PASTE_CAPABILITY.to_vec();
    traffic
        .handle(
            Frame::new(MsgType::ClipboardImageCapability, 0, image_cap.clone()),
            &writer,
            Some(&paste),
        )
        .unwrap();
    assert_eq!(
        expect(&replies, MsgType::ClipboardImageCapability, 0).payload,
        image_cap
    );
    traffic.handle(offer(), &writer, Some(&paste)).unwrap();
    assert!(replies.try_recv().is_err());

    traffic.handle(cap(), &writer, Some(&paste)).unwrap();
    assert_eq!(
        expect(&replies, MsgType::ClipboardImageCapability, 0).payload,
        clip_files::CAPABILITY
    );
    traffic.handle(offer(), &writer, Some(&paste)).unwrap();
    // No incoming batch exists, so Incoming rejects this offer on the bulk stream.
    assert_eq!(expect(&replies, MsgType::FileAccept, id).payload[0], 0);

    traffic
        .handle(
            Frame::new(MsgType::ClipboardMode, 0, vec![0]),
            &writer,
            Some(&paste),
        )
        .unwrap();
    traffic.handle(offer(), &writer, Some(&paste)).unwrap();
    assert!(replies.try_recv().is_err());
}

#[test]
fn clipboard_file_replies_do_not_complete_or_cancel_normal_downloads() {
    let (conn, _incoming, _replies) = fixture(None);
    let writer = Arc::new(Mutex::new(conn.into_split().1));
    let paste = PasteContext {
        ticket: Arc::new(PasteTicket::new()),
        alive: Arc::new(AtomicBool::new(true)),
        control: writer.clone(),
    };
    let mut traffic = Traffic::with_recv_dir(1, std::env::temp_dir());
    traffic.clipboard_enabled = true;
    traffic.file_clipboard_peer = true;
    let download = DOWNLOAD_FLAG | 1;
    let files = clip_files::FLAG | download;
    let (download_replies, download_responses) = mpsc::channel();
    let (file_replies, file_responses) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let download_cancelled = Arc::new(AtomicBool::new(false));
    traffic.download.lock().unwrap().replace(Download {
        id: download,
        cancelled: download_cancelled.clone(),
        replies: download_replies,
    });
    traffic.file_clipboard_send = Some(ClipboardFileSend {
        id: files,
        replies: file_replies,
        cancelled: cancelled.clone(),
        thread: thread::spawn(|| {}),
    });

    for id in [files + 1, files, files] {
        traffic
            .handle(
                Frame::new(MsgType::FileResult, id, transfer::response(true, "", false)),
                &writer,
                Some(&paste),
            )
            .unwrap();
    }
    for _ in 0..2 {
        assert!(matches!(
            file_responses.try_recv(),
            Ok(transfer::Reply::Saved(_))
        ));
    }
    assert!(file_responses.try_recv().is_err());
    assert!(download_responses.try_recv().is_err());

    traffic
        .handle(
            Frame::new(MsgType::FileCancel, files, vec![]),
            &writer,
            Some(&paste),
        )
        .unwrap();
    assert!(cancelled.load(Ordering::Acquire));
    assert!(traffic.file_clipboard_send.is_none());
    assert!(!download_cancelled.load(Ordering::Acquire));
    assert!(traffic.download.lock().unwrap().is_some());
}

#[test]
fn stalled_bulk_upload_preserves_control_and_replies_on_the_right_stream() {
    let (release, gate) = mpsc::channel();
    let (bulk, send, bulk_out) = fixture(Some(gate));
    let (control, _control_in, control_out) = fixture(None);
    let control = Arc::new(Mutex::new(control.into_split().1));
    let alive = Arc::new(AtomicBool::new(true));
    let paste = PasteContext {
        ticket: Arc::new(PasteTicket::new()),
        alive: alive.clone(),
        control: control.clone(),
    };
    let (errors, pending_errors) = mpsc::channel();
    let dir = std::env::temp_dir().join(format!("rcr-bulk-{}", rcremote::crypto::gen_token()));
    let mut traffic = Traffic::with_recv_dir(1, dir.clone());
    let worker = thread::spawn(move || {
        let (mut read, write) = bulk.into_split();
        traffic.receive(
            &mut read,
            &Arc::new(Mutex::new(write)),
            &paste,
            &pending_errors,
        )
    });

    let data = b"offscreen upload";
    let crc = rcremote::filetx::roll_crc(0, data);
    let mut offer = Writer::new();
    offer.str("fixture.txt").u64(data.len() as u64).u32(crc);
    send.send(Frame::new(MsgType::FileOffer, 13, offer.finish()))
        .unwrap();
    assert_eq!(expect(&bulk_out, MsgType::FileAccept, 13).payload[0], 1);

    // The file response is waiting on its own writer. Control can still reply.
    reply_ping(&control, 4).unwrap();
    assert_eq!(expect(&control_out, MsgType::Pong, 4).payload.len(), 8);
    errors.send((19, "test paste failure")).unwrap();
    release.send(()).unwrap();
    let error = expect(&control_out, MsgType::Error, 19);
    assert_eq!(
        Reader::new(&error.payload).str().unwrap(),
        "test paste failure"
    );

    let mut chunk = Writer::new();
    chunk.u32(0).bytes(data);
    send.send(Frame::new(MsgType::FileChunk, 13, chunk.finish()))
        .unwrap();
    let mut done = Writer::new();
    done.u64(data.len() as u64).u32(crc);
    send.send(Frame::new(MsgType::FileDone, 13, done.finish()))
        .unwrap();
    send.send(Frame::new(MsgType::Ping, 5, vec![])).unwrap();
    send.send(Frame::new(MsgType::Ping, BULK_PING_FLAG | 5, vec![]))
        .unwrap();
    let receipt = expect(&bulk_out, MsgType::FileResult, 13);
    let mut reader = Reader::new(&receipt.payload);
    assert_eq!(reader.u8().unwrap(), 1);
    assert_eq!(reader.str().unwrap(), "Desktop/fixture.txt");
    expect(&bulk_out, MsgType::Pong, BULK_PING_FLAG | 5);
    assert_eq!(std::fs::read(dir.join("fixture.txt")).unwrap(), data);

    // A request with no staged clipboard must reply on bulk and explain the
    // failure on control without opening the real clipboard.
    send.send(Frame::new(MsgType::PreparePaste, 20, vec![]))
        .unwrap();
    assert_eq!(expect(&bulk_out, MsgType::PreparePaste, 20).payload, [0]);
    let error = expect(&control_out, MsgType::Error, 20);
    assert!(!Reader::new(&error.payload).str().unwrap().is_empty());

    alive.store(false, Ordering::Release);
    worker.join().unwrap().unwrap();
    std::fs::remove_file(dir.join("fixture.txt")).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn legacy_upload_accepts_chunk_numbers_after_a_zero_sequence_offer() {
    let (conn, _incoming, replies) = fixture(None);
    let writer = Arc::new(Mutex::new(conn.into_split().1));
    let dir = std::env::temp_dir();
    let name = format!("rcr-legacy-upload-{}", rcremote::crypto::gen_token());
    let mut traffic = Traffic::with_recv_dir(1, dir.clone());
    let chunks = [b"legacy ".as_slice(), b"upload".as_slice()];
    let crc = chunks.into_iter().fold(0, rcremote::filetx::roll_crc);
    let size = chunks.iter().map(|chunk| chunk.len() as u64).sum();
    let mut offer = Writer::new();
    offer.str(&name).u64(size).u32(crc);
    traffic
        .handle_legacy(Frame::new(MsgType::FileOffer, 0, offer.finish()), &writer)
        .unwrap();
    assert_eq!(expect(&replies, MsgType::FileAccept, 0).payload[0], 1);

    for (index, data) in chunks.into_iter().enumerate() {
        let index = index as u32;
        let mut chunk = Writer::new();
        chunk.u32(index).bytes(data);
        traffic
            .handle_legacy(
                Frame::new(MsgType::FileChunk, index, chunk.finish()),
                &writer,
            )
            .unwrap();
    }
    let mut done = Writer::new();
    done.u64(size).u32(crc);
    traffic
        .handle_legacy(Frame::new(MsgType::FileDone, 0, done.finish()), &writer)
        .unwrap();
    let seq = BULK_PING_FLAG | 7;
    traffic
        .handle_legacy(Frame::new(MsgType::Ping, seq, vec![]), &writer)
        .unwrap();
    assert_eq!(expect(&replies, MsgType::FileResult, 0).payload[0], 1);
    expect(&replies, MsgType::Pong, seq);
    let path = dir.join(name);
    assert_eq!(std::fs::read(&path).unwrap(), b"legacy upload");
    std::fs::remove_file(path).unwrap();
}
