//! UDP transport. QUIC is end to end, including over a forwarding relay.

use crate::transport::{ConnectAttempt, Endpoint, Transport, TransportKind};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use std::future::Future;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use crate::udp_relay as relay;
pub mod video;

pub const VERSION: u16 = 2;
const ALPN: &[u8] = b"rcremote/2";
const SERVER_NAME: &str = "rcremote.invalid";
const STREAM_TIMEOUT: Duration = Duration::from_secs(8);
const INITIAL_VIDEO_STREAMS: u32 = 4;
// A 120 Hz sender can keep several independent updates in flight on a WAN.
// Receiver queue limits separately bound how much dependent video is decoded.
const VIDEO_STREAMS: u32 = 16;
const BULK_STREAM_TAG: &[u8; 8] = b"RCRBULK1";

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("rcr-quic")
            .build()
            .expect("QUIC runtime")
    })
}

pub(super) fn block<T>(future: impl Future<Output = T>) -> T {
    runtime().block_on(future)
}

fn error(kind: io::ErrorKind, reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(kind, reason.to_string())
}

async fn bounded<T, E: std::fmt::Display>(
    future: impl Future<Output = Result<T, E>>,
    timeout: Duration,
) -> io::Result<T> {
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
        .map_err(|reason| error(io::ErrorKind::ConnectionAborted, reason))
}

async fn cancelled(attempt: &ConnectAttempt) -> io::Error {
    while !attempt.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    io::ErrorKind::Interrupted.into()
}

fn client_socket(peer: SocketAddr) -> io::Result<UdpSocket> {
    UdpSocket::bind(if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
}

fn transport_config() -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config
        .max_idle_timeout(Some(Duration::from_secs(18).try_into().unwrap()))
        .keep_alive_interval(Some(Duration::from_secs(4)))
        .max_concurrent_bidi_streams(2u32.into())
        .max_concurrent_uni_streams(INITIAL_VIDEO_STREAMS.into())
        .datagram_receive_buffer_size(None);
    Arc::new(config)
}

fn server_config() -> io::Result<quinn::ServerConfig> {
    static CONFIG: OnceLock<quinn::ServerConfig> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    let certificate = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])
        .map_err(io::Error::other)?;
    let private_key = PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(vec![certificate.cert.der().clone()], private_key.into())
        .map_err(io::Error::other)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(tls).map_err(io::Error::other)?,
    ));
    config.transport = transport_config();
    Ok(CONFIG.get_or_init(|| config).clone())
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[derive(Debug)]
struct ConnectionCodeIdentity(Arc<rustls::crypto::CryptoProvider>);

// Verify possession of the ephemeral TLS key. The token or hub-grant proof
// authenticates the peer against this specific connection's TLS exporter.
// No application data is sent until that proof has succeeded.
impl ServerCertVerifier for ConnectionCodeIdentity {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("QUIC requires TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn client_config() -> io::Result<quinn::ClientConfig> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ConnectionCodeIdentity(provider())))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(tls).map_err(io::Error::other)?,
    ));
    config.transport_config(transport_config());
    Ok(config)
}

fn endpoint(socket: UdpSocket, server: bool) -> io::Result<quinn::Endpoint> {
    socket.set_nonblocking(true)?;
    let _guard = runtime().enter();
    let mut endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        if server { Some(server_config()?) } else { None },
        socket,
        Arc::new(quinn::TokioRuntime),
    )?;
    if !server {
        endpoint.set_default_client_config(client_config()?);
    }
    Ok(endpoint)
}

pub struct Listener(quinn::Endpoint);

impl Listener {
    pub fn bind(address: impl ToSocketAddrs) -> io::Result<Self> {
        Self::from_socket(UdpSocket::bind(address)?)
    }

    pub fn from_socket(socket: UdpSocket) -> io::Result<Self> {
        Ok(Self(endpoint(socket, true)?))
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    /// Close active sessions as well as the listener during a host handover.
    pub fn close(&self) {
        self.0.close(0u32.into(), b"host handover");
    }

    pub fn accept(&self, timeout: Duration) -> Option<Incoming> {
        block(async {
            tokio::time::timeout(timeout, async {
                while let Some(incoming) = self.0.accept().await {
                    // Verify return reachability before committing server state.
                    if !incoming.remote_address_validated() {
                        let _ = incoming.retry();
                        continue;
                    }
                    return Some(Incoming {
                        endpoint: self.0.clone(),
                        incoming,
                    });
                }
                None
            })
            .await
            .ok()
            .flatten()
        })
    }
}

pub struct Incoming {
    endpoint: quinn::Endpoint,
    incoming: quinn::Incoming,
}

impl Incoming {
    pub fn remote_address(&self) -> SocketAddr {
        self.incoming.remote_address()
    }

