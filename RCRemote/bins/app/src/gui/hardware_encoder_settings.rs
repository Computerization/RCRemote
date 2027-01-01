use crate::{
    hardware_video_capabilities::{
        self, EncoderDiscovery, HardwareEncoderCapabilities, HardwareEncoderVerification, RoundTrip,
    },
    tr,
};
use eframe::egui;
use rcremote::hub::{CodecResult, CodecStage, DiagnosticCodec};
use std::sync::{Mutex, Once, OnceLock};
use std::time::Instant;

static START: Once = Once::new();
static RESULT: OnceLock<Option<HardwareEncoderCapabilities>> = OnceLock::new();

#[derive(Clone, Copy)]
enum Verification {
    Idle,
    Running,
    Complete(HardwareEncoderVerification),
    WorkerUnavailable,
}

static VERIFICATION: Mutex<Verification> = Mutex::new(Verification::Idle);

/// Start once after the UI is ready. Device probing must never hold up the
/// event loop or require opening Settings to populate the capability report.
pub(super) fn start_automatic_detection() {
    START.call_once(|| {
        if std::thread::Builder::new()
            .name("hardware-encoder-probe".into())
            .spawn(|| {
                let start = Instant::now();
                let result = hardware_video_capabilities::probe();
                for (codec, value) in [(DiagnosticCodec::Hevc, result.hevc), (DiagnosticCodec::Av1, result.av1)] {
                    let (status, error) = match value {
                        EncoderDiscovery::Enumerated => (CodecResult::Passed, None),
                        EncoderDiscovery::Failed { hresult } => (CodecResult::Failed, Some(hresult)),
                        _ => (CodecResult::Unavailable, None),
                    };
                    record_probe(codec, CodecStage::EncoderDiscovery, status, error, start);
                }
                let _ = RESULT.set(Some(result));
                super::wake();
                start_verification();
                crate::client::probe_video_decoders();
            })
            .is_err()
        {
            let _ = RESULT.set(None);
        }
    });
}

fn start_verification() {
    {
        let mut state = VERIFICATION.lock().unwrap();
        if matches!(*state, Verification::Running) {
            return;
        }
        *state = Verification::Running;
    }
    if std::thread::Builder::new()
        .name("hardware-encoder-verification".into())
        .spawn(|| {
            let start = Instant::now();
            let result = hardware_video_capabilities::verify_round_trip();
            for (codec, value) in [(DiagnosticCodec::Hevc, result.hevc), (DiagnosticCodec::Av1, result.av1)] {
                let (stage, status, error) = match value {
                    RoundTrip::VerifiedSoftwareDecode => (CodecStage::SoftwareDecodeRoundTrip, CodecResult::Passed, None),
                    RoundTrip::VerifiedHardwareDecode => (CodecStage::HardwareRoundTrip, CodecResult::Passed, None),
                    RoundTrip::Failed { hresult } => (CodecStage::HardwareRoundTrip, CodecResult::Failed, Some(hresult)),
                    _ => (CodecStage::HardwareRoundTrip, CodecResult::Unavailable, None),
                };
                record_probe(codec, stage, status, error, start);
            }
            *VERIFICATION.lock().unwrap() = Verification::Complete(result);
            super::wake();
        })
        .is_err()
    {
        *VERIFICATION.lock().unwrap() = Verification::WorkerUnavailable;
    }
}

fn record_probe(codec: DiagnosticCodec, stage: CodecStage, status: CodecResult, error: Option<i32>, start: Instant) {
    use crate::telemetry::codec::{diagnostic, probe};
    let mut report = diagnostic(codec, stage, status, start.elapsed());
    report.native_error = error.map(|value| value as u32);
    probe(report);
}

pub(super) fn title() -> &'static str {
    tr!("本机硬件编码能力", "Local Hardware Encoder Capabilities")
}

pub(super) fn details() -> String {
    start_automatic_detection();
    let status = match RESULT.get() {
        Some(Some(capabilities)) => format!(
            "HEVC  {}\nAV1  {}",
            describe(capabilities.hevc),
            describe(capabilities.av1),
        ),
        state => discovery_notice(state.is_some()).into(),
    };
    format!("{status}\n\n{}", discovery_note())
}

