//! 界面动作：把"用户点了一下"翻译成网络动作
//!
//! 单独成模块是为了让 ui.rs 只管绘制，网络细节集中在这里。

use crate::client;
use crate::ui::AppState;
use std::net::SocketAddrV4;
use std::sync::{Arc, Mutex};

pub(crate) use client::parse_target;

fn is_local_target(
    addr: &str,
    lan: Option<SocketAddrV4>,
    public: Option<SocketAddrV4>,
    relay_target: Option<&str>,
) -> bool {
    // A relay node can serve many devices. Match the room as well as the node.
    if addr.starts_with("rcr-relay://") {
        return relay_target == Some(addr);
    }
    let direct = addr
        .strip_prefix("auto://")
        .and_then(|route| route.rsplit_once('/'))
        .map_or(addr, |(_, direct)| direct);
    let Ok(target) = direct.parse::<SocketAddrV4>() else {
        return lan.is_some_and(|local| {
            direct.eq_ignore_ascii_case(&format!("localhost:{}", local.port()))
        });
    };
    public == Some(target)
        || lan.is_some_and(|local| {
            local.port() == target.port()
                && (local.ip() == target.ip() || target.ip().is_loopback())
        })
}

pub fn connect_with(raw: &str, state: Arc<Mutex<AppState>>) {
    if raw.trim().is_empty() {
        return;
    }
    let mut st = state.lock().unwrap();
    if st.handle.is_some() {
        return;
    }
    let lan = st
        .host_session
        .as_ref()
        .map(|(ip, port, _)| SocketAddrV4::new(*ip, *port));
    let public = st
        .public_route
        .as_ref()
        .map(|route| SocketAddrV4::new(route.address, route.external_port));
    let relay_target = st.relay.registration.as_ref().map(|host| host.target());
    match parse_target(raw) {
        Ok((addr, _)) if is_local_target(&addr, lan, public, relay_target) => {
            st.status = "不能连接本机，请输入其他设备的连接码".into();
        }
        Ok((addr, token)) => {
            let (events, receiver) = std::sync::mpsc::channel();
            st.status = "正在连接".into();
            st.events = Some(receiver);
            st.handle = Some(client::start(addr, token, true, events));
        }
        Err(error) => st.status = error,
    }
    drop(st);
    crate::ui::post_redraw();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::conncode;

    #[test]
    fn own_code_is_rejected_before_starting_the_client() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let ip = "192.0.2.10".parse().unwrap();
        let token = "ABCD-EFGH-JKLM";
        let code = conncode::encode_compact(ip, 9000, token).unwrap();
        state.lock().unwrap().host_session = Some((ip, 9000, Arc::new(Mutex::new(token.into()))));
        for input in [
            code.clone(),
            code.to_lowercase().replace('-', ""),
            conncode::encode("192.0.2.10", 9000, token),
            format!("127.0.0.1:9000 {token}"),
            format!("auto://example.org:9100/ROOM/192.0.2.10:9000 {token}"),
        ] {
            connect_with(&input, state.clone());
            let st = state.lock().unwrap();
            assert!(st.status.contains("不能连接本机"));
            assert!(st.handle.is_none() && st.events.is_none());
        }
    }

    #[test]
    fn matches_only_the_local_public_port_or_relay_room() {
        let public = Some("203.0.113.1:9001".parse().unwrap());
        let lan = Some("192.0.2.10:9000".parse().unwrap());
        let relay = Some("rcr-relay://example.org:9100/room1");
        let local = |addr| is_local_target(addr, lan, public, relay);
        assert!(local("localhost:9000"));
        assert!(!local("192.0.2.11:9000"));
        assert!(!local("192.0.2.10:9001"));
        assert!(local("203.0.113.1:9001"));
        assert!(!local("203.0.113.1:9002"));
        assert!(!local("203.0.113.2:9001"));
        assert!(local("rcr-relay://example.org:9100/room1"));
        assert!(!local("rcr-relay://example.org:9100/room2"));
    }

    #[test]
    fn inputs_require_a_token_and_keep_it_out_of_the_address() {
        for addr in [
            "relay://localhost:9100/ROOM",
            "auto://localhost:9100/ROOM/127.0.0.1:9000",
            "127.0.0.1:9000",
        ] {
            assert!(parse_target(addr).is_err());
            let (endpoint, token) = parse_target(&format!("{addr} ABCD-EFGH-JKLM")).unwrap();
            assert_eq!(endpoint, addr);
            assert_eq!(token, "ABCD-EFGH-JKLM");
        }
        assert!(parse_target("relay://localhost:9100 TOKEN").is_err());
        assert!(parse_target("auto://localhost:9100//127.0.0.1:9000 TOKEN").is_err());
    }
}
