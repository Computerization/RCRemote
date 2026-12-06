use super::{Command, PlatformHost};
use crate::server::{self, ServerConfig};
use rcremote::hub::{direct_proof, HostOffer, Path, Phase, Report, SessionKey, DIRECT_MARKER};
use rcremote::transport::{ConnectAttempt, DirectTransport, RelayTransport};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc::Sender, Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
pub struct DirectGrants(Mutex<HashMap<String, Grant>>);

#[derive(Clone)]
struct Grant {
    offer: HostOffer,
    attempt: Arc<ConnectAttempt>,
    config: Arc<ServerConfig>,
    sender: Sender<Command>,
    claimed: Arc<AtomicBool>,
}

impl DirectGrants {
    /// Returns false when the socket belongs to the normal connection-code listener.
    pub(crate) fn serve_if_managed(&self, socket: &mut TcpStream) -> io::Result<bool> {
        let wait = Duration::from_secs(3);
        socket.set_read_timeout(Some(wait))?;
        let mut first = [0];
        if socket.peek(&mut first)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if first[0] != DIRECT_MARKER[0] {
            return Ok(false);
        }
        socket.set_write_timeout(Some(wait))?;
        let mut header = [0; 36];
        socket.read_exact(&mut header)?;
        let id = std::str::from_utf8(&header[4..]).map_err(|_| io::ErrorKind::InvalidData)?;
        if header[..4] != DIRECT_MARKER {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let grant = self
            .0
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(io::ErrorKind::PermissionDenied)?;
        let nonce = rcremote::crypto::rand_salt();
        socket.write_all(&nonce)?;
        let mut proof = [0; 32];
        socket.read_exact(&mut proof)?;
        let expected = direct_proof(&grant.config.token.lock().unwrap(), &nonce, id);
        if !rcremote::crypto::ct_eq(&expected, &proof) || grant.claimed.swap(true, Ordering::AcqRel)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        grant.attempt.attach(socket)?;
        let transport = DirectTransport::from_stream(socket.try_clone()?, socket.peer_addr()?)?;
        serve(grant, transport, "direct");
        Ok(true)
    }
}

pub(super) struct Hosting {
    host: PlatformHost,
    running: HashMap<String, Arc<ConnectAttempt>>,
    completed: std::collections::HashSet<String>,
}

impl Hosting {
    pub fn new(host: PlatformHost) -> Self {
        Self {
            host,
            running: HashMap::new(),
            completed: Default::default(),
        }
    }

    pub fn reconcile(&mut self, offers: Vec<HostOffer>, sender: &Sender<Command>) {
        self.running.retain(|id, attempt| {
            let keep = offers.iter().any(|offer| &offer.id == id);
            if !keep {
                attempt.cancel();
                self.host.grants.0.lock().unwrap().remove(id);
            }
            keep
        });
        self.completed
            .retain(|id| offers.iter().any(|offer| &offer.id == id));
        for offer in offers {
            if !self.running.contains_key(&offer.id) && !self.completed.contains(&offer.id) {
                self.start(offer, sender.clone());
            }
        }
    }

