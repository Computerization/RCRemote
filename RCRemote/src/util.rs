//! 通用工具：日志、时间、限速、CRC

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

pub fn fmt_ts(ms: u64) -> String {
    let secs = ms / 1000;
    let frac = ms % 1000;
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}.{frac:03}")
}

static LOG_LEVEL: AtomicU64 = AtomicU64::new(1); // 0=quiet 1=info 2=debug
static LOGFILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
type LogObserver = fn(u64, &'static str, u32, &'static str, std::fmt::Arguments<'_>, bool);
static LOG_OBSERVER: OnceLock<LogObserver> = OnceLock::new();

pub fn set_log_observer(observer: LogObserver) {
    let _ = LOG_OBSERVER.set(observer);
}

pub fn set_log_level(l: u64) {
    LOG_LEVEL.store(l, Ordering::Relaxed);
}

pub fn set_log_file(path: &std::path::Path) {
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        *LOGFILE.lock().unwrap() = Some(f);
    }
}

pub fn log(level: u64, args: std::fmt::Arguments) {
    if level > LOG_LEVEL.load(Ordering::Relaxed) {
        return;
    }
    let tag = match level {
        0 => "E",
        1 => "I",
        _ => "D",
    };
    let line = format!("[{}] {} {}", fmt_ts(now_ms()), tag, args);
    #[cfg(windows)]
    {
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "{line}");
    }
    #[cfg(not(windows))]
    println!("{line}");
    if let Some(f) = LOGFILE.lock().unwrap().as_mut() {
        use std::io::Write;
        let _ = writeln!(f, "{line}");
    }
}

#[doc(hidden)]
pub fn log_at(
    level: u64,
    module: &'static str,
    line: u32,
    template: &'static str,
    args: std::fmt::Arguments,
) {
    let local = level <= LOG_LEVEL.load(Ordering::Relaxed);
    if let Some(observer) = LOG_OBSERVER.get() {
        observer(level, module, line, template, args, local);
    }
    if local {
        log(level, args);
    }
}

#[macro_export]
macro_rules! rlog {
    ($lvl:expr, $message:literal $($rest:tt)*) => {
        $crate::util::log_at($lvl, module_path!(), line!(), $message, format_args!($message $($rest)*))
    };
    ($lvl:expr, $($arg:tt)*) => { $crate::util::log($lvl, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::rlog!(1, $($arg)*) };
}

#[macro_export]
macro_rules! dbg2 {
    ($($arg:tt)*) => { $crate::rlog!(2, $($arg)*) };
}

#[macro_export]
macro_rules! warn2 {
    ($($arg:tt)*) => { $crate::rlog!(0, $($arg)*) };
}

/// 简单令牌桶限速器（字节/秒），用于文件传输与屏幕流
pub struct RateLimiter {
    bytes_per_sec: AtomicU64,
    budget: AtomicU64,
    last_ms: AtomicU64,
}

impl RateLimiter {
    pub fn new(bps: u64) -> Self {
        RateLimiter {
            bytes_per_sec: AtomicU64::new(bps),
            budget: AtomicU64::new(bps),
            last_ms: AtomicU64::new(now_ms()),
        }
    }
    pub fn set_rate(&self, bps: u64) {
        self.bytes_per_sec.store(bps, Ordering::Relaxed);
    }
    /// 申请 n 字节额度，不足则返回需要等待的毫秒数
    pub fn acquire(&self, n: u64) -> u64 {
        let now = now_ms();
        let last = self.last_ms.swap(now, Ordering::Relaxed);
        let elapsed = now.saturating_sub(last);
        let rate = self.bytes_per_sec.load(Ordering::Relaxed);
        let add = rate.saturating_mul(elapsed) / 1000;
        let mut b = self.budget.load(Ordering::Relaxed).saturating_add(add);
        if b > rate {
            b = rate;
        }
        if b >= n {
            self.budget.store(b - n, Ordering::Relaxed);
            0
        } else {
            self.budget.store(b, Ordering::Relaxed);
            let need = n - b;
            (need * 1000) / rate.max(1)
        }
    }
}

/// CRC32（IEEE），用于帧完整性快检
pub fn crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);

pub fn request_shutdown() {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

pub fn is_shutdown() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

/// 指数退避（毫秒）
pub fn backoff_ms(attempt: u32) -> u64 {
    let base = 200u64;
    let cap = 5000u64;
    (base << attempt.min(5)).min(cap)
}
