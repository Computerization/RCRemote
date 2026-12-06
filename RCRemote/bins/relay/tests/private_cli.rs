use rcremote::relay::{random_secret, valid_secret};
use rcremote::quic::relay::{connect, inspect, VERSION};
use rcremote::relay::{RelayInspection, WaitingHost};
use rcremote::transport::{ConnectAttempt, Transport};
use std::io::{BufRead, BufReader};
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
    let binary = std::env::var_os("RCR_RELAY_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_rcrrelay").into());
    let mut cmd = if let Some(runner) = std::env::var_os("RCR_RELAY_TEST_RUNNER") {
        let mut cmd = Command::new(runner);
        cmd.arg(binary);
        cmd
    } else {
        Command::new(binary)
    };
    let mut node = Node(
        cmd.args(["--port", "0", "--public-address", PUBLIC_ADDRESS])
            .current_dir(directory)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = node.0.stdout.take().unwrap();
    let (report, startup) = channel();
    thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        for line in lines.by_ref().take(2) {
            if report.send(line).is_err() {
                return;
            }
        }
    });
    let port_line = startup.recv_timeout(WAIT).unwrap().unwrap();
    let port: u16 = port_line
        .split_whitespace()
        .last()
        .unwrap()
        .parse()
        .unwrap();
    let invitation = startup.recv_timeout(WAIT).unwrap().unwrap();
    let key = invitation
        .strip_prefix(&format!("RCR-NODE {PUBLIC_ADDRESS} "))
        .unwrap();
    assert!(valid_secret(key));
    (node, format!("127.0.0.1:{port}"), key.to_owned())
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
    assert!(matches!(inspection, RelayInspection::Detected { node, host: WaitingHost::Present(Some(host)) }
        if node.compatible_with(VERSION) && host.compatible_with(rcremote::quic::VERSION)));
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
    assert!(matches!(inspect(&address, Some(&room), WAIT, &ConnectAttempt::default()).unwrap(),
        RelayInspection::Detected { host: WaitingHost::Absent, .. }));
    drop(node);

    let (restarted, _, retained_key) = start_node(&directory);
    assert_eq!(retained_key, key);
    drop(restarted);
    std::fs::remove_file(key_path).unwrap();
    std::fs::remove_dir(directory).unwrap();
}