    fn start(&mut self, offer: HostOffer, sender: Sender<Command>) {
        let keys = SessionKey::new();
        let Ok(token) = keys.derive(offer.peer_key, &offer.id) else {
            send(&sender, &offer.id, Phase::Failed, None);
            self.completed.insert(offer.id);
            return;
        };
        let config = Arc::new(ServerConfig {
            token: Arc::new(Mutex::new(token)),
            bitrate_kbps: offer.bitrate_kbps,
            max_bitrate_kbps: Some(offer.bitrate_kbps),
            media_policy: offer.media_policy.clone(),
            controllers: Some(self.host.controllers.clone()),
            ..Default::default()
        });
        let attempt = Arc::new(ConnectAttempt::default());
        let id = offer.id.clone();
        let grant = Grant {
            offer,
            attempt: attempt.clone(),
            config,
            sender,
            claimed: Arc::default(),
        };
        let public_key = Some(keys.public_key());
        match grant.offer.path.clone() {
            Path::Direct { .. } => {
                self.host
                    .grants
                    .0
                    .lock()
                    .unwrap()
                    .insert(id.clone(), grant.clone());
                send(&grant.sender, &id, Phase::Ready, public_key);
            }
            Path::Relay { relay, room } => {
                std::thread::spawn(move || {
                    let Some(registration_key) = grant.offer.registration_key.as_deref() else {
                        send(&grant.sender, &grant.offer.id, Phase::Failed, None);
                        return;
                    };
                    let result = RelayTransport::connect_private(
                        &relay.address,
                        &room,
                        Some(registration_key),
                        &grant.attempt,
                        || send(&grant.sender, &grant.offer.id, Phase::Ready, public_key),
                    );
                    match result {
                        Ok(transport) if !grant.attempt.is_cancelled() => {
                            serve(grant, transport, "relay")
                        }
                        _ => send(&grant.sender, &grant.offer.id, Phase::Failed, None),
                    }
                });
            }
        }
        self.running.insert(id, attempt);
    }

    pub fn finish(&mut self, id: &str) {
        self.host.grants.0.lock().unwrap().remove(id);
        self.running.remove(id);
        self.completed.insert(id.to_owned());
    }
}

fn serve(grant: Grant, transport: impl rcremote::transport::Transport + 'static, path: &str) {
    let mut connected = false;
    let _ = server::handle_client(Box::new(transport), path, grant.config.clone(), |_| {
        connected = true;
        send(&grant.sender, &grant.offer.id, Phase::Active, None);
    });
    grant.attempt.finish();
    let phase = if connected {
        Phase::Finished
    } else {
        Phase::Failed
    };
    send(&grant.sender, &grant.offer.id, phase, None);
}

fn send(sender: &Sender<Command>, id: &str, phase: Phase, public_key: Option<[u8; 32]>) {
    let _ = sender.send(Command::HostReport(Report {
        offer_id: id.into(),
        phase,
        public_key,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::net::Conn;
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::mpsc;

    #[test]
    fn direct_grant_authenticates_with_a_single_use_session_secret() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let id = rcremote::relay::random_secret();
        let peer = SessionKey::new();
        let (sender, reports) = mpsc::channel();
        let platform = PlatformHost::default();
        let registry = platform.grants.clone();
        let mut hosting = Hosting::new(platform);
        hosting.reconcile(
            vec![HostOffer {
                media_policy: None,
                id: id.clone(),
                path: Path::Direct {
                    addresses: vec![address.to_string().parse().unwrap()],
                },
                peer_key: peer.public_key(),
                bitrate_kbps: 20_000,
                registration_key: None,
            }],
            &sender,
        );
        let Command::HostReport(Report {
            phase: Phase::Ready,
            public_key: Some(key),
            ..
        }) = reports.recv().unwrap()
        else {
            panic!("direct route did not report readiness");
        };
        let token = peer.derive(key, &id).unwrap();
        let endpoint = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            assert!(registry.serve_if_managed(&mut first).unwrap());
            let (mut second, _) = listener.accept().unwrap();
            assert_eq!(
                registry.serve_if_managed(&mut second).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        });
        let attempt = ConnectAttempt::default();
        let transport =
            DirectTransport::connect_organization(address, &id, &token, &attempt).unwrap();
        let mut conn = Conn::new(Box::new(transport)).unwrap();
        rcremote::session::authenticate_client(&mut conn, "test", &token, true).unwrap();
        assert!(matches!(
            reports.recv_timeout(Duration::from_secs(3)).unwrap(),
            Command::HostReport(Report {
                phase: Phase::Active,
                ..
            })
        ));
        conn.shutdown();
        attempt.finish();
        let transport =
            DirectTransport::connect_organization(address, &id, &token, &attempt).unwrap();
        let mut conn = Conn::new(Box::new(transport)).unwrap();
        assert!(rcremote::session::authenticate_client(&mut conn, "test", &token, true).is_err());
        endpoint.join().unwrap();
    }
}
