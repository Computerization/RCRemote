//! Installation key and per-peer leases shared by the GUI and CLI.

use rcremote::session::{DeviceId, DeviceKey};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
#[cfg(not(windows))]
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;

const REVERSE_CONTROL: &str = "当前设备与该设备之间已有反方向的远程会话";

/// Pre-login hosting runs inside the console session's SYSTEM bridge, which has
/// no access to the signed-in user's profile. The GUI publishes the device key
/// with machine scope; the bridge installs it here before serving. A different
/// user may sign in later, so the override is replaceable rather than one-shot.
static OVERRIDE: std::sync::RwLock<Option<&'static DeviceKey>> = std::sync::RwLock::new(None);

pub(crate) fn install_override(key: DeviceKey) {
    // One leak per hosted sign-in session; the key is a tiny fixed-size value.
    let key: &'static DeviceKey = Box::leak(Box::new(key));
    *OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = Some(key);
}

pub(crate) fn key() -> Result<&'static DeviceKey, String> {
    if let Some(key) = *OVERRIDE.read().unwrap_or_else(|e| e.into_inner()) {
        return Ok(key);
    }
    static KEY: OnceLock<Result<DeviceKey, String>> = OnceLock::new();
    KEY.get_or_init(|| load_key(crate::paths::data_root()))
        .as_ref()
        .map_err(Clone::clone)
}

fn load_key(root: &Path) -> Result<DeviceKey, String> {
    let path = root.join("device-key");
    let guard = open_lock(&root.join("device-key.lock")).map_err(storage_error)?;
    guard.lock().map_err(storage_error)?;
    match fs::read(&path) {
        Ok(bytes) => {
            #[cfg(windows)]
            let bytes = crate::dpapi::protected(&bytes, false)?;
            DeviceKey::from_seed(&bytes)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let seed = DeviceKey::generate_seed()?;
            save_key(&path, &seed)?;
            DeviceKey::from_seed(&seed)
        }
        Err(error) => Err(storage_error(error)),
    }
}

/// The raw device identity seed, for the pre-login host's machine-scoped copy.
pub(crate) fn seed() -> Result<Vec<u8>, String> {
    if let Some(seed) = OVERRIDE.read().unwrap_or_else(|e| e.into_inner()).map(|key| key.seed()) {
        return Ok(seed.to_vec());
    }
    let root = crate::paths::data_root();
    let path = root.join("device-key");
    let guard = open_lock(&root.join("device-key.lock")).map_err(storage_error)?;
    guard.lock().map_err(storage_error)?;
    let bytes = match fs::read(&path) {
        Ok(bytes) => {
            #[cfg(windows)]
            let bytes = crate::dpapi::protected(&bytes, false)?;
            bytes
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let seed = DeviceKey::generate_seed()?;
            save_key(&path, &seed)?;
            seed.to_vec()
        }
        Err(error) => return Err(storage_error(error)),
    };
    DeviceKey::from_seed(&bytes)?;
    Ok(bytes)
}

#[cfg(windows)]
fn save_key(path: &Path, seed: &[u8]) -> Result<(), String> {
    crate::dpapi::save_protected(path, seed)
}

#[cfg(not(windows))]
fn save_key(path: &Path, seed: &[u8]) -> Result<(), String> {
    let scratch = path.with_extension(format!("{}.tmp", rcremote::crypto::gen_token()));
    let mut file = no_public_access()
        .write(true)
        .create_new(true)
        .open(&scratch)
        .map_err(storage_error)?;
    let result = (|| {
        file.write_all(seed)?;
        file.sync_all()?;
        fs::rename(&scratch, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&scratch);
    }
    result.map_err(storage_error)
}

fn no_public_access() -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.mode(0o600);
        options
    }
    #[cfg(not(unix))]
    OpenOptions::new()
}

