//! The latest result of each codec check. Uploads use the existing Hub policy.
use rcremote::hub::{CodecDiagnostic, CodecResult, CodecStage, DiagnosticCodec};
use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

pub(super) type Checks = BTreeMap<(DiagnosticCodec, CodecStage), CodecDiagnostic>;
static PROBES: LazyLock<Mutex<Checks>> = LazyLock::new(Mutex::default);

pub(crate) fn diagnostic(
    codec: DiagnosticCodec,
    stage: CodecStage,
    result: CodecResult,
    elapsed: Duration,
) -> CodecDiagnostic {
    CodecDiagnostic {
        codec,
        stage,
        result,
        elapsed_ms: elapsed.as_millis().min(600_000) as u32,
        native_error: None,
        gpu_vendor: None,
        gpu_device: None,
        next_codec: None,
    }
}

pub(crate) fn probe(check: CodecDiagnostic) {
    PROBES
        .lock()
        .unwrap()
        .insert((check.codec, check.stage), check);
}

pub(crate) fn fallback(codec: u8, next: u8, local: bool, elapsed: Duration) {
    let Some(codec) = DiagnosticCodec::from_wire(codec) else {
        return;
    };
    let stage = if local {
        CodecStage::ControllerFallback
    } else {
        CodecStage::HostFallback
    };
    let mut check = diagnostic(codec, stage, CodecResult::Failed, elapsed);
    check.next_codec = DiagnosticCodec::from_wire(next);
    super::usage::record_codec_fallback(check);
}

pub(super) fn snapshot(sessions: &Checks) -> Vec<CodecDiagnostic> {
    let probes = PROBES.lock().unwrap();
    probes
        .values()
        .chain(sessions.values())
        .copied()
        .take(rcremote::hub::MAX_CODEC_DIAGNOSTICS)
        .collect()
}
