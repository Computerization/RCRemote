//! 码率控制（Rate Control）
//!
//! 为什么必须做这件事：
//!   之前的实现只有「画质 10-100」一个旋钮，它映射到 zlib 压缩级别 1-9。
//!   问题在于 **zlib 级别只影响压缩率，不影响输出大小上限**：
//!   用户开到 4K@60fps 时，一帧整屏可能是几 MB，zlib 压完仍有几百 KB，
//!   60fps 就是二三十 Mbps —— 家用宽带上行根本扛不住，
//!   而且是「网络越差越塞更多数据」的正反馈，最终把连接彻底堵死。
//!
//! 正确的做法是给输出定义一个**字节预算**，再让编码端在预算内做取舍。
//! 业界叫 rate control，这里实现一个够用且好解释的版本。
//!
//! ## 三个旋钮的语义分层
//!
//! | 旋钮 | 作用 | 用户视角 |
//! |------|------|----------|
//! | 目标帧率 | 每秒最多推多少帧 | "我要多流畅" |
//! | 码率上限 | 每秒最多推多少字节 | "我的网能吃多少" |
//! | 画质 | 同等码率下清晰度与残影的取舍 | "我要多清晰" |
//!
//! 三者是「帧率 × 每帧预算 = 码率」的约束关系，码率是硬上限。
//!
//! ## 实现策略（按优先级）
//!
//! 1. **令牌桶**：把「字节/秒」换成「每时刻可用额度」，允许突发（关键帧）
//!    而不破坏长期平均。桶容量 = 0.4 秒的额度，避免关键帧被一刀切掉。
//! 2. **帧级预算**：取到额度后才决定本帧怎么编码。
//! 3. **降级顺序**（预算不够时按此顺序牺牲）：
//!    a. 提高压缩级别（省带宽，代价是 CPU）—— 只在预算紧张时做
//!    b. 超预算时等待完整更新的发送额度
//!    c. 整帧模式下降低采样/压缩级别
//! 4. **超发处理**：如果整帧（关键帧）本身超预算，仍然允许发送，
//!    但从桶里扣（可能透支），后续几帧自动降配额。否则首帧永远发不出去。
//!
//! 完整更新保留同一次采集的画面，带宽不足时延迟发送。

use std::time::{Duration, Instant};

pub mod adaptive;
#[cfg(feature = "quic")]
pub mod path_observation;

/// 码率上限的几种预设，0 表示不限速
pub const BITRATE_PRESETS_KBPS: &[u32] = &[
    0,       // 不限
    10_000,  // 10 Mbps  —— 千兆内网 / 优质宽带
    20_000,  // 20 Mbps  —— 4K 30fps 推荐
    30_000,  // 30 Mbps
    50_000,  // 50 Mbps  —— 4K 60fps 推荐
    100_000, // 100 Mbps —— 万兆内网 / 4K 高帧率
];

/// The range a custom limit can take, in kbps.
pub const BITRATE_MIN_KBPS: u32 = 500;
pub const BITRATE_MAX_KBPS: u32 = 150_000;

/// Rounds a limit to a value a person would have typed: 0.5 Mbps steps below
/// 20 Mbps, 1 Mbps steps up to 100, and 5 Mbps steps above.
pub fn snap_kbps(kbps: u32) -> u32 {
    let step = if kbps < 20_000 {
        500
    } else if kbps < 100_000 {
        1_000
    } else {
        5_000
    };
    (kbps / step * step).clamp(BITRATE_MIN_KBPS, BITRATE_MAX_KBPS)
}

/// Maps a slider position in 0..=1 to a limit. The scale is logarithmic, so
/// the low end where most people live is not crammed into a few pixels.
pub fn slider_to_kbps(position: f32) -> u32 {
    let t = position.clamp(0.0, 1.0) as f64;
    let min = f64::from(BITRATE_MIN_KBPS);
    let max = f64::from(BITRATE_MAX_KBPS);
    snap_kbps((min * (max / min).powf(t)).round() as u32)
}

/// Maps a limit back to its slider position in 0..=1.
pub fn kbps_to_slider(kbps: u32) -> f32 {
    if kbps == 0 {
        return 1.0;
    }
    let value = f64::from(kbps.clamp(BITRATE_MIN_KBPS, BITRATE_MAX_KBPS));
    let min = f64::from(BITRATE_MIN_KBPS);
    let max = f64::from(BITRATE_MAX_KBPS);
    ((value / min).ln() / (max / min).ln()) as f32
}