fn open_lock(path: &Path) -> io::Result<File> {
    no_public_access()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn storage_error(error: io::Error) -> String {
    format!("无法访问设备身份数据：{error}")
}

#[derive(Clone, Copy)]
pub(crate) enum Direction {
    Inbound,
    Outbound,
}

pub(crate) struct SessionLease {
    _lease: Option<File>,
}

pub(crate) fn register(id: DeviceId, direction: Direction) -> Result<SessionLease, String> {
    if OVERRIDE.read().unwrap_or_else(|e| e.into_inner()).is_some() {
        // Pre-login hosting has no user profile to share lease files with.
        return Ok(SessionLease::detached());
    }
    register_at(crate::paths::data_root(), id, direction)
}

impl SessionLease {
    fn detached() -> Self {
        Self { _lease: None }
    }
}

fn register_at(root: &Path, id: DeviceId, direction: Direction) -> Result<SessionLease, String> {
    use std::fmt::Write as _;
    let mut name = String::with_capacity(64);
    for byte in id {
        write!(name, "{byte:02x}").unwrap();
    }
    let base = root.join("device-sessions");
    fs::create_dir_all(&base).map_err(storage_error)?;
    let peer = base.join(name);
    let (dir, opposite) = match direction {
        Direction::Inbound => ("in", "out"),
        Direction::Outbound => ("out", "in"),
    };
    // Serialize the check and reservation for this pair. Session leases are
    // shared locks so multiple connections in the same direction are allowed.
    let gate = open_lock(&peer.with_extension("gate")).map_err(storage_error)?;
    gate.lock().map_err(storage_error)?;
    let reverse = open_lock(&peer.with_extension(opposite)).map_err(storage_error)?;
    match reverse.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(REVERSE_CONTROL.into()),
        Err(TryLockError::Error(error)) => return Err(storage_error(error)),
    }
    let lease = open_lock(&peer.with_extension(dir)).map_err(storage_error)?;
    lease.lock_shared().map_err(storage_error)?;
    Ok(SessionLease { _lease: Some(lease) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_prelogin_lease_needs_no_directory_handle() {
        assert!(SessionLease::detached()._lease.is_none());
    }

    struct Profile(std::path::PathBuf);

    impl Profile {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("rcr-device-{}", rcremote::crypto::gen_token()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn persist_one_key_for_concurrent_launches() {
        let profile = Profile::new();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| load_key(&profile.0).unwrap());
            let second = load_key(&profile.0).unwrap();
            assert_eq!(first.join().unwrap().public_key(), second.public_key());
            assert_eq!(
                load_key(&profile.0).unwrap().public_key(),
                second.public_key()
            );
        });
    }

    #[test]
    fn block_only_reverse_sessions_until_all_leases_end() {
        use Direction::*;
        let profile = Profile::new();
        let register = |id, direction| register_at(&profile.0, id, direction);
        let a = [1; 32];
        let c = [2; 32];
        let first = register(a, Inbound).unwrap();
        let second = register(a, Inbound).unwrap();
        let _other = register(c, Outbound).unwrap();
        assert_eq!(register(a, Outbound).err().unwrap(), REVERSE_CONTROL);
        drop(first);
        assert_eq!(register(a, Outbound).err().unwrap(), REVERSE_CONTROL);
        drop(second);
        let reverse = register(a, Outbound).unwrap();
        assert_eq!(register(a, Inbound).err().unwrap(), REVERSE_CONTROL);
        drop(reverse);
        assert!(register(a, Inbound).is_ok());
    }

    use rcremote::net::Conn;
    use rcremote::quic::{self, QuicTransport};
    use rcremote::session;
    use rcremote::transport::{ConnectAttempt, TransportKind};
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);
    const TOKEN: &str = "device identity test";

    #[derive(Clone, Copy)]
    enum Route<'a> {
        Direct,
        OrganizationDirect,
        Relay(&'a str),
    }

    fn transports(route: Route<'_>) -> (Conn, Conn) {
        let attempt = ConnectAttempt::default();
        let (controller, host) = match route {
            Route::Direct | Route::OrganizationDirect => std::thread::scope(|scope| {
                let listener = quic::Listener::bind(("127.0.0.1", 0)).unwrap();
                let address = listener.local_addr().unwrap();
                let worker = scope.spawn(move || {
                    listener
                        .accept(WAIT)
                        .unwrap()
                        .establish(TransportKind::Direct)
                        .unwrap()
                });
                let (remote, org_id) = if matches!(route, Route::OrganizationDirect) {
                    let id = rcremote::relay::random_secret();
                    let controller =
                        QuicTransport::connect_organization(address, &id, TOKEN, &attempt).unwrap();
                    (controller, Some(id))
                } else {
                    let controller =
                        QuicTransport::connect(&address.to_string(), WAIT, &attempt).unwrap();
                    (controller, None)
                };
                let (host, admission) = worker.join().unwrap();
                match (org_id, admission) {
                    (None, quic::Admission::Code) => {}
                    (Some(expected), quic::Admission::Organization { id, proof }) => {
                        assert_eq!(id, expected);
                        let binding = host.binding().unwrap();
                        assert_eq!(
                            proof,
                            rcremote::hub::direct_proof(
                                TOKEN,
                                binding[..16].try_into().unwrap(),
                                &id
                            ),
                        );
                    }
                    _ => panic!("wrong admission"),
                }
                (remote, host)
            }),
            Route::Relay(address) => std::thread::scope(|scope| {
                let room = rcremote::relay::random_secret();
                let host_room = room.clone();
                let host_attempt = &attempt;
                let (ready, registered) = mpsc::sync_channel(1);
                let worker = scope.spawn(move || {
                    quic::relay::connect(
                        address,
                        &host_room,
                        None,
                        true,
                        host_attempt,
                        WAIT,
                        |_| ready.send(()).unwrap(),
                    )
                    .unwrap()
                });
                registered.recv_timeout(WAIT).unwrap();
                let controller = quic::relay::connect(
                    address,
                    &room,
                    None,
                    false,
                    &ConnectAttempt::default(),
                    WAIT,
                    |_| {},
                )
                .unwrap();
                (controller, worker.join().unwrap())
            }),
        };
        (
            Conn::new(Box::new(controller)).unwrap(),
            Conn::new(Box::new(host)).unwrap(),
        )
    }

    struct Bound {
        conn: Conn,
        _lease: Option<SessionLease>,
    }

    fn handshake(
        controller: Option<&Profile>,
        host: Option<&Profile>,
        route: Route<'_>,
    ) -> (Result<Bound, String>, Result<Bound, String>) {
        let (mut client_conn, mut host_conn) = transports(route);
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                let token = Mutex::new(TOKEN.to_string());
                let lease = if let Some(profile) = host {
                    let key = OnceLock::new();
                    session::authenticate_host_with_identity(
                        &mut host_conn,
                        &token,
                        true,
                        || {
                            key.get_or_init(|| load_key(&profile.0))
                                .as_ref()
                                .map_err(Clone::clone)
                        },
                        |peer| register_at(&profile.0, peer, Direction::Inbound),
                    )?
                    .unwrap()
                    .1
                } else {
                    session::authenticate_host(&mut host_conn, &token, true)?.unwrap();
                    None
                };
                Ok(Bound {
                    conn: host_conn,
                    _lease: lease,
                })
            });
            let client = (|| {
                let lease = if let Some(profile) = controller {
                    let key = OnceLock::new();
                    session::authenticate_client_with_identity(
                        &mut client_conn,
                        "test",
                        TOKEN,
                        true,
                        || {
                            key.get_or_init(|| load_key(&profile.0))
                                .as_ref()
                                .map_err(Clone::clone)
                        },
                        |peer| register_at(&profile.0, peer, Direction::Outbound),
                    )?
                    .1
                } else {
                    session::authenticate_client_with_viewport(
                        &mut client_conn,
                        "test",
                        TOKEN,
                        true,
                    )?;
                    None
                };
                Ok(Bound {
                    conn: client_conn,
                    _lease: lease,
                })
            })();
            (client, worker.join().unwrap())
        })
    }

    #[test]
    fn enforce_pair_direction_across_direct_relay_and_organization() {
        let a = Profile::new();
        let b = Profile::new();
        let c = Profile::new();
        let (ab, ba) = handshake(Some(&a), Some(&b), Route::Direct);
        let (ab, ba) = (ab.unwrap(), ba.unwrap());
        assert_eq!(ab.conn.session_id, ba.conn.session_id);
        assert!(ab._lease.is_some() && ba._lease.is_some());
        let relay = quic::relay::Service::start_with_options(0, None, 4, false).unwrap();
        let relay_address = format!("127.0.0.1:{}", relay.port());

        let (reverse_client, reverse_host) =
            handshake(Some(&b), Some(&a), Route::Relay(&relay_address));
        assert!(reverse_client.err().unwrap().contains(REVERSE_CONTROL));
        assert!(reverse_host.err().unwrap().contains(REVERSE_CONTROL));

        let (bc, cb) = handshake(Some(&b), Some(&c), Route::OrganizationDirect);
        let (bc, cb) = (bc.unwrap(), cb.unwrap());
        assert!(bc._lease.is_some() && cb._lease.is_some());

        // A has torn down its side. B still holds the inbound lease so it
        // must decline the connection even though A's host accepted its proof.
        drop(ab);
        let (reverse_client, reverse_host) =
            handshake(Some(&b), Some(&a), Route::OrganizationDirect);
        assert_eq!(reverse_client.err().unwrap(), REVERSE_CONTROL);
        assert!(reverse_host.is_err());

        drop(ba);
        let (reverse_client, reverse_host) =
            handshake(Some(&b), Some(&a), Route::Relay(&relay_address));
        assert!(reverse_client.unwrap()._lease.is_some());
        assert!(reverse_host.unwrap()._lease.is_some());
    }

    #[test]
    fn both_quic_directions_keep_legacy_authentication_and_viewport() {
        let new = Profile::new();
        for (controller, host) in [(Some(&new), None), (None, Some(&new))] {
            let (client, host) = handshake(controller, host, Route::Direct);
            assert!(client.unwrap()._lease.is_none());
            let host = host.unwrap();
            assert!(host._lease.is_none());
            assert!(host.conn.adaptive_viewport);
            assert!(!new.0.join("device-key").exists());
        }
    }
}
