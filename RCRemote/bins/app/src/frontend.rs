//! Shared labels and formatted session statistics for the desktop UI.

use crate::telemetry::HostTimings;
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
    pub host_timings: HostTimings,
    pub quic_read_us: Option<u64>,
    pub decode_us: Option<u64>,
    pub texture_prepare_us: Option<u64>,
    pub target_fps: u32,
    pub bitrate_cap: u32,
    pub allocated_bitrate_cap: Option<u32>,
    pub effective_bitrate_cap: Option<u32>,
    pub monitor: u8,
    pub monitors: usize,
    pub true_color: bool,
    pub codec: &'static str,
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
        let color = if self.codec == "h264_444" {
            "H.264 · 4:4:4"
        } else if self.codec == "avc444" {
            "AVC444v2 · 4:4:4"
        } else if self.codec == "av1" {
            "AV1 · 4:2:0"
        } else if self.codec == "hevc" {
            "HEVC · 4:2:0"
        } else if self.codec == "raw" {
            tr!("原始 BGRA", "Raw BGRA")
        } else if self.codec == "lossless" {
            tr!("无损 BGRA", "Lossless BGRA")
        } else if self.codec == "h264" {
            "H.264 · 4:2:0"
        } else if self.true_color {
            tr!("RGB 24 位", "24-bit RGB")
        } else {
            "RGB565"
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
                tr!("往返延迟（RTT）", "Round-trip latency (RTT)"),
                self.rtt
                    .map_or_else(|| "—".into(), |rtt| format!("{rtt} ms")),
            ),
        ];
        add_timing_row(
            &mut rows,
            tr!("被控端画面", "Host video"),
            &[
                (tr!("采集", "Capture"), self.host_timings.capture_us),
                (tr!("编码", "Encode"), self.host_timings.encode_us),
            ],
        );
        add_timing_row(
            &mut rows,
            tr!("被控端发送", "Host send"),
            &[
                (tr!("入队", "Enqueue"), self.host_timings.enqueue_us),
                (tr!("关键帧等待", "Keyframe wait"), self.host_timings.confirm_us),
            ],
        );
        add_timing_row(
            &mut rows,
            tr!("主控端处理", "Controller"),
            &[
                (tr!("QUIC 读取", "QUIC read"), self.quic_read_us),
                (tr!("解码", "Decode"), self.decode_us),
                (tr!("纹理准备", "Texture prep"), self.texture_prepare_us),
            ],
        );
        rows.extend([
            (
                tr!("目标帧率", "Target frame rate"),
                format!("{} FPS", self.target_fps),
            ),
            (tr!("画面", "Display"), format!("{screen} / {color}")),
            (tr!("操作", "Controls"), operation.into()),
        ]);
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

fn add_timing_row(
    rows: &mut Vec<(&'static str, String)>,
    label: &'static str,
    stages: &[(&str, Option<u64>)],
) {
    let values: Vec<_> = stages
        .iter()
        .filter_map(|&(stage, duration)| {
            duration.map(|us| format!("{stage} {}.{:03}", us / 1000, us % 1000))
        })
        .collect();
    if !values.is_empty() {
        rows.push((label, format!("{} ms", values.join(" · "))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stats() -> SessionStats<'static> {
        SessionStats {
            route: TransportKind::Direct,
            peer: None,
            size: (1920, 1080),
            screen_size: (1920, 1080),
            fps: 37,
            kbps: 9_000,
            rtt: Some(28),
            host_timings: HostTimings::default(),
            quic_read_us: None,
            decode_us: None,
            texture_prepare_us: None,
            target_fps: 60,
            bitrate_cap: 20_000,
            allocated_bitrate_cap: Some(30_000),
            effective_bitrate_cap: Some(10_000),
            monitor: 0,
            monitors: 1,
            true_color: false,
            codec: "desktop",
            view_only: false,
            clipboard: true,
        }
    }

    #[test]
    fn show_allocated_and_effective_limits_only_on_relay_routes() {
        let mut stats = sample_stats();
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

    #[test]
    fn timing_rows_show_measured_stages_and_keep_round_trip_separate() {
        let mut stats = sample_stats();
        assert!(!stats.rows().iter().any(|(label, _)| {
            matches!(*label, "被控端画面" | "被控端发送" | "主控端处理")
        }));
        stats.host_timings.encode_us = Some(2875);
        stats.host_timings.enqueue_us = Some(0);
        stats.decode_us = Some(9);
        stats.texture_prepare_us = Some(1520);
        let rows = stats.rows();
        assert!(rows.contains(&("往返延迟（RTT）", "28 ms".into())));
        assert!(rows.contains(&("被控端画面", "编码 2.875 ms".into())));
        assert!(rows.contains(&("被控端发送", "入队 0.000 ms".into())));
        assert!(rows.contains(&("主控端处理", "解码 0.009 · 纹理准备 1.520 ms".into())));
    }
}
