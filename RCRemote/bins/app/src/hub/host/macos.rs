use super::DirectGrants;
use crate::macos_host::SessionQuality;
use rcremote::hub::{HostOffer, Path};
use rcremote::quic::{self, Admission};
use rcremote::transport::{ConnectAttempt, TransportKind};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::Duration;

#[derive(Clone, Default)]
pub struct PlatformHost {
    pub(super) grants: Arc<DirectGrants>,
    consent: Arc<Mutex<Consent>>,
}

#[derive(Default)]
struct Consent {
    enabled: bool,
    attempts: Vec<Weak<ConnectAttempt>>,
}

impl PlatformHost {
    pub(crate) fn set_enabled(&self, enabled: bool) {
        let mut consent = self.consent.lock().unwrap();
        consent.enabled = enabled;
        if !enabled {
            for attempt in consent
                .attempts
                .drain(..)
                .filter_map(|attempt| attempt.upgrade())
            {
                attempt.cancel();
            }
        }
    }

    pub(in crate::hub) fn enabled(&self) -> bool {
        self.consent.lock().unwrap().enabled
    }

    pub(super) fn track(&self, attempt: &Arc<ConnectAttempt>) -> bool {
        let mut consent = self.consent.lock().unwrap();
        if !consent.enabled {
            return false;
        }
        consent
            .attempts
            .retain(|previous| previous.strong_count() != 0);
        consent.attempts.push(Arc::downgrade(attempt));
        true
    }
}

pub(super) struct Session {
    pub(super) token: Mutex<String>,
    pub(super) quality: SessionQuality,
}

impl Session {
    pub(super) fn new(token: String, offer: &HostOffer) -> Self {
        let limit = matches!(offer.path, Path::Relay { .. }).then_some(offer.bitrate_kbps);
        Self {
            token: Mutex::new(token),
            quality: SessionQuality {
                initial_kbps: limit
                    .map_or(0, |cap| offer.initial_bitrate_kbps.unwrap_or(cap).min(cap)),
                max_kbps: limit,
                policy: offer
                    .media_policy
                    .clone()
                    .filter(|p| p.validate().is_ok())
                    .unwrap_or_default(),
            },
        }
    }
}

pub(super) struct Listener {
    port: u16,
    stop: Arc<ConnectAttempt>,
}

impl Listener {
    pub(super) fn start(grants: Arc<DirectGrants>) -> io::Result<Self> {
        Self::bind(Ipv4Addr::UNSPECIFIED, grants)
    }

    fn bind(address: Ipv4Addr, grants: Arc<DirectGrants>) -> io::Result<Self> {
        let listener = quic::Listener::bind((address, 0))?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(ConnectAttempt::default());
        let stopped = Arc::clone(&stop);
        thread::Builder::new()
            .name("rcr-mac-organization-lan".into())
            .spawn(move || {
                // Bound the number of incomplete handshakes and active workers.
                let slots = Arc::new(());
                while !stopped.is_cancelled() {
                    let Some(incoming) = listener.accept(Duration::from_millis(150)) else {
                        continue;
                    };
                    if stopped.is_cancelled() || Arc::strong_count(&slots) > 8 {
                        incoming.refuse();
                        continue;
                    }
                    let grants = Arc::clone(&grants);
                    let stopped = Arc::clone(&stopped);
                    let slot = Arc::clone(&slots);
                    thread::spawn(move || {
                        let _slot = slot;
                        let Ok((transport, admission)) = incoming.establish(TransportKind::Direct)
                        else {
                            return;
                        };
                        if stopped.is_cancelled() {
                            return;
                        }
                        match admission {
                            Admission::Organization { id, proof } => {
                                let _ = grants.serve_direct(transport, &id, &proof);
                            }
                            Admission::Code => {
                                // The same preview path is used by legacy direct checks.
                                // No standalone connection code exists on this listener.
                                crate::macos_host::answer_organization_probe(transport);
                            }
                        }
                    });
                }
            })?;
        Ok(Self { port, stop })
    }

    pub(super) fn addresses(&self) -> Vec<SocketAddrV4> {
        rcremote::nat::local_ipv4_all()
            .into_iter()
            .take(4)
            .map(|address| SocketAddrV4::new(address, self.port))
            .collect()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Command, Hosting};
    use super::*;
    use crate::client::{self, NetEvent};
    use rcremote::hub::{Phase, RelayNode, Report, SessionKey};
    use rcremote::net::Conn;
    use rcremote::session::{self, DeviceKey};
    use std::sync::mpsc;
    use std::time::Instant;

    const WAIT: Duration = Duration::from_secs(8);

    #[test]
    fn consent_cancels_live_grants_and_is_off_by_default() {
        let host = PlatformHost::default();
        let earlier = Arc::new(ConnectAttempt::default());
        assert!(!host.track(&earlier));
        host.set_enabled(true);
        assert!(host.track(&earlier));
        host.set_enabled(false);
        assert!(earlier.is_cancelled());
        host.set_enabled(true);
        let next = Arc::new(ConnectAttempt::default());
        assert!(host.track(&next));
        assert!(!next.is_cancelled());
        assert!(earlier.is_cancelled());
    }

    #[test]
    fn organization_listener_answers_previews_and_rejects_unissued_grants() {
        let listener = Listener::bind(Ipv4Addr::LOCALHOST, Arc::default()).unwrap();
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.port);
        assert!(crate::connection::direct_reachable(
            address,
            &ConnectAttempt::default()
        ));

