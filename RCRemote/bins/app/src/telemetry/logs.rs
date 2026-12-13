//! Source-level log records. Only static templates and allowlisted numbers leave the device.
use rcremote::hub::{
    DiagnosticLogBatch, DiagnosticLogEvent, LOG_NUMERIC_FIELDS, MAX_LOG_EVENTS, MAX_LOG_TEMPLATE,
};
use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        LazyLock, Mutex,
    },
};

const MAX_PENDING: usize = 256;
static CAPTURE: AtomicBool = AtomicBool::new(false);
static QUEUE: LazyLock<Mutex<Queue>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Queue {
    active: bool,
    pending: VecDeque<DiagnosticLogEvent>,
    omitted: u32,
    in_flight: Option<DiagnosticLogBatch>,
}

pub(crate) fn install() {
    policy(!super::opted_out());
    rcremote::util::set_log_observer(observe);
    let local_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(location) = info.location().filter(|_| {
            // A panic can occur inside diagnostics itself.
            QUEUE.try_lock().is_ok()
        }) {
            observe(
                0,
                "rcr::panic",
                location.line(),
                "Rust panic",
                format_args!(""),
                true,
            );
        }
        local_hook(info);
    }));
}

pub(crate) fn policy(active: bool) {
    let Ok(mut queue) = QUEUE.lock() else { return };
    if !active {
        *queue = Queue::default();
    }
    queue.active = active;
    CAPTURE.store(active, Ordering::Relaxed);
}

fn observe(
    level: u64,
    module: &'static str,
    line: u32,
    template: &'static str,
    args: fmt::Arguments<'_>,
    _local: bool,
) {
    if level > 2 || !CAPTURE.load(Ordering::Relaxed) {
        return;
    }
    let template = if template.len() > MAX_LOG_TEMPLATE {
        &template[..template.floor_char_boundary(MAX_LOG_TEMPLATE)]
    } else {
        template
    };
    // Dynamic strings are examined locally for a short allowlist of numeric fields.
    let fields = if template.contains('=') {
        numeric_fields(&args.to_string())
    } else {
        BTreeMap::new()
    };
    let at = rcremote::util::now_ms();
    let Ok(mut queue) = QUEUE.lock() else { return };
    if !queue.active {
        return;
    }
    let level = level as u8;
    if let Some(event) = queue.pending.iter_mut().find(|item| {
        item.level == level
            && item.module == module
            && item.line == line
            && item.template == template
            && item.fields == fields
    }) {
        event.last_ms = event.last_ms.max(at);
        event.count = event.count.saturating_add(1);
    } else if queue.pending.len() < MAX_PENDING {
        queue.pending.push_back(DiagnosticLogEvent {
            level,
            module: module.into(),
            line,
            template: template.into(),
            first_ms: at,
            last_ms: at,
            count: 1,
            fields,
        });
    } else {
        queue.omitted = queue.omitted.saturating_add(1);
    }
}

fn numeric_fields(message: &str) -> BTreeMap<String, String> {
    message
        .split_ascii_whitespace()
        .filter_map(|part| {
            let (key, raw) = part.split_once('=')?;
            let value = raw.trim_end_matches([',', ';']);
            (LOG_NUMERIC_FIELDS.contains(&key) && DiagnosticLogEvent::numeric_value(value))
                .then(|| (key.to_owned(), value.to_owned()))
        })
        .collect()
}

pub(crate) fn batch() -> Option<DiagnosticLogBatch> {
    let mut queue = QUEUE.lock().ok()?;
    if !queue.active {
        return None;
    }
    if queue.in_flight.is_none() && (!queue.pending.is_empty() || queue.omitted != 0) {
        let count = queue.pending.len().min(MAX_LOG_EVENTS);
        let events = queue.pending.drain(..count).collect();
        let omitted = std::mem::take(&mut queue.omitted);
        queue.in_flight = Some(DiagnosticLogBatch {
            id: rcremote::crypto::gen_token(),
            events,
            omitted,
        });
    }
    queue.in_flight.clone()
}

pub(crate) fn acknowledge(id: &str) {
    let Ok(mut queue) = QUEUE.lock() else { return };
    if queue.in_flight.as_ref().is_some_and(|batch| batch.id == id) {
        queue.in_flight = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_numeric_diagnostic_fields_leave_the_log() {
        let fields = numeric_fields(
            "token=RCR-EXAMPLE code=RCR-EXAMPLE path=C:\\Users\\Private fps=60 rtt_ms=0.3 hresult=0x887A0027 url=https://example.org",
        );
        assert_eq!(
            fields,
            BTreeMap::from([
                ("fps".into(), "60".into()),
                ("hresult".into(), "0x887A0027".into()),
                ("rtt_ms".into(), "0.3".into()),
            ])
        );
    }
}
