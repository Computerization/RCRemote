//! Opt-in coverage of the Windows desktop capture and full-chroma loopback path.

use crate::client::{self, ClientHandle, FrameInfo, NetEvent, VideoMode};
use crate::server::{self, ServerConfig};
use rcremote::proto::{VIDEO_CODEC_AVC444, VIDEO_CODEC_H264_444};
use rcremote::quic::{Admission, Listener};
use rcremote::transport::TransportKind;
use std::fs::{self, File};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const TEST: &str = "live_full_chroma::windows_localhost_full_chroma";
const HOST_TOKEN: &str = "RCREMOTE_TEST_FULL_CHROMA_HOST_TOKEN";
const READY: &str = "loopback-address";
const HOST_LOG: &str = "host.log";
const TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(25);

#[test]
#[ignore = "requires an interactive Windows DXGI desktop and FFmpeg full-chroma support"]
fn windows_localhost_full_chroma() {
    if let Ok(token) = std::env::var(HOST_TOKEN) {
        run_host(token);
        return;
    }

    let started = Instant::now();
    let token = rcremote::crypto::gen_token();
    let mut host = HostProcess::start(&token);
    let address = host.wait_ready();
    let (tx, rx) = mpsc::channel();
    let client = client::start(address.to_string(), token, true, tx);
    let kind = wait_for(&rx, "direct QUIC authentication", |event| match event {
        NetEvent::Connected(kind, _) => Some(kind),
        _ => None,
    });
    assert!(matches!(kind, TransportKind::Direct));

    let mut previous = None;
    for (mode, codec, label) in [
        (VideoMode::H264444, VIDEO_CODEC_H264_444, "h264_444"),
        (VideoMode::Avc444, VIDEO_CODEC_AVC444, "avc444"),
    ] {
        previous = Some(exercise_mode(&client, &rx, mode, codec, label, previous));
    }

    let stopping = Instant::now();
    client.disconnect();
    wait_for(
        &rx,
        "client receive, bulk and writer shutdown",
        |event| match event {
            NetEvent::Disconnected(reason) => Some(reason),
            _ => None,
        },
    );
    drop(client);
    let deadline = stopping + TIMEOUT;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => panic!("client event channel still open"),
            Ok(_) => assert!(Instant::now() < deadline, "client events still arriving"),
        }
    }
    let client_exit = stopping.elapsed();
    host.wait_exit();
    host.assert_dxgi();
    println!(
        "client worker closed in {client_exit:?}; host handler and capture/bulk workers exited in {:?}; total {:?}",
        stopping.elapsed(),
        started.elapsed(),
    );
}

fn exercise_mode(
    client: &ClientHandle,
    rx: &Receiver<NetEvent>,
    mode: VideoMode,
    codec: u8,
    label: &'static str,
    previous: Option<(u32, u32)>,
) -> (u32, u32) {
    wait_for(rx, &format!("host advertisement for {label}"), |event| {
        let _ = take_frame(event);
        client.supports_mode(mode).then_some(())
    });
    assert_eq!(client.mode_support(mode), (true, true));

    let selected_at = Instant::now();
    client.set_video_mode(mode);
    assert_eq!(client.video_mode(), mode);
    let first = wait_for(
        rx,
        &format!("decoded frame for codec {codec} {label}"),
        |event| {
            assert!(!client.video_mode_failed(mode), "host rejected {label}");
            let frame = take_frame(event)?;
            (frame.codec_label == label
                && frame.ready_at >= selected_at
                && previous.is_none_or(|(epoch, _)| frame.epoch > epoch))
            .then_some(frame)
        },
    );
    assert_frame(&first, codec, label);
    assert_eq!(client.active_video_codec(), codec);
    let mut latest = frame_stamp(&first);
    print_frame("selected", &first);
    drop(first);

    // Host reports the time to transport-confirm a recovery keyframe for each
    // stream window. Drain the switch's confirmation before requesting another.
    let mut confirmed_selection = false;
    wait_for(
        rx,
        &format!("{label} selection confirmation followed by an idle window"),
        |event| {
            if let NetEvent::ServerStat { timings, .. } = event {
                if timings.confirm_us.is_some() {
                    confirmed_selection = true;
                } else if confirmed_selection {
                    return Some(());
                }
            } else if let Some(frame) = take_frame(event) {
                if frame.codec_label == label && frame.epoch == latest.0 {
                    latest = frame_stamp(&frame);
                }
            }
            None
        },
    );

    let requested_at = Instant::now();
    client.request_keyframe();
    let mut confirmed_us = None;
    let mut recovered = None;
    let (stamp, confirm_us) = wait_for(rx, &format!("{label} requested recovery"), |event| {
        if let NetEvent::ServerStat { timings, .. } = event {
            confirmed_us = timings.confirm_us.or(confirmed_us);
        } else if let Some(frame) = take_frame(event) {
            if frame.codec_label == label
                && frame.epoch == latest.0
                && frame.ready_at >= requested_at
                && frame_stamp(&frame) > latest
            {
                assert_frame(&frame, codec, label);
                if recovered.is_none() {
                    print_frame("after keyframe request", &frame);
                }
                recovered = Some(frame_stamp(&frame));
            }
        }
        recovered.zip(confirmed_us)
    });
    assert_eq!(client.active_video_codec(), codec);
    println!(
        "recovery codec={codec} label={label} epoch={} frame={} confirm_us={confirm_us} observed_in={:?}",
        stamp.0,
        stamp.1,
        requested_at.elapsed()
    );
    stamp
}

fn take_frame(event: NetEvent) -> Option<Arc<FrameInfo>> {
    match event {
        NetEvent::Frame(slot) => slot.lock().unwrap().take(),
        _ => None,
    }
}