fn discovery_notice(failed: bool) -> &'static str {
    if failed {
        tr!(
            "无法启动硬件能力探测。",
            "Could not start hardware capability detection."
        )
    } else {
        tr!(
            "正在检查 Windows Media Foundation…",
            "Checking Windows Media Foundation…"
        )
    }
}

fn discovery_note() -> &'static str {
    tr!(
        "启动时自动检测。远控会话同时需要被控端编码和主控端解码。若无法按所选分辨率初始化，RCRemote 会自动回退。",
        "Detected automatically at startup. A session requires an encoder on the host and a decoder on the controller. RCRemote falls back if initialization fails at the requested resolution.",
    )
}

pub(super) fn show(ui: &mut egui::Ui) {
    use super::virtual_display_settings::material_dialog;

    start_automatic_detection();
    material_dialog::section(ui, |ui| {
        ui.strong(tr!("启动时探测", "Detection at startup"));
        match RESULT.get() {
            Some(Some(capabilities)) => {
                for (codec, result) in [("HEVC", capabilities.hevc), ("AV1", capabilities.av1)] {
                    ui.strong(codec);
                    ui.label(describe(result));
                }
            }
            state => {
                ui.label(discovery_notice(state.is_some()));
            }
        }
        ui.label(discovery_note());
    });

    let state = *VERIFICATION.lock().unwrap();
    let start = material_dialog::section(ui, |ui| {
        ui.strong(tr!("本机编解码验证", "Local encode/decode verification"));
        ui.label(tr!(
            "验证仅覆盖 320 × 256、30 FPS 的 NV12 合成画面。实际会话会另行协商分辨率、帧率和色度格式。",
            "Verification covers synthetic NV12 video at 320 × 256 and 30 FPS only. Each session negotiates its resolution, frame rate, and chroma format separately.",
        ));

        match state {
            Verification::Idle => {}
            Verification::Running => {
                ui.horizontal_wrapped(|ui| {
                    ui.spinner();
                    ui.label(tr!("正在验证…", "Verifying…"));
                });
            }
            Verification::Complete(result) => {
                for (codec, status) in [("HEVC", result.hevc), ("AV1", result.av1)] {
                    ui.strong(codec);
                    ui.label(describe_verification(status));
                }
            }
            Verification::WorkerUnavailable => {
                ui.label(tr!(
                    "无法启动后台验证。",
                    "Could not start background verification."
                ));
            }
        }

        let label = match state {
            Verification::Complete(_) | Verification::WorkerUnavailable => {
                tr!("重新验证", "Verify Again")
            }
            _ => tr!("验证 HEVC 和 AV1", "Verify HEVC and AV1"),
        };
        let run = material_dialog::button(ui, label, true, !matches!(state, Verification::Running));
        if run.gained_focus() {
            run.scroll_to_me(None);
        }
        run.clicked()
    });
    if start {
        start_verification();
        ui.ctx().request_repaint();
    }
}

pub(super) fn endfield_modal(ctx: &egui::Context) -> bool {
    use super::virtual_display_settings::material_dialog;

    let response = material_dialog::show(
        ctx,
        "hardware-encoder-verification",
        title(),
        |ui, height| {
            egui::ScrollArea::vertical()
                .max_height(height)
                .auto_shrink([false, true])
                .show(ui, show);

            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                material_dialog::button(ui, tr!("关闭", "Close"), false, true).clicked()
            })
            .inner
        },
    );
    response.inner || response.should_close()
}

fn describe_verification(result: RoundTrip) -> String {
    match result {
        RoundTrip::VerifiedHardwareDecode => tr!(
            "硬件编码与硬件解码验证通过",
            "Hardware encode and hardware decode passed",
        )
        .into(),
        RoundTrip::VerifiedSoftwareDecode => tr!(
            "硬件编码与软件解码验证通过",
            "Hardware encode and software decode passed",
        )
        .into(),
        RoundTrip::EncoderNotFound => tr!("未找到硬件编码器", "Hardware encoder not found").into(),
        RoundTrip::MediaFoundationUnavailable => {
            tr!("Media Foundation 不可用", "Media Foundation unavailable").into()
        }
        RoundTrip::Failed { hresult } => tr!(
            format!("往返验证失败（0x{:08X}）", hresult as u32),
            format!("Round-trip verification failed (0x{:08X})", hresult as u32),
        ),
    }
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