pub fn preset_label(kbps: u32) -> String {
    if kbps == 0 {
        "不限".to_string()
    } else if kbps >= 1000 {
        let m = kbps as f32 / 1000.0;
        if (m - m.round()).abs() < 0.05 {
            format!("{} Mbps", m.round() as u32)
        } else {
            format!("{m:.1} Mbps")
        }
    } else {
        format!("{kbps} kbps")
    }
}

/// 令牌桶
pub struct RateLimiter {
    /// 每秒字节数，0 = 不限
    bytes_per_sec: u64,
    /// 当前额度（字节）
    budget: f64,
    /// 桶容量（字节），决定允许的突发量
    capacity: f64,
    last: Instant,
}

impl RateLimiter {
    pub fn new(kbps: u32) -> Self {
        let mut r = RateLimiter {
            bytes_per_sec: 0,
            budget: 0.0,
            capacity: 0.0,
            last: Instant::now(),
        };
        r.set_kbps(kbps);
        r
    }

    pub fn set_kbps(&mut self, kbps: u32) {
        let bytes_per_sec = kbps as u64 * 1000 / 8;
        if self.bytes_per_sec == bytes_per_sec {
            return;
        }
        self.refill();
        self.last = Instant::now();
        self.bytes_per_sec = bytes_per_sec;
        // 桶容量取 0.4 秒额度：够放一个关键帧，又不至于长时间攒出大爆发
        self.capacity = (self.bytes_per_sec as f64 * 0.4).max(256.0 * 1024.0);
        if self.bytes_per_sec == 0 {
            self.capacity = f64::INFINITY;
            self.budget = f64::INFINITY;
        } else {
            self.budget = self.budget.min(self.capacity);
        }
    }

    pub fn kbps(&self) -> u32 {
        (self.bytes_per_sec * 8 / 1000) as u32
    }

    pub fn unlimited(&self) -> bool {
        self.bytes_per_sec == 0
    }

    /// 按时间补充额度
    fn refill(&mut self) {
        if self.unlimited() {
            return;
        }
        let dt = self.last.elapsed().as_secs_f64();
        self.last = Instant::now();
        self.budget = (self.budget + self.bytes_per_sec as f64 * dt).min(self.capacity);
    }

    /// 本帧可用额度（字节）。调用一次后需要再 `consume` 实际用量。
    pub fn allowance(&mut self) -> usize {
        if self.unlimited() {
            return usize::MAX;
        }
        self.refill();
        self.budget.max(0.0) as usize
    }

    /// Wait for the whole update, even when only part of it would fit now.
    /// Oversized frames borrow the excess once the bucket is full.
    pub fn can_send_frame(&mut self, bytes: usize) -> bool {
        if self.unlimited() {
            return true;
        }
        self.allowance() >= bytes.min(self.capacity as usize)
    }

    /// 实际发送后扣额度。大帧允许透支，后续按实际字节数补回。
    pub fn consume(&mut self, bytes: usize) {
        if self.unlimited() {
            return;
        }
        self.budget -= bytes as f64;
    }

    /// 桶是否已经空到需要"省着点用"
    pub fn tight(&mut self) -> bool {
        if self.unlimited() {
            return false;
        }
        self.refill();
        self.budget < self.capacity * 0.25
    }