        let attempt = ConnectAttempt::default();
        let id = rcremote::relay::random_secret();
        let token = rcremote::relay::random_secret();
        let transport =
            quic::QuicTransport::connect_organization(address.into(), &id, &token, &attempt)
                .unwrap();
        let mut conn = Conn::new(Box::new(transport)).unwrap();
        assert!(session::authenticate_client(&mut conn, "unissued offer", &token, true).is_err());
    }

    #[test]
    #[ignore = "requires an unlocked Mac with Screen Recording and Accessibility permissions"]
    fn organization_routes_share_the_real_screen_and_stop_on_opt_out() {
        let root_key = rcremote::relay::random_secret();
        let relay = quic::relay::Service::loopback(root_key.clone()).unwrap();
        let (room, registration_key) = rcremote::relay::reserve_room(&root_key, 32_000);
        let platform = PlatformHost::default();
        let listener = Listener::bind(Ipv4Addr::LOCALHOST, platform.grants.clone()).unwrap();
        let paths = [
            (
                Path::Direct {
                    addresses: vec![SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.port)],
                },
                None,
            ),
            (
                Path::Relay {
                    relay: RelayNode {
                        id: "loopback".into(),
                        address: format!("127.0.0.1:{}", relay.port()),
                        region: String::new(),
                        country: String::new(),
                        city: String::new(),
                        display: Default::default(),
                    },
                    room,
                },
                Some(registration_key),
            ),
        ];
        let key = DeviceKey::from_seed(&[42; 32]).unwrap();
        for (path, registration_key) in paths {
            platform.set_enabled(true);
            let mut hosting = Hosting::new(platform.clone());
            let (send, reports) = mpsc::channel();
            let keys = SessionKey::new();
            let id = rcremote::relay::random_secret();
            hosting.reconcile(
                vec![HostOffer {
                    id: id.clone(),
                    path: path.clone(),
                    peer_key: keys.public_key(),
                    bitrate_kbps: 24_000,
                    initial_bitrate_kbps: None,
                    registration_key,
                    media_policy: None,
                }],
                &send,
                None,
            );
            let Command::HostReport(Report {
                phase: Phase::Ready,
                public_key: Some(peer),
                ..
            }) = reports.recv_timeout(WAIT).unwrap()
            else {
                panic!("organization offer did not become ready");
            };
            let token = keys.derive(peer, &id).unwrap();
            let attempt = ConnectAttempt::default();
            let (transport, route) = match path {
                Path::Direct { addresses } => (
                    quic::QuicTransport::connect_organization(
                        addresses[0].into(),
                        &id,
                        &token,
                        &attempt,
                    )
                    .unwrap(),
                    "LAN",
                ),
                Path::Relay { relay, room } => (
                    quic::relay::connect(
                        &relay.address,
                        &room,
                        None,
                        false,
                        &attempt,
                        WAIT,
                        |_| {},
                    )
                    .unwrap(),
                    "relay",
                ),
            };
            let mut conn = Conn::new(Box::new(transport)).unwrap();
            // Use a separate installation key, then run the normal controller's
            // control, video and bulk receivers against the real Mac host.
            let (version, identity) = session::authenticate_client_with_identity(
                &mut conn,
                "organization controller test",
                &token,
                true,
                || Ok(&key),
                |id| Ok(id),
            )
            .unwrap();
            assert_eq!(identity, Some(crate::device::key().unwrap().public_key()));
            let (send_event, events) = mpsc::channel();
            let controller = client::start_authenticated_for_test(conn, version, send_event);

            let Command::HostReport(report) = reports.recv_timeout(WAIT).unwrap() else {
                panic!("missing host session report");
            };
            assert!(report.phase == Phase::Active);
            hosting.report(&report);
            assert!(hosting.is_controlled());
            let deadline = Instant::now() + WAIT;
            let mut first_frame = None;
            let mut recovered = false;
            let mut heartbeats = 0;
            while !recovered || heartbeats < 3 {
                let event = events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| panic!("{route} controller timed out: {error}"));
                match event {
                    NetEvent::Frame(latest) => {
                        let Some(frame) = latest.lock().unwrap().take() else { continue };
                        assert!(frame.width > 0 && frame.height > 0 && !frame.data.is_empty());
                        if let Some((epoch, id)) = first_frame {
                            assert_eq!(frame.epoch, epoch, "{route} viewport changed during recovery");
                            recovered |= frame.frame_id > id && frame.tiles.is_empty();
                        } else {
                            first_frame = Some((frame.epoch, frame.frame_id));
                            controller.request_keyframe();
                        }
                    }
                    NetEvent::Stat { rtt: Some(_), .. } => heartbeats += 1,
                    NetEvent::Disconnected(reason) => {
                        panic!("{route} controller disconnected: {reason}");
                    }
                    _ => {}
                }
            }

            platform.set_enabled(false);
            let Command::HostReport(report) = reports.recv_timeout(WAIT).unwrap() else {
                panic!("opt-out did not end the host session");
            };
            assert!(report.phase == Phase::Finished);
            hosting.report(&report);
            assert!(!hosting.is_controlled());
            assert!(hosting.addresses(false).is_empty());
            let deadline = Instant::now() + WAIT;
            while !matches!(
                events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("controller remained connected after opt-out"),
                NetEvent::Disconnected(_)
            ) {}
            eprintln!("Mac organization {route}: decoded screen, in-session recovery, sustained heartbeat and opt-out passed");
        }
    }
}
