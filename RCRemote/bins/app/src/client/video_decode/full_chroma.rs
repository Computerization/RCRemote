use super::{DecodeError, Decoded, FramePixels};
use rcremote::{codec, quic::video::Packet};
use std::sync::Arc;

const STARTUP_FAILURE_LIMIT: u8 = 3;

pub(super) struct State {
    epoch: u32,
    codec: u8,
    size: [u32; 2],
    last: u32,
    needs_keyframe: bool,
    decoder: Option<crate::full_chroma::Decoder>,
    startup_failures: u8,
}

pub(super) fn decode(
    state: &mut Option<State>,
    packet: &Packet,
    wire_codec: u8,
) -> Result<Decoded, DecodeError> {
    let begin = &packet.begin;
    let size = [u32::from(begin.width), u32::from(begin.height)];
    let pixels = size[0] as usize * size[1] as usize;
    if begin.video_codec() != Some(wire_codec)
        || size.contains(&0)
        || pixels > rcremote::assembler::MAX_FRAME_BYTES / 4
        || begin.fmt != codec::FMT_BGRA
        || begin.stride != size[0] * 4
        || begin.comp != 0
        || begin.chunks != 0
        || begin.tile != 0
        || begin.tile_count != 0
        || !packet.tiles.is_empty()
    {
        if let Some(current) = state.as_mut() {
            current.decoder = None;
            current.needs_keyframe = true;
        }
        return Err(DecodeError::BadFrame("Invalid full-chroma frame".into()));
    }
    if state
        .as_ref()
        .is_some_and(|s| s.epoch != packet.epoch || s.codec != wire_codec || s.size != size)
    {
        *state = None;
    }
    if let Some(current) = state.as_mut() {
        if !begin.is_keyframe()
            && (current.needs_keyframe || current.last.wrapping_add(1) != begin.frame_id)
        {
            // Keep the healthy FFmpeg process warm. The next IDR carries its
            // own parameters and can repair the reference chain in place.
            current.needs_keyframe = true;
            return Ok(Decoded::NeedsKeyframe);
        }
    }
    let mut current = match state.take() {
        Some(current) => current,
        None if begin.is_keyframe() => State {
            epoch: packet.epoch,
            codec: wire_codec,
            size,
            last: begin.frame_id,
            needs_keyframe: false,
            decoder: None,
            startup_failures: 0,
        },
        None => return Ok(Decoded::NeedsKeyframe),
    };
    let cold = current.decoder.is_none();
    let mut decoder = match current.decoder.take() {
        Some(decoder) => decoder,
        None => crate::full_chroma::Decoder::new(wire_codec, size)
            .map_err(|_| DecodeError::HardwareUnavailable)?,
    };
    let result = match decoder.decode(packet.payload(), begin.is_keyframe()) {
        Ok(Some(bytes)) if bytes.len() == pixels * 4 => {
            current.last = begin.frame_id;
            current.startup_failures = 0;
            current.decoder = Some(decoder);
            Ok(Decoded::Frame(FramePixels::Cpu(Arc::new(bytes))))
        }
        Ok(None) => Ok(Decoded::NeedsKeyframe),
        Ok(Some(_)) => Err(DecodeError::BadFrame(
            "Invalid full-chroma output length".into(),
        )),
        Err(error) => Err(classify_error(&mut current.startup_failures, cold, error)),
    };
    current.needs_keyframe = current.decoder.is_none();
    *state = Some(current);
    result
}