    /// 等到有至少 n 字节额度（最多等 timeout），返回实际拿到的额度
    pub fn wait_for(&mut self, n: usize, timeout: Duration) -> usize {
        if self.unlimited() {
            return usize::MAX;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let a = self.allowance();
            if a >= n || Instant::now() >= deadline {
                return a;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }
}

/// 一帧的编码决策
#[derive(Debug, Clone, Copy)]
pub struct FramePlan {
    /// 本帧允许发送的负载字节上限
    pub budget: usize,
    /// zlib 压缩级别
    pub level: u32,
    /// 是否在预算不足时丢弃部分脏块
    pub drop_excess_tiles: bool,
}

/// 根据额度、画质、分辨率算本帧怎么编
///
/// `base_level` 来自画质旋钮（1-9），`allowance` 来自令牌桶。
pub fn plan_frame(
    allowance: usize,
    pixels: usize,
    base_level: u32,
    is_keyframe: bool,
    fps: u32,
) -> FramePlan {
    // 每帧预算 = 本时刻额度（令牌桶已按时间补充，天然等于「允许的最大突发」）
    let budget = allowance;

    // 压缩级别：预算紧张时提高压缩率（省带宽优先），宽裕时用用户设定
    let level = if is_keyframe {
        // 关键帧本身大，且必须完整送达 —— 用低级别保证速度
        crate::codec::adaptive_level(base_level.min(3), pixels)
    } else if budget < 64 * 1024 {
        // 额度很紧：尽量压小
        (base_level + 2).min(9)
    } else {
        base_level
    };

    // 只在有明确码率上限且额度不足以容纳常见脏块量时才丢块。
    // 经验值：1080p 一屏脏块编码后约 100-400KB，4K 约 4 倍。
    let typical_frame = (pixels / 2).max(32 * 1024);
    let drop_excess_tiles = budget != usize::MAX && budget < typical_frame;

    let _ = fps;
    FramePlan {
        budget,
        level,
        drop_excess_tiles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_never_blocks() {
        let mut r = RateLimiter::new(0);
        assert!(r.unlimited());
        assert_eq!(r.allowance(), usize::MAX);
        r.consume(100 * 1024 * 1024);
        assert_eq!(r.allowance(), usize::MAX);
    }

    #[test]
    fn budget_refills_over_time() {
        // 8 Mbps = 1MB/s
        let mut r = RateLimiter::new(8_000);
        let a = r.allowance();
        r.consume(a);
        let a0 = r.allowance();
        std::thread::sleep(Duration::from_millis(120));
        let a1 = r.allowance();
        assert!(a1 > a0, "额度应随时间增长: {a0} -> {a1}");
    }

    #[test]
    fn oversized_update_waits_for_a_full_bucket_and_carries_all_debt() {
        let mut r = RateLimiter::new(8_000);
        // 透支远超桶容量
        let capacity = r.capacity as usize;
        let size = capacity * 3;
        assert!(!r.can_send_frame(size));
        r.budget = r.capacity;
        assert!(r.can_send_frame(size));
        r.consume(size);
        assert_eq!(r.budget, -2.0 * r.capacity);
        assert!(!r.can_send_frame(1));
    }

    #[test]
    fn set_kbps_switch_to_unlimited() {
        let mut r = RateLimiter::new(2_000);
        let a = r.allowance();
        r.consume(a);
        r.set_kbps(0);
        assert!(r.unlimited());
        assert_eq!(r.allowance(), usize::MAX);
    }

    #[test]
    fn a_hundred_megabit_preset_exists() {
        assert!(BITRATE_PRESETS_KBPS.contains(&100_000));
        assert_eq!(preset_label(100_000), "100 Mbps");
    }

    #[test]
    fn the_slider_round_trips_and_stays_in_range() {
        assert_eq!(slider_to_kbps(0.0), BITRATE_MIN_KBPS);
        assert_eq!(slider_to_kbps(1.0), BITRATE_MAX_KBPS);
        for kbps in [500, 2_000, 5_000, 20_000, 50_000, 100_000, 150_000] {
            let back = slider_to_kbps(kbps_to_slider(kbps));
            assert_eq!(back, kbps, "{kbps} did not survive the round trip");
        }
        // The middle of the slider is a sensible mid value, not the arithmetic
        // middle of the range.
        let middle = slider_to_kbps(0.5);
        assert!(middle > 5_000 && middle < 20_000, "middle was {middle}");
    }

    #[test]
    fn snapping_uses_steps_a_person_would_type() {
        assert_eq!(snap_kbps(2_340), 2_000);
        assert_eq!(snap_kbps(19_900), 19_500);
        assert_eq!(snap_kbps(37_600), 37_000);
        assert_eq!(snap_kbps(123_456), 120_000);
        assert_eq!(snap_kbps(10), BITRATE_MIN_KBPS);
        assert_eq!(snap_kbps(9_999_999), BITRATE_MAX_KBPS);
    }

    #[test]
    fn preset_labels() {
        assert_eq!(preset_label(0), "不限");
        assert_eq!(preset_label(2_000), "2 Mbps");
        assert_eq!(preset_label(5_000), "5 Mbps");
        assert_eq!(preset_label(800), "800 kbps");
    }

    #[test]
    fn tight_detects_low_budget() {
        let mut r = RateLimiter::new(8_000);
        let a = r.allowance();
        r.consume(a);
        assert!(r.tight());
    }

    #[test]
    fn plan_raises_level_when_tight() {
        let p = plan_frame(32 * 1024, 1920 * 1080, 3, false, 60);
        assert!(p.level > 3, "额度紧张时应收紧压缩级别: {}", p.level);
        assert!(p.drop_excess_tiles);
    }

    #[test]
    fn plan_keeps_level_when_roomy() {
        let p = plan_frame(4 * 1024 * 1024, 1920 * 1080, 3, false, 60);
        assert_eq!(p.level, 3);
        assert!(!p.drop_excess_tiles);
    }

    #[test]
    fn keyframe_uses_low_level_even_if_tight() {
        let p = plan_frame(32 * 1024, 3840 * 2160, 8, true, 60);
        assert!(p.level <= 3, "关键帧应优先速度: {}", p.level);
    }
}
