//! 界面动作：把"用户点了一下"翻译成网络动作
//!
//! 单独成模块是为了让 ui.rs 只管绘制，网络细节集中在这里。

use crate::client;
use crate::ui::AppState;
use std::sync::{Arc, Mutex};

pub(crate) use client::parse_target;

pub fn connect_with(raw: &str, state: Arc<Mutex<AppState>>) {
    if raw.trim().is_empty() {
        return;
    }
    let mut st = state.lock().unwrap();
    if st.handle.is_some() {
        return;
    }
    match parse_target(raw) {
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
    use super::parse_target;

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
