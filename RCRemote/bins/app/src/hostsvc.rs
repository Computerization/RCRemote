//! GUI 被控服务：持有一次绑定的监听器，换码只更新鉴权令牌。

use crate::server::{self, ServerConfig};
use crate::{dpapi, paths};
use rcremote::conncode;
use rcremote::proto::{Reader, Writer};
use std::net::{Ipv4Addr, SocketAddrV4};
use rcremote::quic::Listener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

type SharedState = Arc<Mutex<HostState>>;
const PORTS: std::ops::RangeInclusive<u16> = 9000..=9010;

pub struct HostState {
    pub host_code: String,
    pub host_status: String,
    pub host_notice: Option<&'static str>,
    pub controllers: Arc<server::ActiveControllers>,
    pub organization_grants: Arc<crate::hub::DirectGrants>,
    pub public_status: PublicStatus,
    pub public_route: Option<PublicRoute>,
    session: Option<(Ipv4Addr, u16, Arc<Mutex<String>>)>,
}

impl HostState {
    pub fn address(&self) -> Option<SocketAddrV4> {
        self.session.as_ref().map(|(ip, port, _)| SocketAddrV4::new(*ip, *port))
    }
}

impl Default for HostState {
    fn default() -> Self {
        Self {
            host_code: String::new(),
            host_status: "正在启动被控服务".into(),
            host_notice: None,
            controllers: Arc::default(),
            organization_grants: Arc::default(),
            public_status: PublicStatus::default(),
            public_route: None,
            session: None,
        }
    }
}

fn access_path() -> PathBuf {
    paths::data_root().join("lan-access.dpapi")
}

fn load_access() -> Result<Option<(u16, String)>, String> {
    let encrypted = match std::fs::read(access_path()) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let clear = dpapi::protected(&encrypted, false)?;
    let mut reader = Reader::new(&clear);
    let port = reader.u16()?;
    let token = reader.str()?;
    if !PORTS.contains(&port) || token.is_empty() || reader.remaining() != 0 {
        return Err("本机连接码记录格式有误".into());
    }
    Ok(Some((port, token)))
}

fn save_access(port: u16, token: &str) -> Result<(), String> {
    let mut writer = Writer::new();
    writer.u16(port).str(token);
    dpapi::save_protected(&access_path(), &writer.finish())
}

fn code(ip: Ipv4Addr, port: u16, token: &str) -> String {
    conncode::encode_compact(ip, port, token)
        .unwrap_or_else(|_| conncode::encode(&ip.to_string(), port, token))
}

fn mark_failed(state: &SharedState, error: &str) {
    let mut st = state.lock().unwrap();
    st.host_code.clear();
    st.session = None;
    st.host_status = format!("监听失败: {error}");
    st.host_notice = None;
    drop(st);
    crate::gui::wake();
}

pub fn start(state: SharedState, initial_token: String) {
    let (saved, mut notice) = match load_access() {
        Ok(saved) => (saved, None),
        Err(error) => {
            rcremote::warn2!("[host] read_access_failed error={error}");
            (None, Some("本机连接码无法读取，本次使用临时码"))
        }
    };
    let preferred = saved.as_ref().map(|(port, _)| *port);
    // The SYSTEM pre-login host may still be releasing this exact socket while
    // the user process starts. Preserve the published code across that handoff.
    let listener = preferred.and_then(|port| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        loop {
            if let Ok(listener) = Listener::bind((Ipv4Addr::UNSPECIFIED, port)) {
                break Some(listener);
            }
            if std::time::Instant::now() >= deadline { break None; }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }).or_else(|| PORTS.filter(|port| Some(*port) != preferred)
        .find_map(|port| Listener::bind((Ipv4Addr::UNSPECIFIED, port)).ok()));
    let Some(listener) = listener else {
        mark_failed(&state, "无法绑定 UDP 9000–9010 端口");
        return;
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(error) => return mark_failed(&state, &error.to_string()),
    };
    let ip = rcremote::nat::local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
    let token = if initial_token.is_empty() {
        let token = saved
            .map(|(_, token)| token)
            .unwrap_or_else(rcremote::crypto::gen_token);
        if notice.is_none() && preferred != Some(port) {
            if let Err(error) = save_access(port, &token) {
                rcremote::warn2!("[host] save_access_failed error={error}");
                notice = Some("本机连接码无法保存");
            }
        }
        token
    } else {
        initial_token
    };
    let (controllers, organization_grants) = {
        let state = state.lock().unwrap();
        (state.controllers.clone(), state.organization_grants.clone())
    };
    let cfg = Arc::new(ServerConfig {
        port,
        token: Arc::new(Mutex::new(token.clone())),
        controllers: Some(controllers),
        organization_grants: Some(organization_grants),
        ..Default::default()
    });
    {
        let mut st = state.lock().unwrap();
        st.host_code = code(ip, port, &token);
        st.host_status = format!("等待连接 · 端口 {port}");
        st.host_notice = notice;
        st.session = Some((ip, port, cfg.token.clone()));
    }
    publish_prelogin_access(port, &token);
    crate::gui::wake();
    std::thread::spawn(move || {
        if let Err(e) = server::run_listener(cfg, listener) {
            rcremote::warn2!("被控服务退出: {e}");
            mark_failed(&state, &e);
        }
    });
}