fn frame_stamp(frame: &FrameInfo) -> (u32, u32) {
    (frame.epoch, frame.frame_id)
}

fn assert_frame(frame: &FrameInfo, codec: u8, label: &str) {
    assert_eq!(frame.codec_label, label);
    assert!(
        frame.true_color && frame.hardware_video,
        "codec {codec} frame flags"
    );
    assert!(frame.width > 0 && frame.height > 0);
    assert_eq!(frame.stride, frame.width as usize * 4);
    assert_eq!(frame.data.len(), frame.stride * frame.height as usize);
    assert!(frame.gpu_texture.is_none());
}

fn print_frame(stage: &str, frame: &FrameInfo) {
    println!(
        "{stage} label={} epoch={} frame={} size={}x{} stride={} decoded_bytes={}",
        frame.codec_label,
        frame.epoch,
        frame.frame_id,
        frame.width,
        frame.height,
        frame.stride,
        frame.data.len(),
    );
}

fn wait_for<T>(
    rx: &Receiver<NetEvent>,
    what: &str,
    mut check: impl FnMut(NetEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|err| panic!("{what}: {err}"));
        match event {
            NetEvent::ConnectionFailed(ref reason) | NetEvent::Error(ref reason) => {
                panic!("{what}: {reason}");
            }
            _ => {}
        }
        let disconnect = match &event {
            NetEvent::Disconnected(reason) => Some(reason.clone()),
            _ => None,
        };
        if let Some(value) = check(event) {
            return value;
        }
        if let Some(reason) = disconnect {
            panic!("{what}: disconnected early: {reason}");
        }
    }
    panic!("{what}: deadline expired");
}

fn run_host(token: String) {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    assert_eq!(crate::paths::data_root(), &dir.join("RCRemote-Data"));
    let listener = Listener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind IPv4 loopback");
    let address = listener.local_addr().unwrap();
    let pending = dir.join("pending-address");
    fs::write(&pending, address.to_string()).unwrap();
    fs::rename(pending, dir.join(READY)).unwrap();

    let incoming = listener.accept(TIMEOUT).expect("accept loopback client");
    assert_eq!(incoming.remote_address().ip(), Ipv4Addr::LOCALHOST);
    let (transport, admission) = incoming.establish(TransportKind::Direct).unwrap();
    assert!(matches!(admission, Admission::Code));
    let cfg = ServerConfig {
        port: address.port(),
        token: Arc::new(Mutex::new(token)),
        fps: 15,
        max_clients: 1,
        ..ServerConfig::default()
    };
    server::handle_client(
        Box::new(transport),
        "full-chroma loopback",
        Arc::new(cfg),
        |_| {},
    )
    .expect("host session and worker shutdown");
    println!("host handler returned");
}

struct HostProcess {
    dir: PathBuf,
    child: Option<Child>,
}

impl HostProcess {
    fn start(token: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rcr-full-chroma-{}-{}",
            std::process::id(),
            rcremote::relay::random_secret(),
        ));
        fs::create_dir(&dir).unwrap();
        let mut host = Self { dir, child: None };

        // Session arbitration rejects an inbound/outbound collision for the
        // same device identity. Launching from another directory gives the
        // child its own portable identity and session leases.
        let source = std::env::current_exe().unwrap();
        let exe = host.dir.join("loopback-host.exe");
        if fs::hard_link(&source, &exe).is_err() {
            fs::copy(source, &exe).unwrap();
        }
        let log = File::create(host.dir.join(HOST_LOG)).unwrap();
        host.child = Some(
            Command::new(exe)
                .args(["--ignored", "--exact", TEST, "--nocapture"])
                .env(HOST_TOKEN, token)
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .stdout(Stdio::from(log.try_clone().unwrap()))
                .stderr(Stdio::from(log))
                .spawn()
                .expect("launch isolated loopback host"),
        );
        host
    }

    fn wait_ready(&mut self) -> SocketAddrV4 {
        let deadline = Instant::now() + TIMEOUT;
        let ready = self.dir.join(READY);
        loop {
            if let Ok(value) = fs::read_to_string(&ready) {
                let address: SocketAddrV4 = value.parse().expect("IPv4 address from host");
                assert_eq!(*address.ip(), Ipv4Addr::LOCALHOST);
                return address;
            }
            assert!(
                self.child.as_mut().unwrap().try_wait().unwrap().is_none(),
                "host exited before publishing its address"
            );
            assert!(
                Instant::now() < deadline,
                "host did not publish its address"
            );
            thread::sleep(POLL);
        }
    }

    fn wait_exit(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                assert!(status.success(), "host worker exited with {status}");
                return;
            }
            assert!(Instant::now() < deadline, "host worker did not exit");
            thread::sleep(POLL);
        }
    }

    fn assert_dxgi(&self) {
        let log = fs::read(self.dir.join(HOST_LOG)).unwrap();
        let log = String::from_utf8_lossy(&log);
        for label in ["h264_444", "avc444"] {
            let marker = format!(" backend=DXGI codec={label} ");
            let line = log
                .lines()
                .find(|line| line.contains(&marker))
                .unwrap_or_else(|| panic!("host did not report DXGI for {label}"));
            println!("{line}");
        }
        assert!(log.contains("host handler returned"));
    }
}

impl Drop for HostProcess {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if thread::panicking() {
            if let Ok(log) = fs::read(self.dir.join(HOST_LOG)) {
                eprintln!("{}", String::from_utf8_lossy(&log));
            }
        }
        if let Err(err) = fs::remove_dir_all(&self.dir) {
            eprintln!("failed to remove temporary loopback host profile: {err}");
        }
    }
}
