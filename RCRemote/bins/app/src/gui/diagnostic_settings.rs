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
        "诊断包含会话性能、编解码探测及错误、信息与调试日志记录。组织管理员可按设备查询日志模板、位置、诊断数值和次数。记录保留 7 天。开启拒绝后，本机停止上传。",
        "Diagnostics include session performance, codec probes and all log levels. Admins can view log templates, source locations, diagnostic numbers and counts by device. Your organization retains them for 7 days. Turn on this switch to stop uploads from this device.",
    )
}