pub fn regenerate(state: &SharedState) {
    let mut st = state.lock().unwrap();
    let Some((ip, port, current)) = st.session.clone() else {
        drop(st);
        crate::gui::wake();
        return;
    };
    let token = {
        let mut current = current.lock().unwrap();
        let token = loop {
            let token = rcremote::crypto::gen_token();
            if token != *current {
                break token;
            }
        };
        if crate::secure_desktop::enrolled_here() {
            if let Err(error) = crate::prelogin::withdraw_access() {
                rcremote::warn2!("[host] prelogin_withdraw_failed error={error}");
                drop(current);
                st.host_notice = Some("无法撤销登录前旧码，已保留原连接码");
                return;
            }
        }
        if let Err(error) = save_access(port, &token) {
            rcremote::warn2!("[host] renew_access_failed error={error}");
            drop(current);
            st.host_notice = Some("无法保存新码，已保留原连接码");
            return;
        }
        *current = token.clone();
        token
    };
    let replacement = code(ip, port, &token);
    st.host_code = replacement;
    if let Some(route) = &mut st.public_route {
        route.code = code(route.address, route.external_port, &token);
    }
    st.host_notice = Some("已换新码，旧码已失效");
    drop(st);
    publish_prelogin_access(port, &token);
    crate::gui::wake();
}

/// Hand the LAN connection code to the pre-login host so the same code works
/// before sign-in. Only meaningful for a machine installation with the
/// secure-desktop service; silently ignored otherwise.
fn publish_prelogin_access(port: u16, token: &str) {
    if !crate::secure_desktop::enrolled_here() {
        return;
    }
    match crate::device::seed().and_then(|seed| crate::prelogin::publish_access(port, token, seed.as_slice())) {
        Ok(()) => rcremote::info!("[host] prelogin_access_published port={port}"),
        Err(error) => rcremote::warn2!("[host] prelogin_access_failed error={error}"),
    }
}

pub use crate::gui::state::PublicStatus;

/// What the router told us after mapping the listening port.
pub struct PublicRoute {
    /// The public address a controller should connect to.
    pub address: std::net::Ipv4Addr,
    /// The external port the router opened, which may differ from ours.
    pub external_port: u16,
    /// The connection code for the public address.
    pub code: String,
    /// Where the mapping came from, so it can be withdrawn later.
    device: Option<rcremote::nat::IgdDevice>,
}

/// Opens the listening port on the router with UPnP and builds a connection
/// code for the public address. Runs off the UI thread: discovery can take a
/// few seconds.
pub fn open_public_route(state: SharedState) {
    let session = {
        let mut st = state.lock().unwrap();
        if st.session.is_none() {
            st.host_notice = Some("本机尚未开始监听");
            None
        } else {
            st.session.as_ref().map(|(_, port, token)| (*port, token.clone()))
        }
    };
    let Some((port, token)) = session else {
        crate::gui::wake();
        return;
    };
    {
        let mut st = state.lock().unwrap();
        st.public_route = None;
        st.public_status = PublicStatus::Working;
    }
    crate::gui::wake();

    std::thread::spawn(move || {
        let outcome = rcremote::nat::try_upnp_map(port, "UDP");
        let mut st = state.lock().unwrap();
        match outcome {
            Ok((address, device)) => {
                let external_port = port;
                st.public_route = Some(PublicRoute {
                    address,
                    external_port,
                    code: code(address, external_port, &token.lock().unwrap()),
                    device: Some(device),
                });
                st.public_status = PublicStatus::Open;
            }
            Err(error) => {
                // A gateway without UPnP is the normal case, not a failure of
                // the app: say what to do instead.
                rcremote::warn2!("[host] upnp_map_failed error={error}");
                st.public_status = PublicStatus::Unavailable(error);
            }
        }
        drop(st);
        crate::gui::wake();
    });
}

/// Withdraws the mapping the router opened, if there is one.
pub fn close_public_route(state: &SharedState) {
    let route = state.lock().unwrap().public_route.take();
    if let Some(route) = route {
        if let Some(device) = route.device {
            std::thread::spawn(move || {
                if let Err(error) =
                    rcremote::nat::delete_port_mapping(&device, route.external_port, "UDP")
                {
                    rcremote::warn2!("[host] upnp_unmap_failed error={error}");
                }
            });
        }
    }
    state.lock().unwrap().public_status = PublicStatus::Closed;
    crate::gui::wake();
}

