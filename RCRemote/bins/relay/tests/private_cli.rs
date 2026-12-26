use rcremote::quic::relay::{connect, inspect, VERSION};
use rcremote::relay::{random_secret, valid_secret};
use rcremote::relay::{RelayInspection, WaitingHost};
use rcremote::transport::{ConnectAttempt, Transport};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(8);
const PUBLIC_ADDRESS: &str = "relay.example.org:48064";

struct Node(Child);

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_node(directory: &Path) -> (Node, String, String) {
    let (node, startup) = spawn_node(
        directory,
        &["--port", "0", "--public-address", PUBLIC_ADDRESS],
        2,
    );
    let port = startup_port(&startup);
    let invitation = startup.recv_timeout(WAIT).unwrap().unwrap();
    let (published, key) = rcremote::relay::parse_invitation(&invitation).unwrap();
    assert_eq!(published, PUBLIC_ADDRESS);
    assert!(valid_secret(&key));
    assert!(!invitation.contains(char::is_whitespace));
    (node, format!("127.0.0.1:{port}"), key)
}

fn spawn_node(
    directory: &Path,
    args: &[&str],
    lines: usize,
) -> (Node, std::sync::mpsc::Receiver<std::io::Result<String>>) {
    let binary = std::env::var_os("RCR_RELAY_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_rcrrelay").into());
    let mut cmd = if let Some(runner) = std::env::var_os("RCR_RELAY_TEST_RUNNER") {
        let mut cmd = Command::new(runner);
        cmd.arg(binary);
        cmd
    } else {
        Command::new(binary)
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let ticket = "a".repeat(64);
    let expected_ticket = ticket.clone();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "POST /rcu-launch HTTP/1.1\r\n");
        let mut authorized = false;
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
            authorized |= line.trim_end() == format!("Authorization: Bearer {expected_ticket}");
        }
        assert!(authorized);
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let mut node = Node(
        cmd.args(args)
            .env("RCU_LAUNCH_ADDRESS", address.to_string())
            .env("RCU_LAUNCH_TICKET", ticket)
            .current_dir(directory)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = node.0.stdout.take().unwrap();
    let (report, startup) = channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().take(lines) {
            if report.send(line).is_err() {
                return;
            }
        }
    });
    (node, startup)
}

fn startup_port(startup: &std::sync::mpsc::Receiver<std::io::Result<String>>) -> u16 {
    startup
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn running_both_relay_roles_keeps_the_managed_key_private() {
    let directory = std::env::temp_dir().join(format!("rcrrelay-dual-{}", random_secret()));
    std::fs::create_dir(&directory).unwrap();
    let personal_port = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let personal_address = format!("localhost:{personal_port}");
    let (node, startup) = spawn_node(
        &directory,
        &[
            "--port",
            "0",
            "--managed",
            "--public-address",
            PUBLIC_ADDRESS,
            "--key-file",
            "managed.key",
            "--personal-address",
            &personal_address,
            "--personal-port",
            &personal_port.to_string(),
            "--personal-key-file",
            "personal.key",
        ],
        4,
    );
    let managed_port = startup_port(&startup);
    let state = startup.recv_timeout(WAIT).unwrap().unwrap();
    assert!(state.contains(PUBLIC_ADDRESS));
    assert_eq!(startup_port(&startup), personal_port);
    let invite = startup.recv_timeout(WAIT).unwrap().unwrap();
    let (address, access_key) = rcremote::relay::parse_invitation(&invite).unwrap();
    let admin_key = std::fs::read_to_string(directory.join("managed.key")).unwrap();
    assert_eq!(address, personal_address);
    assert_ne!(access_key, admin_key.trim());
    for address in [
        format!("127.0.0.1:{personal_port}"),
        format!("127.0.0.1:{managed_port}"),
    ] {
        assert!(matches!(
            inspect(&address, None, WAIT, &ConnectAttempt::default()).unwrap(),
            RelayInspection::Detected { .. }
        ));
    }
    let managed = format!("127.0.0.1:{managed_port}");
    let timeout = Duration::from_millis(450);
    assert!(rcremote::udp_relay::probe_managed(&managed, admin_key.trim(), WAIT).is_ok());
    assert!(rcremote::udp_relay::probe_managed(&managed, &access_key, timeout).is_err());
    drop(node);
    std::fs::remove_file(directory.join("managed.key")).unwrap();
    std::fs::remove_file(directory.join("personal.key")).unwrap();
    std::fs::remove_dir(directory).unwrap();
}

#[test]
fn private_cli_registers_forwards_and_keeps_the_node_key() {
    let directory = std::env::temp_dir().join(format!("rcrrelay-{}", random_secret()));
    std::fs::create_dir(&directory).unwrap();
    let (node, address, key) = start_node(&directory);
    let key_path = directory.join("rcrrelay.key");
    assert_eq!(std::fs::read_to_string(&key_path).unwrap().trim(), key);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    let room = random_secret();
    assert!(connect(
        &address,
        &room,
        Some(&random_secret()),
        true,
        &ConnectAttempt::default(),
        WAIT,
        |_| panic!("wrong key was accepted"),
    )
    .is_err());

    let (registered, ready) = channel();
    let (read_back, acknowledged) = channel();
    let (host_addr, host_room, host_key) = (address.clone(), room.clone(), key.clone());
    let host = thread::spawn(move || {
        let mut peer = connect(
            &host_addr,
            &host_room,
            Some(&host_key),
            true,
            &ConnectAttempt::default(),
            WAIT,
            |_| registered.send(()).unwrap(),
        )
        .unwrap();
        peer.set_read_timeout(Some(WAIT)).unwrap();
        let mut byte = [0];
        assert_eq!(peer.read(&mut byte).unwrap(), 1);
        assert_eq!(byte, [11]);
        peer.write_all(&[22]).unwrap();
        acknowledged.recv_timeout(WAIT).unwrap();
    });
    ready.recv_timeout(WAIT).unwrap();
    let inspection = inspect(&address, Some(&room), WAIT, &ConnectAttempt::default()).unwrap();
    assert!(
        matches!(inspection, RelayInspection::Detected { node, host: WaitingHost::Present(Some(host)) }
        if node.compatible_with(VERSION) && host.compatible_with(rcremote::quic::VERSION))
    );
    let mut peer = connect(
        &address,
        &room,
        None,
        false,
        &ConnectAttempt::default(),
        WAIT,
        |_| unreachable!(),
    )
    .unwrap();
    peer.set_read_timeout(Some(WAIT)).unwrap();
    peer.write_all(&[11]).unwrap();
    let mut byte = [0];
    assert_eq!(peer.read(&mut byte).unwrap(), 1);
    assert_eq!(byte, [22]);
    read_back.send(()).unwrap();
    host.join().unwrap();
    drop(peer);
    assert!(matches!(
        inspect(&address, Some(&room), WAIT, &ConnectAttempt::default()).unwrap(),
        RelayInspection::Detected {
            host: WaitingHost::Absent,
            ..
        }
    ));
    drop(node);

    let (restarted, _, retained_key) = start_node(&directory);
    assert_eq!(retained_key, key);
    drop(restarted);
    std::fs::remove_file(key_path).unwrap();
    std::fs::remove_dir(directory).unwrap();
}
