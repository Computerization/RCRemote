//! GUI 被控服务：持有一次绑定的监听器，换码只更新鉴权令牌。

use crate::server::{self, ServerConfig};
use crate::ui::{AppState, HOST_KIND_IDLE, HOST_KIND_LISTEN};
use rcremote::conncode;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Arc, Mutex};

type SharedState = Arc<Mutex<AppState>>;

fn code(ip: Ipv4Addr, port: u16, token: &str) -> String {
    conncode::encode_compact(ip, port, token)
        .unwrap_or_else(|_| conncode::encode(&ip.to_string(), port, token))
}

fn mark_failed(state: &SharedState, error: &str) {
    let mut st = state.lock().unwrap();
    st.host_code.clear();
    st.host_kind = HOST_KIND_IDLE;
    st.host_status = format!("监听失败: {error}");
    drop(st);
    crate::ui::post_redraw();
}

pub fn start(state: SharedState, initial_token: String) {
    let listener =
        (9000..=9010).find_map(|port| TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).ok());
    let Some(listener) = listener else {
        mark_failed(&state, "无法绑定 9000–9010 端口");
        return;
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(error) => return mark_failed(&state, &error.to_string()),
    };
    let ip = rcremote::nat::local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
    let token = if initial_token.is_empty() {
        rcremote::crypto::gen_token()
    } else {
        initial_token
    };
    let cfg = Arc::new(ServerConfig {
        port,
        token: Arc::new(Mutex::new(token.clone())),
        ..Default::default()
    });
    {
        let mut st = state.lock().unwrap();
        st.host_code = code(ip, port, &token);
        st.host_status = format!("等待连接 · 端口 {port}");
        st.host_kind = HOST_KIND_LISTEN;
        st.host_session = Some((ip, port, cfg.token.clone()));
    }
    crate::ui::post_redraw();
    std::thread::spawn(move || {
        if let Err(e) = server::run_listener(cfg, listener) {
            rcremote::warn2!("被控服务退出: {e}");
            mark_failed(&state, &e);
        }
    });
}

pub fn regenerate(state: &SharedState) {
    let mut st = state.lock().unwrap();
    if st.host_kind != HOST_KIND_LISTEN {
        return;
    }
    if let Some((ip, port, current)) = &st.host_session {
        let mut current = current.lock().unwrap();
        let token = loop {
            let token = rcremote::crypto::gen_token();
            if token != *current {
                break token;
            }
        };
        let replacement = code(*ip, *port, &token);
        *current = token;
        drop(current);
        st.host_code = replacement;
        st.status = "已换新码；旧码不能建立新连接".into();
    }
    drop(st);
    crate::ui::post_redraw();
}