fn classify_error(startup_failures: &mut u8, cold: bool, error: String) -> DecodeError {
    // The backend currently returns strings. Match its own error prefixes,
    // leaving any appended operating system error or FFmpeg stderr opaque.
    if error.starts_with("starting FFmpeg:")
        || error.starts_with("starting FFmpeg pipe worker:")
        || error.starts_with("checking FFmpeg launch ")
        || error.starts_with("External FFmpeg is disabled in elevated or system sessions")
    {
        return DecodeError::HardwareUnavailable;
    }
    // A corrupt picture can also close the pipe or produce no output. Allow
    // fresh IDRs to recover before treating repeated startup failures as loss
    // of the backend. Keep this count across retries in the same stream.
    if cold
        && [
            "FFmpeg input pipe closed or busy",
            "FFmpeg output pipe closed",
            "reading FFmpeg pixel output:",
            "FFmpeg frame deadline elapsed",
        ]
        .into_iter()
        .any(|prefix| error.starts_with(prefix))
    {
        *startup_failures = startup_failures.saturating_add(1);
        if *startup_failures >= STARTUP_FAILURE_LIMIT {
            return DecodeError::HardwareUnavailable;
        }
    }
    DecodeError::BadFrame(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        client::video_decode::VideoDecoder,
        full_chroma,
        full_chroma_session::{Encoded, Encoder, IdrGate, IdrStatus},
    };
    use rcremote::{
        net::Conn,
        proto::{VIDEO_CODEC_AVC444, VIDEO_CODEC_H264_444},
        quic::{
            video::{Receiver, Sender},
            Listener, QuicTransport,
        },
        transport::{ConnectAttempt, TransportKind},
        util,
    };
    use std::{
        env, fs,
        path::PathBuf,
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    const TIMEOUT: Duration = Duration::from_secs(5);
    const TEST_PROGRAM: &str = if cfg!(windows) {
        "ffmpeg-test.exe"
    } else {
        "ffmpeg-test"
    };

    #[test]
    #[ignore = "requires RCREMOTE_FFMPEG to point to a runnable FFmpeg with libx264"]
    fn ffmpeg_startup_failure_reports_backend_unavailable() {
        const CHILD: &str = "RCR_TEST_FFMPEG_STARTUP_CHILD";
        if env::var_os(CHILD).is_none() {
            // Detection caches the probed path for the lifetime of the process.
            // Give this test its own cache and a disposable executable path.
            let dir = TestDirectory::new();
            let program = dir.0.join(TEST_PROGRAM);
            let source = env::var_os("RCREMOTE_FFMPEG").expect("set RCREMOTE_FFMPEG");
            if fs::hard_link(&source, &program).is_err() {
                fs::copy(&source, &program).expect("copy FFmpeg into the test directory");
            }
            let output = Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "client::video_decode::full_chroma::tests::ffmpeg_startup_failure_reports_backend_unavailable",
                    "--include-ignored",
                ])
                .current_dir(&dir.0)
                .env(CHILD, "1")
                .env("RCREMOTE_FFMPEG", program)
                .output()
                .expect("launch isolated decoder test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        assert!(full_chroma::wait_detection(TIMEOUT));
        let size = [97, 65];
        let pixels = [210, 140, 45, 255].repeat((size[0] * size[1]) as usize);
        let mut frames = [VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444].map(|codec| {
            if let Some(error) = full_chroma::unavailable_reason(codec) {
                panic!("FFmpeg capability probe failed for codec {codec}: {error}");
            }
            Encoder::default()
                .encode(codec, size, 30, 0, &pixels, true, 1, 0)
                .unwrap()
        });
        let (host, client) = loopback();
        let (_host_reader, host_writer) = host.into_split();
        let (client_reader, _client_writer) = client.into_split();
        let sender = host_writer.video_sender().unwrap();
        let mut receiver = client_reader.video_receiver().unwrap();
        let work = env::current_dir().unwrap();
        assert!(work
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("rcr-ffmpeg-startup-"));
        let program = work.join(TEST_PROGRAM);
        assert_eq!(
            program.canonicalize().unwrap(),
            PathBuf::from(env::var_os("RCREMOTE_FFMPEG").unwrap())
                .canonicalize()
                .unwrap()
        );

        fs::remove_file(&program).expect("remove the probed test path of FFmpeg");
        for (i, frame) in frames.iter().enumerate() {
            let packet = transmit(&sender, &mut receiver, i as u32 + 1, frame);
            assert!(matches!(
                VideoDecoder::default().decode(&packet),
                Err(DecodeError::HardwareUnavailable)
            ));
        }

        // The test executable starts but rejects FFmpeg's command-line options
        // and exits before writing pixels, exercising the real pipe failure.
        let test_exe = env::current_exe().unwrap();
        if fs::hard_link(&test_exe, &program).is_err() {
            fs::copy(&test_exe, &program).unwrap();
        }
        for (i, frame) in frames.iter_mut().enumerate() {
            let mut decoder = VideoDecoder::default();
            let epoch = i as u32 + 3;
            let mut malformed = Encoded {
                begin: frame.begin.clone(),
                bytes: vec![1, 2, 3],
            };
            malformed.begin.crc = util::crc32(&malformed.bytes);
            let packet = transmit(&sender, &mut receiver, epoch, &malformed);
            assert!(matches!(
                decoder.decode(&packet),
                Err(DecodeError::BadFrame(_))
            ));
            decoder.reset();

            for attempt in 1..=STARTUP_FAILURE_LIMIT {
                frame.begin.frame_id = u32::from(attempt) + 1;
                let packet = transmit(&sender, &mut receiver, epoch, frame);
                let result = decoder.decode(&packet);
                if attempt < STARTUP_FAILURE_LIMIT {
                    assert!(matches!(result, Err(DecodeError::BadFrame(_))));
                    decoder.reset();
                } else {
                    assert!(matches!(result, Err(DecodeError::HardwareUnavailable)));
                }
            }
        }
    }

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = env::temp_dir().join(format!(
                "rcr-ffmpeg-startup-{}-{}",
                std::process::id(),
                rcremote::relay::random_secret()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.join(TEST_PROGRAM));
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[test]
    #[ignore = "requires an external FFmpeg with libx264"]
    fn ffmpeg_decoder_recovers_across_gaps_bad_frames_and_epochs() {
        assert!(full_chroma::wait_detection(TIMEOUT));
        let (host, client) = loopback();
        let (_host_reader, host_writer) = host.into_split();
        let (client_reader, _client_writer) = client.into_split();
        let sender = host_writer.video_sender().unwrap();
        let mut receiver = client_reader.video_receiver().unwrap();
        let size = [97, 65];
        let color = [210, 140, 45, 255];
        let pixels = color.repeat((size[0] * size[1]) as usize);
        let mut encoder = Encoder::default();
        let mut state = None;

        for (epoch, codec) in [(10, VIDEO_CODEC_H264_444), (20, VIDEO_CODEC_AVC444)] {
            let mut packet = |epoch, id, refresh, corrupt| {
                let mut frame = encoder
                    .encode(codec, size, 30, 0, &pixels, refresh, id, 0)
                    .unwrap();
                if corrupt {
                    frame.bytes = vec![1, 2, 3];
                    frame.begin.crc = util::crc32(&frame.bytes);
                }
                transmit(&sender, &mut receiver, epoch, &frame)
            };
            let first = packet(epoch, u32::MAX, true, false);
            assert_frame(decode(&mut state, &first, codec), pixels.len(), color);
            let wrapped = packet(epoch, 0, false, false);
            assert!(matches!(
                decode(&mut None, &wrapped, codec),
                Ok(Decoded::NeedsKeyframe)
            ));
            assert_frame(decode(&mut state, &wrapped, codec), pixels.len(), color);

            // Drop an assembled access unit before decoding it. The following
            // delta still arrives over QUIC but cannot extend the decoder chain.
            drop(packet(epoch, 1, false, false));
            let later = packet(epoch, 2, false, false);
            assert!(matches!(
                decode(&mut state, &later, codec),
                Ok(Decoded::NeedsKeyframe)
            ));
            assert_eq!(state.as_ref().unwrap().last, 0);
            assert!(state.as_ref().unwrap().needs_keyframe);
            let refresh = packet(epoch, 3, true, false);
            assert_frame(decode(&mut state, &refresh, codec), pixels.len(), color);
            assert!(!state.as_ref().unwrap().needs_keyframe);

            let corrupt = packet(epoch, 4, false, true);
            assert!(matches!(
                decode(&mut state, &corrupt, codec),
                Err(DecodeError::BadFrame(_))
            ));
            let later = packet(epoch, 5, false, false);
            assert!(matches!(
                decode(&mut state, &later, codec),
                Ok(Decoded::NeedsKeyframe)
            ));
            let refresh = packet(epoch, 6, true, false);
            assert_frame(decode(&mut state, &refresh, codec), pixels.len(), color);

            // The next frame ID is contiguous; the independently confirmed
            // screen epoch alone must establish a fresh decoder.
            let next_epoch = packet(epoch + 1, 7, true, false);
            assert_frame(decode(&mut state, &next_epoch, codec), pixels.len(), color);
            assert_eq!(state.as_ref().unwrap().epoch, epoch + 1);
            let next_delta = packet(epoch + 1, 8, false, false);
            assert_frame(decode(&mut state, &next_delta, codec), pixels.len(), color);
            assert_eq!(state.as_ref().unwrap().last, 8);
        }
    }

    #[test]
    #[ignore = "requires an external FFmpeg with libx264"]
    fn ffmpeg_cold_start_keeps_the_idr_and_deltas_in_the_receive_queue() {
        assert!(full_chroma::wait_detection(TIMEOUT));
        let (host, client) = loopback();
        let (_host_reader, host_writer) = host.into_split();
        let (client_reader, _client_writer) = client.into_split();
        let sender = host_writer.video_sender().unwrap();
        let mut receiver = client_reader.video_receiver().unwrap();
        let mut gate = IdrGate::default();
        let mut encoder = Encoder::default();
        let codec = VIDEO_CODEC_AVC444;
        let epoch = 1;
        let size = [97, 65];
        let color = [210, 140, 45, 255];
        let pixels = color.repeat((size[0] * size[1]) as usize);
        let idr = encoder
            .encode(codec, size, 60, 0, &pixels, true, 1, 0)
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        assert!(
            sender
                .send(epoch, &idr.begin, &[], &idr.bytes, TIMEOUT, false)
                .unwrap()
                .delivered
        );
        gate.sent_idr(epoch, 1, deadline, true);
        while sender.take_frame_status(epoch).0 != Some(1) {
            assert!(
                Instant::now() < deadline,
                "transport did not acknowledge the IDR"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(gate.poll(&sender, epoch, Instant::now()), IdrStatus::Wait);

        // The transport has acknowledged the IDR but the application has not
        // dequeued a picture. A 60 FPS producer without pacing would overrun
        // the four-frame queue during this simulated decoder startup.
        let cold_until = Instant::now() + Duration::from_millis(800);
        let mut id = 2;
        while Instant::now() < cold_until {
            match gate.poll(&sender, epoch, Instant::now()) {
                IdrStatus::Ready => {
                    let delta = encoder
                        .encode(codec, size, 60, 0, &pixels, false, id, 0)
                        .unwrap();
                    assert!(!delta.begin.is_keyframe());
                    assert!(
                        sender
                            .send(epoch, &delta.begin, &[], &delta.bytes, TIMEOUT, true)
                            .unwrap()
                            .delivered
                    );
                    gate.sent_delta(Instant::now());
                    id += 1;
                }
                IdrStatus::Wait => {}
                IdrStatus::Recover => panic!("loopback lost a full-chroma access unit"),
            }
            thread::sleep(Duration::from_millis(16));
        }
        assert!((3..=4).contains(&id), "expected one or two startup deltas");
        let mut state = None;
        for expected in 1..id {
            let packet = receive(&mut receiver);
            assert_eq!(packet.begin.frame_id, expected);
            assert_frame(decode(&mut state, &packet, codec), pixels.len(), color);
        }
        assert!(!receiver.needs_keyframe());
        assert!(!receiver.take_recovery());
    }

    fn loopback() -> (Conn, Conn) {
        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let client = thread::spawn(move || {
            QuicTransport::connect(&address, TIMEOUT, &ConnectAttempt::default()).unwrap()
        });
        let (transport, _) = listener
            .accept(TIMEOUT)
            .unwrap()
            .establish(TransportKind::Direct)
            .unwrap();
        (
            Conn::new(Box::new(transport)).unwrap(),
            Conn::new(Box::new(client.join().unwrap())).unwrap(),
        )
    }

    fn transmit(sender: &Sender, receiver: &mut Receiver, epoch: u32, frame: &Encoded) -> Packet {
        assert!(
            sender
                .send(epoch, &frame.begin, &[], &frame.bytes, TIMEOUT, true)
                .unwrap()
                .delivered
        );
        let packet = receive(receiver);
        assert_eq!(
            (packet.epoch, packet.begin.frame_id),
            (epoch, frame.begin.frame_id)
        );
        packet
    }

    fn receive(receiver: &mut Receiver) -> Packet {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(packet) = receiver.try_recv() {
                return packet;
            }
            assert!(
                Instant::now() < deadline,
                "full-chroma frame did not arrive"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn assert_frame(result: Result<Decoded, DecodeError>, size: usize, color: [u8; 4]) {
        match result {
            Ok(Decoded::Frame(FramePixels::Cpu(pixels))) => {
                assert_eq!(pixels.len(), size);
                assert!(pixels
                    .chunks_exact(4)
                    .all(|pixel| { pixel.iter().zip(color).all(|(&a, b)| a.abs_diff(b) <= 12) }));
            }
            Err(DecodeError::BadFrame(error)) => panic!("full-chroma picture rejected: {error}"),
            _ => panic!("expected a decoded full-chroma CPU picture"),
        }
    }
}
