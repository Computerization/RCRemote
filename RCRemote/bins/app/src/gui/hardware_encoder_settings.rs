use crate::{
    hardware_video_capabilities::{self, EncoderDiscovery, HardwareEncoderCapabilities},
    tr,
};
use std::sync::{Once, OnceLock};

static START: Once = Once::new();
static RESULT: OnceLock<Option<HardwareEncoderCapabilities>> = OnceLock::new();

pub(super) fn title() -> &'static str {
    tr!("本机硬件编码能力", "Local Hardware Encoder Capabilities")
}

pub(super) fn details() -> String {
    START.call_once(|| {
        if std::thread::Builder::new()
            .name("hardware-encoder-probe".into())
            .spawn(|| {
                let _ = RESULT.set(Some(hardware_video_capabilities::probe()));
                super::wake();
            })
            .is_err()
        {
            let _ = RESULT.set(None);
        }
    });

    let status = match RESULT.get() {
        Some(Some(capabilities)) => format!(
            "HEVC  {}\nAV1  {}",
            describe(capabilities.hevc),
            describe(capabilities.av1),
        ),
        Some(None) => tr!(
            "无法启动硬件能力探测。",
            "Could not start hardware capability detection."
        )
        .into(),
        None => tr!(
            "正在检查 Windows Media Foundation…",
            "Checking Windows Media Foundation…"
        )
        .into(),
    };
    let note = tr!(
        "结果仅反映 Windows Media Foundation 的硬件编码器注册情况。RCRemote 的编码选项和串流能力由应用决定。",
        "This lists hardware encoders registered with Windows Media Foundation. RCRemote determines which codecs it can offer and stream.",
    );
    format!("{status}\n\n{note}")
}

fn describe(result: EncoderDiscovery) -> String {
    match result {
        EncoderDiscovery::Enumerated => tr!(
            "已发现注册的硬件编码器",
            "Registered hardware encoder found"
        )
        .into(),
        EncoderDiscovery::NotFound => tr!(
            "未发现注册的硬件编码器",
            "No registered hardware encoder found"
        )
        .into(),
        EncoderDiscovery::MediaFoundationUnavailable => {
            tr!("Media Foundation 不可用", "Media Foundation unavailable").into()
        }
        EncoderDiscovery::Failed { hresult } => tr!(
            format!("枚举失败（0x{:08X}）", hresult as u32),
            format!("Enumeration failed (0x{:08X})", hresult as u32),
        ),
    }
}
