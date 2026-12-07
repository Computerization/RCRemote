//! Shared labels and formatted session statistics for the desktop UI.

use crate::tr;
use rcremote::peer::PeerInfo;
use rcremote::proto::ALL_MONITORS;
use rcremote::transport::TransportKind;

pub const FRAME_RATES: &[u32] = &[24, 30, 45, 60, 90, 120, 144];
pub(crate) fn route_label(route: TransportKind) -> &'static str {
    match route {
        TransportKind::Direct => tr!("直连", "Direct"),
        TransportKind::Relay => tr!("中继", "Relay"),
        TransportKind::UdpPunch => tr!("打洞", "UDP hole punching"),
    }
}

pub(crate) fn preset_label(kbps: u32) -> String {
    if kbps == 0 {
        tr!("不限", "Unlimited").into()
    } else {
        rcremote::rate::preset_label(kbps)
    }
}

pub struct SessionStats<'a> {
    pub route: TransportKind,
    pub peer: Option<&'a PeerInfo>,
    pub size: (u32, u32),
    pub screen_size: (u32, u32),
    pub fps: u32,
    pub kbps: u32,
    pub rtt: Option<u32>,
    pub target_fps: u32,
    pub bitrate_cap: u32,
    pub allocated_bitrate_cap: Option<u32>,
    pub effective_bitrate_cap: Option<u32>,
    pub monitor: u8,
    pub monitors: usize,
    pub true_color: bool,
    pub view_only: bool,
    pub clipboard: bool,
}

impl SessionStats<'_> {
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let (w, h) = self.size;
        let resolution = if w == 0 || h == 0 {
            tr!("等待画面", "Awaiting video").into()
        } else {
            format!("{w} × {h}")
        };
        let bitrate = if self.kbps >= 1000 {
            format!("{:.1} Mbps", f64::from(self.kbps) / 1000.0)
        } else {
            format!("{} kbps", self.kbps)
        };
        let screen = if self.monitor == ALL_MONITORS {
            tr!("全部屏幕", "All displays").into()
        } else {
            let index = usize::from(self.monitor) + 1;
            let count = self.monitors.max(1);
            tr!(format!("屏幕 {index}/{count}"), format!("Display {index}/{count}"))
        };
        let color = if self.true_color {
            tr!("真彩", "True color")
        } else {
            tr!("标准色彩", "Standard color")
        };
        let operation = if self.view_only {
            tr!("仅观看", "View only")
        } else if self.clipboard {
            tr!("剪贴板同步", "Clipboard sync on")
        } else {
            tr!("剪贴板关闭", "Clipboard sync off")
        };
        let mut rows = vec![
            (tr!("线路", "Route"), route_label(self.route).into()),
            (tr!("接收分辨率", "Video resolution"), resolution),
            (tr!("接收帧率", "Video frame rate"), format!("{} FPS", self.fps)),
            (tr!("当前码率", "Live bitrate"), bitrate),
            (
                tr!("往返延迟", "Round-trip latency"),
                self.rtt
                    .map_or_else(|| "—".into(), |rtt| format!("{rtt} ms")),
            ),
            (
                tr!("目标帧率", "Target frame rate"),
                format!("{} FPS", self.target_fps),
            ),
            (tr!("画面", "Display"), format!("{screen} / {color}")),
            (tr!("操作", "Controls"), operation.into()),
        ];
        let (screen_w, screen_h) = self.screen_size;
        if screen_w > 0 && screen_h > 0 && self.screen_size != self.size {
            rows.insert(2, (tr!("远端屏幕", "Remote display"), format!("{screen_w} × {screen_h}")));
        }
        if self.route == TransportKind::Relay {
            rows.push((tr!("已选上限", "Selected limit"), preset_label(self.bitrate_cap)));
            if let Some(cap) = self.allocated_bitrate_cap.filter(|&cap| cap > 0) {
                rows.push((tr!("中继额度", "Relay allocation"), preset_label(cap)));
            }
            if let Some(cap) = self.effective_bitrate_cap {
                rows.push((tr!("生效上限", "Effective limit"), preset_label(cap)));
            }
        }
        if let Some(peer) = self.peer {
            rows.push((tr!("被控端", "Remote device"), crate::connection::peer_line("", peer, true)));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_allocated_and_effective_limits_only_on_relay_routes() {
        let mut stats = SessionStats {
            route: TransportKind::Direct,
            peer: None,
            size: (1920, 1080),
            screen_size: (1920, 1080),
            fps: 37,
            kbps: 9_000,
            rtt: Some(28),
            target_fps: 60,
            bitrate_cap: 20_000,
            allocated_bitrate_cap: Some(30_000),
            effective_bitrate_cap: Some(10_000),
            monitor: 0,
            monitors: 1,
            true_color: false,
            view_only: false,
            clipboard: true,
        };
        for route in [TransportKind::Direct, TransportKind::UdpPunch] {
            stats.route = route;
            let rows = stats.rows();
            assert!(rows.contains(&("目标帧率", "60 FPS".into())));
            assert!(!rows.iter().any(|(label, _)| matches!(*label, "已选上限" | "中继额度" | "生效上限")));
        }
        stats.route = TransportKind::Relay;
        let rows = stats.rows();
        assert!(rows.contains(&("已选上限", "20 Mbps".into())));
        assert!(rows.contains(&("中继额度", "30 Mbps".into())));
        assert!(rows.contains(&("生效上限", "10 Mbps".into())));
    }
}
