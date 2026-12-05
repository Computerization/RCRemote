//! 界面动作：把"用户点了一下"翻译成网络动作
//!
//! 单独成模块是为了让 ui.rs 只管绘制，网络细节集中在这里。

use crate::client::{self, NetEvent};
use crate::ui::AppState;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

/// 中继或手工地址需要在地址后明确提供令牌；两者分开传给网络层。
fn parse_target(input: &str) -> Result<(String, String), String> {
    let raw = input.trim();
    if raw.starts_with("relay://") || raw.starts_with("auto://") {
        let mut words = raw.split_whitespace();
        let addr = words.next().unwrap();
        let token = words.next().ok_or("在中继地址后输入空格和连接令牌")?;
        if words.next().is_some() {
            return Err("连接令牌不能含空格".into());
        }
        client::build_endpoints(addr)?;
        return Ok((addr.into(), token.into()));
    }
    if let Some((addr, token)) = raw.split_once(char::is_whitespace) {
        let dst = rcremote::conncode::decode(addr)?;
        let token = token.trim();
        if !dst.plain_addr || token.is_empty() || token.contains(char::is_whitespace) {
            return Err("请输入连接码，或输入 地址:端口 令牌".into());
        }
        return Ok((format!("{}:{}", dst.host, dst.port), token.into()));
    }
    let info = rcremote::conncode::decode(raw)?;
    if info.plain_addr {
        return Err("仅输入地址不能鉴权；请在地址后加空格和令牌".into());
    }
    let addr = if info.host.is_empty() {
        "127.0.0.1:9000".into()
    } else {
        format!("{}:{}", info.host, info.port)
    };
    Ok((addr, info.token))
}

pub fn connect_with(raw: &str, ev_tx: Sender<NetEvent>, state: Arc<Mutex<AppState>>) {
    if raw.trim().is_empty() {
        return;
    }
    match parse_target(raw) {
        Ok((addr, token)) => launch(addr, token, ev_tx, state),
        Err(e) => {
            let mut st = state.lock().unwrap();
            st.status = format!("连接码无效: {e}");
            st.error = Some(format!("连接码无效: {e}"));
            st.error_until = std::time::Instant::now() + std::time::Duration::from_secs(6);
            drop(st);
            crate::ui::post_redraw();
        }
    }
}

fn launch(addr: String, token: String, ev_tx: Sender<NetEvent>, state: Arc<Mutex<AppState>>) {
    {
        let mut st = state.lock().unwrap();
        st.status = format!("正在连接 {addr}");
    }
    crate::ui::post_redraw();

    match client::start(addr, token, true, ev_tx) {
        Ok(h) => {
            let mut st = state.lock().unwrap();
            st.handle = Some(h);
            st.error = None;
            drop(st);
        }
        Err(e) => {
            let mut st = state.lock().unwrap();
            st.status = format!("连接失败: {e}");
            st.error = Some(format!("连接失败: {e}"));
            st.error_until = std::time::Instant::now() + std::time::Duration::from_secs(6);
            drop(st);
        }
    }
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
