use crate::tr;

pub(super) fn label() -> &'static str {
    tr!("拒绝上传性能诊断", "Decline Diagnostic Uploads")
}

pub(super) fn status() -> &'static str {
    match (
        crate::telemetry::enabled_by_org(),
        crate::telemetry::opted_out(),
    ) {
        (true, false) => tr!("组织已启用，本机允许上传", "Org enabled, uploads allowed"),
        (true, true) => tr!("组织已启用，本机拒绝上传", "Org enabled, uploads blocked"),
        (false, false) => tr!("组织未启用，暂不上传", "Org disabled, uploads inactive"),
        (false, true) => tr!("组织未启用，本机拒绝上传", "Org disabled, uploads blocked"),
    }
}

pub(super) fn help() -> &'static str {
    tr!(
        "开启此开关后，本机停止上传诊断。诊断包含会话性能、编解码探测及所有级别的日志。组织管理员可按设备查看日志模板、来源位置、诊断数值和次数。记录保留 7 天。",
        "Turn on this switch to stop diagnostic uploads from this device. Diagnostics include session performance, codec probes, and logs at every level. Organization admins can view log templates, source locations, diagnostic values, and counts by device. Records are kept for 7 days.",
    )
}