    pub(crate) fn establish_cancellable(
        self,
        kind: TransportKind,
        attempt: &ConnectAttempt,
    ) -> io::Result<(QuicTransport, Admission)> {
        block(async move {
            tokio::select! {
                outcome = self.establish_async(kind) => outcome,
                error = cancelled(attempt) => Err(error),
            }
        })
    }

    pub fn refuse(self) {
        self.incoming.refuse();
    }

    pub fn establish(self, kind: TransportKind) -> io::Result<(QuicTransport, Admission)> {
        block(self.establish_async(kind))
    }

    async fn establish_async(self, kind: TransportKind) -> io::Result<(QuicTransport, Admission)> {
        let connection = bounded(async { self.incoming.await }, STREAM_TIMEOUT).await?;
        let (tx, mut rx) = bounded(connection.accept_bi(), STREAM_TIMEOUT).await?;
        let mut tag = [0];
        bounded(rx.read_exact(&mut tag), STREAM_TIMEOUT).await?;
        let admission = match tag[0] {
            0 => Admission::Code,
            1 if kind == TransportKind::Direct => {
                let mut data = [0; 64];
                bounded(rx.read_exact(&mut data), STREAM_TIMEOUT).await?;
                let id = std::str::from_utf8(&data[..32])
                    .ok()
                    .filter(|id| crate::relay::valid_secret(id))
                    .ok_or(io::ErrorKind::InvalidData)?
                    .to_owned();
                Admission::Organization {
                    id,
                    proof: data[32..].try_into().unwrap(),
                }
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        Ok((
            QuicTransport::new(self.endpoint, connection, tx, rx, kind),
            admission,
        ))
    }
}

pub enum Admission {
    Code,
    Organization { id: String, proof: [u8; 32] },
}

pub struct QuicTransport {
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    tx: Arc<Mutex<quinn::SendStream>>,
    rx: Option<quinn::RecvStream>,
    read_timeout: Duration,
    kind: TransportKind,
    control_stream: bool,
    pub(crate) relay_lease: Option<Arc<relay::Lease>>,
}

impl QuicTransport {
    fn new(
        endpoint: quinn::Endpoint,
        connection: quinn::Connection,
        tx: quinn::SendStream,
        rx: quinn::RecvStream,
        kind: TransportKind,
    ) -> Self {
        let _ = tx.set_priority(20);
        Self {
            endpoint,
            connection,
            tx: Arc::new(Mutex::new(tx)),
            rx: Some(rx),
            read_timeout: STREAM_TIMEOUT,
            kind,
            control_stream: true,
            relay_lease: None,
        }
    }

    pub fn connect(address: &str, timeout: Duration, attempt: &ConnectAttempt) -> io::Result<Self> {
        let deadline = Instant::now() + timeout;
        let mut last = io::ErrorKind::AddrNotAvailable.into();
        for peer in address.to_socket_addrs()? {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || attempt.is_cancelled() {
                break;
            }
            let slice = remaining.min(Duration::from_millis(2_500));
            match Self::dial(
                client_socket(peer)?,
                peer,
                TransportKind::Direct,
                slice,
                attempt,
                |_| vec![0],
            ) {
                Ok(value) => return Ok(value),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    #[cfg(feature = "hub")]
    pub fn connect_organization(
        peer: SocketAddr,
        id: &str,
        token: &str,
        attempt: &ConnectAttempt,
    ) -> io::Result<Self> {
        Self::connect_organization_on(client_socket(peer)?, peer, id, token, attempt)
    }

    /// Retain the NAT mapping established by the authenticated UDP exchange.
    #[cfg(feature = "hub")]
    pub fn connect_organization_on(
        socket: UdpSocket,
        peer: SocketAddr,
        id: &str,
        token: &str,
        attempt: &ConnectAttempt,
    ) -> io::Result<Self> {
        if !crate::relay::valid_secret(id) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Self::dial(
            socket,
            peer,
            TransportKind::Direct,
            Duration::from_millis(900),
            attempt,
            |binding| {
                let nonce = binding[..16].try_into().unwrap();
                let mut admission = vec![1];
                admission.extend_from_slice(id.as_bytes());
                admission.extend_from_slice(&crate::hub::direct_proof(token, &nonce, id));
                admission
            },
        )
    }

    pub(crate) fn dial(
        socket: UdpSocket,
        peer: SocketAddr,
        kind: TransportKind,
        timeout: Duration,
        attempt: &ConnectAttempt,
        admission: impl FnOnce([u8; 32]) -> Vec<u8>,
    ) -> io::Result<Self> {
        let endpoint = endpoint(socket, false)?;
        block(async move {
            tokio::select! {
                result = async {
                    let connecting = endpoint.connect(peer, SERVER_NAME).map_err(io::Error::other)?;
                    let connection = bounded(connecting, timeout).await?;
                    attempt.attach_quic(&connection)?;
                    let (mut tx, rx) = bounded(connection.open_bi(), timeout).await?;
                    let data = admission(export(&connection)?);
                    bounded(tx.write_all(&data), timeout).await?;
                    Ok(Self::new(endpoint, connection, tx, rx, kind))
                } => result,
                error = cancelled(attempt) => Err(error),
            }
        })
    }

    pub fn bind_attempt(&self, attempt: &ConnectAttempt) -> io::Result<()> {
        attempt.attach_quic(&self.connection)
    }

    pub fn binding(&self) -> io::Result<[u8; 32]> {
        export(&self.connection)
    }
}

pub(crate) fn export(connection: &quinn::Connection) -> io::Result<[u8; 32]> {
    let mut value = [0; 32];
    connection
        .export_keying_material(&mut value, b"RCRemote session proof v2", b"")
        .map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(value)
}

impl Transport for QuicTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let reader = self.rx.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        let wake = self.control_stream.then(|| video::control_wake(&self.connection)).flatten();
        let timeout = wake.as_ref().and_then(|(_, deadline)| *deadline)
            .map_or(self.read_timeout, |at| self.read_timeout.min(at.saturating_duration_since(std::time::Instant::now())));
        let read = bounded(reader.read(buf), timeout);
        let received = match wake {
            Some((video, _)) => block(async {
                // A single Quinn read is cancel-safe. Keep ready control bytes
                // and stream closure ahead of the video wake.
                tokio::select! {
                    biased;
                    result = read => result,
                    _ = video.packet_or_recovery_ready() => Err(io::ErrorKind::WouldBlock.into()),
                }
            }),
            None => block(read),
        }?;
        Ok(received.unwrap_or(0))
    }
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let mut writer = self.tx.lock().unwrap();
        block(bounded(writer.write_all(buf), STREAM_TIMEOUT))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn finish_write(&mut self) {
        let mut writer = self.tx.lock().unwrap();
        if writer.finish().is_ok() {
            let grace = (self.connection.rtt() * 3)
                .clamp(Duration::from_millis(120), Duration::from_millis(500));
            let _ = block(bounded(writer.stopped(), grace));
        }
    }
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.read_timeout = timeout.unwrap_or(STREAM_TIMEOUT);
        Ok(())
    }
    fn peer(&self) -> Option<SocketAddr> {
        Some(self.connection.remote_address())
    }
    fn local(&self) -> Option<SocketAddr> {
        self.endpoint.local_addr().ok()
    }
    fn shutdown(&self) {
        self.connection.close(0u32.into(), b"closed");
    }
    fn kind(&self) -> TransportKind {
        self.kind
    }
    fn quic_connection(&self) -> Option<&quinn::Connection> {
        Some(&self.connection)
    }

    fn open_bulk_stream(&self, controller: bool) -> io::Result<Box<dyn Transport>> {
        let (tx, rx) = block(async {
            bounded(async {
                if controller {
                    let (mut tx, rx) = self.connection.open_bi().await.map_err(io::Error::other)?;
                    tx.write_all(BULK_STREAM_TAG).await.map_err(io::Error::other)?;
                    Ok::<_, io::Error>((tx, rx))
                } else {
                    let (tx, mut rx) = self.connection.accept_bi().await.map_err(io::Error::other)?;
                    let mut tag = [0; BULK_STREAM_TAG.len()];
                    rx.read_exact(&mut tag).await.map_err(io::Error::other)?;
                    if &tag != BULK_STREAM_TAG {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    Ok((tx, rx))
                }
            }, STREAM_TIMEOUT).await
        })?;
        let mut stream = Self::new(self.endpoint.clone(), self.connection.clone(), tx, rx, self.kind);
        stream.control_stream = false;
        let _ = stream.tx.lock().unwrap().set_priority(-10);
        Ok(Box::new(stream))
    }
    fn try_clone_write(&self) -> io::Result<Box<dyn Transport>> {
        Ok(Box::new(Self {
            endpoint: self.endpoint.clone(),
            connection: self.connection.clone(),
            tx: self.tx.clone(),
            rx: None,
            read_timeout: STREAM_TIMEOUT,
            kind: self.kind,
            control_stream: self.control_stream,
            relay_lease: self.relay_lease.clone(),
        }))
    }
}

pub fn connect_endpoint(
    endpoint: &Endpoint,
    timeout: Duration,
    attempt: &ConnectAttempt,
) -> Result<Box<dyn Transport>, String> {
    let transport = match endpoint {
        Endpoint::Direct(address) => {
            QuicTransport::connect(address, timeout, attempt).map_err(|error| error.to_string())?
        }
        Endpoint::PrivateRelay { addr, room } | Endpoint::Relay { addr, room } => {
            relay::connect(addr, room, None, false, attempt, timeout, |_| {})?
        }
    };
    Ok(Box::new(transport))
}
