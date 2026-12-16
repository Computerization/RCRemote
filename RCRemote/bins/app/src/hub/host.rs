use super::{Command, PlatformHost};
#[cfg(windows)]
use crate::server::{self, ServerConfig};
#[cfg(target_os = "macos")]
use macos::Session as ServerConfig;
use rcremote::hub::{direct_proof, HostOffer, Path, Phase, Report, SessionKey};
use rcremote::quic::{self, QuicTransport};
use rcremote::transport::ConnectAttempt;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc::Sender, Arc, Mutex};
use std::time::Duration;

#[cfg(target_os = "macos")]
pub(super) mod macos;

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
    pub(crate) fn serve_direct(
        &self,
        transport: QuicTransport,
        id: &str,
        proof: &[u8; 32],
    ) -> io::Result<()> {
        let grant = self
            .0
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(io::ErrorKind::PermissionDenied)?;
        let nonce = transport.binding()?[..16].try_into().unwrap();
        let expected = direct_proof(&grant.config.token.lock().unwrap(), &nonce, id);
        if !rcremote::crypto::ct_eq(&expected, proof) || grant.claimed.swap(true, Ordering::AcqRel)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        transport.bind_attempt(&grant.attempt)?;
        serve(grant, transport, "direct");
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Hosting {
    host: PlatformHost,
    running: HashMap<String, HostedOffer>,
    completed: std::collections::HashSet<String>,
    #[cfg(target_os = "macos")]
    listener: Option<macos::Listener>,
}

struct HostedOffer {
    attempt: Arc<ConnectAttempt>,
    active: bool,
}

impl Hosting {
    pub fn new(host: PlatformHost) -> Self {
        Self {
            host,
            running: HashMap::new(),
            completed: Default::default(),
            #[cfg(target_os = "macos")]
            listener: None,
        }
    }

    #[cfg(target_os = "macos")]
    pub fn set_enabled(&self, enabled: bool) {
        self.host.set_enabled(enabled);
    }

    #[cfg(target_os = "macos")]
    pub fn enabled(&self) -> bool {
        self.host.enabled()
    }

    #[cfg(target_os = "macos")]
    pub fn addresses(&mut self, enabled: bool) -> Vec<std::net::SocketAddrV4> {
        if !enabled {
            self.listener = None;
            return Vec::new();
        }
        if self.listener.is_none() {
            match macos::Listener::start(self.host.grants.clone()) {
                Ok(listener) => self.listener = Some(listener),
                Err(error) => rcremote::warn2!("[mac-host] organization LAN listener unavailable: {error}"),
            }
        }
        self.listener.as_ref().map_or_else(Vec::new, macos::Listener::addresses)
    }

    #[cfg(windows)]
    pub(super) fn is_controlled(&self) -> bool {
        self.host.controllers.status().is_some()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn is_controlled(&self) -> bool {
        self.has_active_offer()
    }

    pub fn reconcile(
        &mut self,
        offers: Vec<HostOffer>,
        sender: &Sender<Command>,
        candidate: Option<&reqwest::blocking::RequestBuilder>,
    ) {
        self.running.retain(|id, hosted| {
            let keep = offers.iter().any(|offer| &offer.id == id);
            if !keep {
                hosted.attempt.cancel();
                self.host.grants.0.lock().unwrap().remove(id);
            }
            keep
        });
        self.completed
            .retain(|id| offers.iter().any(|offer| &offer.id == id));
        for offer in offers {
            if !self.running.contains_key(&offer.id) && !self.completed.contains(&offer.id) {
                self.start(offer, sender.clone(), candidate);
            }
        }
    }

    fn start(
        &mut self,
        offer: HostOffer,
        sender: Sender<Command>,
        candidate: Option<&reqwest::blocking::RequestBuilder>,
    ) {
        let keys = SessionKey::new();
        let Ok(token) = keys.derive(offer.peer_key, &offer.id) else {
            send(&sender, &offer.id, Phase::Failed, None);
            self.completed.insert(offer.id);
            return;
        };
        #[cfg(windows)]
        let relay_limit = matches!(offer.path, Path::Relay { .. }).then_some(offer.bitrate_kbps);
        #[cfg(windows)]
        let config = Arc::new(ServerConfig {
            token: Arc::new(Mutex::new(token)),
            bitrate_kbps: relay_limit.map_or(0, |limit| {
                offer.initial_bitrate_kbps.unwrap_or(limit).min(limit)
            }),
            max_bitrate_kbps: relay_limit,
            media_policy: offer.media_policy.clone(),
            controllers: Some(self.host.controllers.clone()),
            ..Default::default()
        });
        #[cfg(target_os = "macos")]
        let config = Arc::new(ServerConfig::new(token, &offer));
        let attempt = Arc::new(ConnectAttempt::default());
        #[cfg(target_os = "macos")]
        if !self.host.track(&attempt) {
            return;
        }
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
                if let Some(request) = candidate.and_then(|r| r.try_clone()) {
                    let grants = self.host.grants.clone();
                    std::thread::spawn(move || accept_candidate(grant, grants, request));
                }
            }
            Path::Relay { relay, room } => {
                std::thread::spawn(move || {
                    let Some(registration_key) = grant.offer.registration_key.as_deref() else {
                        send(&grant.sender, &grant.offer.id, Phase::Failed, None);
                        return;
                    };
                    let result = quic::relay::connect(
                        &relay.address,
                        &room,
                        Some(registration_key),
                        true,
                        &grant.attempt,
                        Duration::from_secs(5),
                        |_| send(&grant.sender, &grant.offer.id, Phase::Ready, public_key),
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
        self.running.insert(
            id,
            HostedOffer {
                attempt,
                active: false,
            },
        );
    }

    pub fn report(&mut self, report: &Report) -> bool {
        let id = &report.offer_id;
        if !self.running.contains_key(id) && !self.completed.contains(id) {
            return false;
        }
        match report.phase {
            Phase::Active => {
                if let Some(hosted) = self.running.get_mut(id) {
                    hosted.active = true;
                }
            }
            Phase::Finished | Phase::Failed => {
                self.host.grants.0.lock().unwrap().remove(id);
                self.running.remove(id);
                self.completed.insert(id.clone());
            }
            Phase::Ready => {}
        }
        true
    }

    pub fn has_active_offer(&self) -> bool {
        #[cfg(windows)]
        return self.running.values().any(|hosted| hosted.active);
        #[cfg(target_os = "macos")]
        self.running.values().any(|hosted| hosted.active && !hosted.attempt.is_cancelled())
    }
}

fn accept_candidate(
    grant: Grant,
    grants: Arc<DirectGrants>,
    request: reqwest::blocking::RequestBuilder,
) {
    use rcremote::{nat::UdpProbeRole, transport::TransportKind};
    let done = || grant.attempt.is_cancelled() || grant.claimed.load(Ordering::Acquire);
    // Give a normal LAN handshake the first opportunity to claim this grant.
    std::thread::sleep(Duration::from_millis(650));
    let token = grant.config.token.lock().unwrap().clone();
    let Some((socket, peer)) = super::punch::rendezvous(
        request,
        &grant.offer.id,
        &token,
        UdpProbeRole::Responder,
        done,
    ) else {
        return;
    };
    let Ok(listener) = quic::Listener::from_socket(socket) else {
        return;
    };
    let Some(incoming) = listener.accept(Duration::from_secs(3)) else {
        return;
    };
    if done() || incoming.remote_address() != peer {
        incoming.refuse();
        return;
    }
    if let Ok((transport, quic::Admission::Organization { id, proof })) =
        incoming.establish(TransportKind::Direct)
    {
        if !done() && id == grant.offer.id {
            let _ = grants.serve_direct(transport, &id, &proof);
        }
    }
}

fn serve(grant: Grant, transport: QuicTransport, path: &str) {
    let mut connected = false;
    let on_authenticated = |_: &rcremote::peer::PeerInfo| {
        connected = true;
        send(&grant.sender, &grant.offer.id, Phase::Active, None);
    };
    #[cfg(windows)]
    let _ = server::handle_client_with_offer(
        Box::new(transport),
        path,
        grant.config.clone(),
        Some(&grant.offer.id),
        on_authenticated,
    );
    #[cfg(target_os = "macos")]
    if let Err(error) = crate::macos_host::serve_organization(
        transport, &grant.config.token, &grant.attempt, &grant.config.quality, on_authenticated,
    ) {
        if !grant.attempt.is_cancelled() {
            rcremote::warn2!("[mac-host] organization {path} session ended: {error}");
        }
    }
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use rcremote::net::Conn;
    use rcremote::quic::Admission;
    use rcremote::transport::TransportKind;
    use std::net::Ipv4Addr;
    use std::sync::mpsc;

    #[test]
    fn direct_grant_authenticates_with_a_single_use_session_secret() {
        let listener = quic::Listener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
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
                initial_bitrate_kbps: None,
                registration_key: None,
            }],
            &sender,
            None,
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
            let accept = || {
                let (transport, admission) = listener
                    .accept(Duration::from_secs(3))
                    .unwrap()
                    .establish(TransportKind::Direct)
                    .unwrap();
                let Admission::Organization { id, proof } = admission else {
                    panic!("expected a grant")
                };
                (transport, id, proof)
            };
            // Production accepts the next handshake while the old capture is
            // shutting down. Keep the replay check independent of DXGI teardown.
            let (first, id, proof) = accept();
            std::thread::scope(|scope| {
                let active = scope.spawn(|| registry.serve_direct(first, &id, &proof));
                let (second, id, proof) = accept();
                let replay = registry.serve_direct(second, &id, &proof);
                assert_eq!(replay.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
                active.join().unwrap().unwrap();
            });
        });
        let attempt = ConnectAttempt::default();
        let transport =
            QuicTransport::connect_organization(address, &id, &token, &attempt).unwrap();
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
            QuicTransport::connect_organization(address, &id, &token, &attempt).unwrap();
        let mut conn = Conn::new(Box::new(transport)).unwrap();
        assert!(rcremote::session::authenticate_client(&mut conn, "test", &token, true).is_err());
        endpoint.join().unwrap();
    }
}
