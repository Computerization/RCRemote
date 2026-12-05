use rcremote::relay::{random_secret, valid_secret};
use rcremote::transport::{ConnectAttempt, RelayTransport, Transport};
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
    assert!(RelayTransport::connect_private(
        &address,
        &room,
        Some(&random_secret()),
        &ConnectAttempt::default(),
        || panic!("wrong key was accepted"),
    )
    .is_err());

    let (registered, ready) = channel();
    let (host_addr, host_room, host_key) = (address.clone(), room.clone(), key.clone());
    let host = thread::spawn(move || {
        let mut peer = RelayTransport::connect_private(
            &host_addr,
            &host_room,
            Some(&host_key),
            &ConnectAttempt::default(),
            || registered.send(()).unwrap(),
        )
        .unwrap();
        peer.set_read_timeout(Some(WAIT)).unwrap();
        let mut byte = [0];
        assert_eq!(peer.read(&mut byte).unwrap(), 1);
        assert_eq!(byte, [11]);
        peer.write_all(&[22]).unwrap();
    });
    ready.recv_timeout(WAIT).unwrap();
    let mut peer = RelayTransport::connect_private(
        &address,
        &room,
        None,
        &ConnectAttempt::default(),
        || unreachable!(),
    )
    .unwrap();
    peer.set_read_timeout(Some(WAIT)).unwrap();
    peer.write_all(&[11]).unwrap();
    let mut byte = [0];
    assert_eq!(peer.read(&mut byte).unwrap(), 1);
    assert_eq!(byte, [22]);
    host.join().unwrap();
    drop(node);

    let (restarted, _, retained_key) = start_node(&directory);
    assert_eq!(retained_key, key);
    drop(restarted);
    std::fs::remove_file(key_path).unwrap();
    std::fs::remove_dir(directory).unwrap();
}
