use crate::tr;

pub(super) fn label() -> &'static str {
    tr!("拒绝上传性能诊断", "Decline Diagnostic Uploads")
}

pub(super) fn status() -> &'static str {
    match (crate::telemetry::enabled_by_org(), crate::telemetry::opted_out()) {
        (true, false) => tr!("组织已启用 · 允许上传", "Org on · Uploads allowed"),
        (true, true) => tr!("组织已启用 · 本机已拒绝", "Org on · Uploads blocked"),
        (false, false) => tr!("组织未启用 · 暂停上传", "Org off · Uploads inactive"),
        (false, true) => tr!("组织未启用 · 本机已拒绝", "Org off · Uploads blocked"),
    }
}

pub(super) fn help() -> &'static str {
    tr!(
        "上传字段包括会话标识、平台、应用版本、连接角色与路径、编解码器、目标与实际帧率、往返延迟、码率和丢帧数。诊断不含用户内容，组织保留 7 天。开启拒绝后，本机停止上传，组织设置保持独立。",
        "Uploads include a session ID, platform, app version, connection role and route, codec, target and actual frame rates, round-trip latency, bitrate, and dropped frames. Diagnostics contain no user content. Your organization retains them for 7 days. Turning on this switch stops uploads from this device.",
    )
}
