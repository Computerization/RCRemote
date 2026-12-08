//! 统一采集接口：DXGI 优先，失败时**重建 DXGI**，只在其根本不可用时回退 GDI
//!
//! 重要经验（实测踩坑）：
//!   1. 一旦 DXGI Desktop Duplication 成功激活，同进程再对屏幕 DC 做 GDI BitBlt
//!      会返回失败（`BitBlt failed`）。因此"A 失败就切 B"的朴素回退是错的。
//!   2. 桌面切换会使 DXGI 复制失效。当前线程的桌面恢复接收输入前，
//!      暂停读取屏幕并释放两个后端的捕获资源。
//!   3. 采集连续失败时必须做两件事：日志限流（否则一秒刷十几行把日志打爆）
//!      和向调用方暴露失败次数（让上层能通知客户端，而不是让用户对着黑屏猜）。

#![cfg(windows)]

use crate::capture::{is_input_desktop, GdiCapturer};
use crate::dxgi::DxgiCapturer;
use std::time::{Duration, Instant};

const DXGI_RETRY: u32 = 8;
const GDI_REPROBE_ATTEMPTS: u8 = 3;
const GDI_REPROBE_INTERVAL: Duration = Duration::from_millis(125);
const LOG_INTERVAL: Duration = Duration::from_secs(2);

enum Backend {
    Dxgi(Option<DxgiCapturer>),
    Gdi(Option<GdiCapturer>),
}

pub struct Capturer {
    inner: Backend,
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    pub origin: (i32, i32),
    pub monitor_index: usize,
    /// 分辨率/后端变化时为 true，调用方应发关键帧
    pub needs_keyframe: bool,
    dxgi_failures: u32,
    force_gdi: bool,
    gdi_reprobe: Option<(Instant, u8)>,
    /// 连续抓屏失败次数（成功一次就清零）
    pub consecutive_failures: u32,
    /// DXGI 单次等待超时（毫秒）。由上层按目标帧率设置：
    /// 必须明显小于帧间隔，否则一次超时直接吃掉两帧。
    grab_timeout_ms: u32,
    last_log: Instant,
    desktop_unavailable: bool,
    desktop_interrupted: bool,
    recovering: bool,
    recover_retry_at: Instant,
}

impl Capturer {
    fn prefers_dxgi(monitor: usize, force_gdi: bool) -> bool {
        !force_gdi && monitor != usize::from(rcremote::proto::ALL_MONITORS)
    }

    fn uninitialized(monitor: usize, force_gdi: bool) -> Self {
        Self {
            inner: if Self::prefers_dxgi(monitor, force_gdi) {
                Backend::Dxgi(None)
            } else {
                Backend::Gdi(None)
            },
            width: 0,
            height: 0,
            stride: 0,
            origin: (0, 0),
            monitor_index: monitor,
            needs_keyframe: false,
            dxgi_failures: 0,
            force_gdi,
            gdi_reprobe: None,
            consecutive_failures: 0,
            grab_timeout_ms: 30,
            last_log: Instant::now(),
            desktop_unavailable: false,
            desktop_interrupted: false,
            recovering: false,
            recover_retry_at: Instant::now(),
        }
    }

    pub fn new_with(monitor: usize, force_gdi: bool) -> Result<Self, String> {
        let mut cap = Self::uninitialized(monitor, force_gdi);
        if !cap.poll_desktop() {
            return Ok(cap);
        }
        if matches!(cap.inner, Backend::Dxgi(_)) {
            for attempt in 1..=3 {
                match DxgiCapturer::new(monitor) {
                    Ok(d) => {
                        rcremote::info!("采集后端: DXGI Desktop Duplication ({}x{})", d.width, d.height);
                        cap.set_dxgi(d);
                        return Ok(cap);
                    }
                    Err(e) => {
                        if !cap.poll_desktop() {
                            return Ok(cap);
                        }
                        if attempt == 3 {
                            rcremote::warn2!("DXGI 不可用（{e}），改用 GDI 采集");
                        } else {
                            std::thread::sleep(Duration::from_millis(250));
                        }
                    }
                }
                if !cap.poll_desktop() {
                    return Ok(cap);
                }
            }
        } else if force_gdi {
            rcremote::info!("按启动参数强制使用 GDI 采集");
        }
        match GdiCapturer::new(monitor) {
            Ok(g) => {
                rcremote::info!("采集后端: GDI BitBlt ({}x{})", g.width, g.height);
                cap.set_gdi(g);
            }
            Err(e) => {
                if cap.poll_desktop() {
                    return Err(e);
                }
            }
        }
        Ok(cap)
    }

    fn set_dxgi(&mut self, d: DxgiCapturer) {
        (self.width, self.height, self.stride, self.origin, self.monitor_index) =
            (d.width, d.height, d.stride, d.origin, d.monitor_index);
        self.inner = Backend::Dxgi(Some(d));
        self.needs_keyframe = true;
        self.dxgi_failures = 0;
        self.gdi_reprobe = None;
    }

    fn set_gdi(&mut self, g: GdiCapturer) {
        (self.width, self.height, self.stride, self.origin, self.monitor_index) =
            (g.width, g.height, g.stride, g.origin, g.monitor_index);
        self.inner = Backend::Gdi(Some(g));
        self.needs_keyframe = true;
        self.gdi_reprobe = None;
    }

    pub fn poll_desktop(&mut self) -> bool {
        let active = match is_input_desktop() {
            Ok(active) => active,
            Err(error) => {
                Self::throttle(&mut self.last_log, format!("无法查询输入桌面: {error}"));
                false
            }
        };
        self.observe_desktop(active);
        active
    }

    pub fn desktop_unavailable(&self) -> bool {
        self.desktop_unavailable
    }

    pub fn take_desktop_interruption(&mut self) -> bool {
        std::mem::take(&mut self.desktop_interrupted)
    }

    fn observe_desktop(&mut self, active: bool) {
        let unavailable = !active;
        if self.desktop_unavailable == unavailable {
            return;
        }
        self.desktop_unavailable = unavailable;
        if active {
            self.recover_retry_at = Instant::now();
            return;
        }
        self.inner = if Self::prefers_dxgi(self.monitor_index, self.force_gdi) {
            Backend::Dxgi(None)
        } else {
            Backend::Gdi(None)
        };
        self.desktop_interrupted = true;
        self.recovering = true;
        self.needs_keyframe = false;
        self.dxgi_failures = 0;
        self.gdi_reprobe = None;
        self.consecutive_failures = 0;
    }

    fn is_gdi_fallback(&self) -> bool {
        matches!(self.inner, Backend::Gdi(_))
            && Self::prefers_dxgi(self.monitor_index, self.force_gdi)
    }

    fn schedule_gdi_reprobe(&mut self, now: Instant) {
        if self.is_gdi_fallback() {
            self.gdi_reprobe.get_or_insert((now, GDI_REPROBE_ATTEMPTS));
        }
    }

    fn take_due_gdi_reprobe(&mut self, now: Instant) -> bool {
        let Some((due, attempts)) = self.gdi_reprobe else {
            return false;
        };
        if now < due || !self.is_gdi_fallback() {
            return false;
        }
        self.gdi_reprobe = (attempts > 1).then_some((now + GDI_REPROBE_INTERVAL, attempts - 1));
        true
    }

    /// 日志限流：同一类错误 2 秒最多打一条，避免每秒十几行的刷屏
    fn throttle(last: &mut Instant, msg: String) {
        if last.elapsed() >= LOG_INTERVAL {
            *last = Instant::now();
            rcremote::warn2!("{msg}");
        }
    }

    /// 抓一帧，`Ok(None)` 表示本轮无新内容。可请求 DXGI 提供桌面更新范围。
    ///
    /// 返回值是 `Vec` 而不是借用，原因见下：
    ///   借用版本要求 `&mut self` 的生命周期覆盖整个使用期，
    ///   但调用方在同一循环里还要读 `consecutive_failures`、切显示器、
    ///   改帧率 —— 全都会和借用冲突，最后被迫在调用方做大段重构，
    ///   收益还不如直接把缓冲"换"出来。
    ///
    /// 真正的优化点在这里：不再 `to_vec()` 复制，而是**把内部缓冲 swap 出去**，
    /// 调用方用完再用 `recycle` 还回来。这样稳态下零分配、零拷贝，
    /// 而类型仍是 `Vec`，所有调用点都不用改。
    pub fn grab_with_damage(&mut self, collect_damage: bool) -> Result<Option<Vec<u8>>, String> {
        if !self.poll_desktop() || (self.recovering && Instant::now() < self.recover_retry_at) {
            return Ok(None);
        }
        // GDI updates the capture rectangle when it rebuilds after a layout change.
        let was_gdi_fallback = self.is_gdi_fallback();
        let old_layout = (self.origin, self.width, self.height);
        let mut r = self.grab_inner(collect_damage);
        // The desktop may switch while an OS capture call is in progress.
        if !self.poll_desktop() {
            return Ok(None);
        }
        let fallback_layout_changed =
            was_gdi_fallback && old_layout != (self.origin, self.width, self.height);
        let now = Instant::now();
        if fallback_layout_changed {
            self.schedule_gdi_reprobe(now);
        }
        if self.take_due_gdi_reprobe(now) {
            match self.try_restore_dxgi() {
                Ok(Some(frame)) => r = Ok(Some(frame)),
                Ok(None) => {}
                Err(e) => Self::throttle(&mut self.last_log, format!("DXGI 恢复尝试失败: {e}")),
            }
            if !self.poll_desktop() {
                return Ok(None);
            }
        }
        if self.recovering {
            match &r {
                Ok(Some(_)) => self.recovering = false,
                Err(e) => {
                    Self::throttle(&mut self.last_log, format!("桌面采集恢复中: {e}"));
                    self.recover_retry_at = Instant::now() + Duration::from_millis(300);
                    return Ok(None);
                }
                Ok(None) => {}
            }
        }
        match &r {
            Ok(Some(_)) => self.consecutive_failures = 0,
            Ok(None) if matches!(self.inner, Backend::Dxgi(Some(_))) => {
                self.consecutive_failures = 0;
            }
            _ => self.consecutive_failures = self.consecutive_failures.saturating_add(1),
        }
        r
    }

    /// 本次抓帧相对前一次成功采集的更新范围，坐标为采集纹理像素。
    /// 每项为 [left, top, right, bottom]，右、下边界不包含在内。
    /// 仅在 `grab_with_damage(true)` 返回新帧后才可能有更新范围。
    pub fn damage(&self) -> Option<&[[i32; 4]]> {
        match &self.inner {
            Backend::Dxgi(Some(d)) => d.damage(),
            _ => None,
        }
    }

    /// 把用完的缓冲还回来复用，避免下一帧重新分配（4K 一次 33MB）
    pub fn recycle(&mut self, buf: Vec<u8>) {
        match &mut self.inner {
            Backend::Dxgi(slot) => {
                if let Some(d) = slot.as_mut() {
                    d.recycle(buf);
                }
            }
            Backend::Gdi(Some(g)) => {
                if buf.len() == self.stride * self.height as usize {
                    g.buf = buf;
                }
            }
            Backend::Gdi(None) => {}
        }
    }

    fn grab_inner(&mut self, collect_damage: bool) -> Result<Option<Vec<u8>>, String> {
        if matches!(self.inner, Backend::Gdi(None)) {
            let g = GdiCapturer::new(self.monitor_index)?;
            self.set_gdi(g);
        }
        match &mut self.inner {
            Backend::Dxgi(slot) => {
                if slot.is_none() {
                    match DxgiCapturer::new(self.monitor_index) {
                        Ok(d) => {
                            self.width = d.width;
                            self.height = d.height;
                            self.stride = d.stride;
                            self.origin = d.origin;
                            self.needs_keyframe = true;
                            *slot = Some(d);
                            self.dxgi_failures = 0;
                            rcremote::info!("DXGI 已重建");
                        }
                        Err(e) => {
                            if !self.poll_desktop() {
                                return Ok(None);
                            }
                            self.dxgi_failures += 1;
                            if self.dxgi_failures >= DXGI_RETRY {
                                Self::throttle(
                                    &mut self.last_log,
                                    format!("DXGI 重建失败 {DXGI_RETRY} 次（{e}），降级 GDI"),
                                );
                                return self.fallback_to_gdi();
                            }
                            Self::throttle(
                                &mut self.last_log,
                                format!("DXGI 重建失败({e})，稍后重试"),
                            );
                            std::thread::sleep(Duration::from_millis(200));
                            return Ok(None);
                        }
                    }
                }
                let d = slot.as_mut().unwrap();
                // 让 DXGI 的等待时间跟着当前帧率走，避免一次超时吃掉多帧
                d.set_timeout_ms(self.grab_timeout_ms);
                match d.grab_with_damage(collect_damage) {
                    Ok(true) => Ok(Some(d.take_frame())),
                    Ok(false) => Ok(None),
                    Err(e) => {
                        Self::throttle(&mut self.last_log, format!("DXGI 采集中断: {e}，准备重建"));
                        *slot = None;
                        Ok(None)
                    }
                }
            }
            Backend::Gdi(Some(g)) => {
                g.buf.resize(g.stride * g.height as usize, 0);
                match g.grab() {
                    Ok(_) => Ok(Some(std::mem::take(&mut g.buf))),
                    Err(e) => {
                        Self::throttle(
                            &mut self.last_log,
                            format!("GDI 抓屏失败({e})，重建采集资源"),
                        );
                        if g.reinit().is_err() {
                            // 重建都失败就当作"本轮没拿到画面"，让上层按失败计数处理，
                            // 而不是在这里无限重试刷屏。
                            std::thread::sleep(Duration::from_millis(300));
                            return Ok(None);
                        }
                        self.width = g.width;
                        self.height = g.height;
                        self.stride = g.stride;
                        self.origin = g.origin;
                        self.needs_keyframe = true;
                        match g.grab() {
                            Ok(_) => Ok(Some(std::mem::take(&mut g.buf))),
                            Err(e2) => {
                                Self::throttle(
                                    &mut self.last_log,
                                    format!("GDI 抓屏仍然失败: {e2}"),
                                );
                                std::thread::sleep(Duration::from_millis(300));
                                Ok(None)
                            }
                        }
                    }
                }
            }
            Backend::Gdi(None) => unreachable!("GDI initialized above"),
        }
    }

    fn fallback_to_gdi(&mut self) -> Result<Option<Vec<u8>>, String> {
        let g = GdiCapturer::new(self.monitor_index)?;
        self.set_gdi(g);
        rcremote::info!("已降级为 GDI 采集");
        Ok(None)
    }

    fn try_restore_dxgi(&mut self) -> Result<Option<Vec<u8>>, String> {
        // Keep the GDI result for this tick until DXGI can supply a full frame.
        let mut d = DxgiCapturer::new(self.monitor_index)?;
        d.set_timeout_ms(self.grab_timeout_ms);
        if !d.grab_with_damage(false)? {
            return Ok(None);
        }
        let frame = d.take_frame();
        self.set_dxgi(d);
        rcremote::info!("已恢复 DXGI 采集");
        Ok(Some(frame))
    }

    pub fn switch_monitor(&mut self, index: usize) -> Result<(), String> {
        if !self.poll_desktop() {
            return Ok(());
        }
        if Self::prefers_dxgi(index, self.force_gdi) {
            if let Ok(d) = DxgiCapturer::new(index) {
                self.set_dxgi(d);
                return Ok(());
            }
        }
        if !self.poll_desktop() {
            return Ok(());
        }
        let g = GdiCapturer::new(index)?;
        self.set_gdi(g);
        Ok(())
    }

    pub fn display_changed(&mut self) {
        if let Backend::Dxgi(slot) = &mut self.inner {
            *slot = None;
            self.dxgi_failures = 0;
        } else {
            self.schedule_gdi_reprobe(Instant::now());
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self.inner {
            Backend::Dxgi(_) => "DXGI",
            Backend::Gdi(_) => "GDI",
        }
    }

    /// 按目标帧率调整抓屏等待上限
    ///
    /// 取帧间隔的一半：这样"等不到新画面"最多浪费半个帧周期，
    /// 不会因为一次超时把整帧挤掉。60fps → 8ms，30fps → 16ms。
    /// 上限 50ms 是给低帧率场景兜底，避免静止时线程空转烧 CPU。
    pub fn set_target_fps(&mut self, fps: u32) {
        let fps = fps.clamp(1, 240);
        let half_interval = 500 / fps;
        self.grab_timeout_ms = half_interval.clamp(2, 50);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_changes_coalesce_into_a_bounded_probe_window() {
        let mut cap = Capturer::uninitialized(0, false);
        cap.inner = Backend::Gdi(None);

        assert!(!cap.take_due_gdi_reprobe(Instant::now()));
        cap.display_changed();
        let (start, _) = cap.gdi_reprobe.unwrap();
        cap.display_changed();
        assert_eq!(cap.gdi_reprobe, Some((start, GDI_REPROBE_ATTEMPTS)));
        for index in 0..GDI_REPROBE_ATTEMPTS {
            let due = start + GDI_REPROBE_INTERVAL * u32::from(index);
            assert!(cap.take_due_gdi_reprobe(due));
            assert!(!cap.take_due_gdi_reprobe(due));
        }
        assert!(!cap.take_due_gdi_reprobe(start + Duration::from_secs(1)));
        assert!(!cap.needs_keyframe);
        assert!(matches!(cap.inner, Backend::Gdi(None)));

        cap.display_changed();
        assert!(cap.take_due_gdi_reprobe(Instant::now()));
    }

    #[test]
    fn observed_layout_changes_reopen_the_probe_window() {
        let mut cap = Capturer::uninitialized(0, false);
        cap.inner = Backend::Gdi(None);

        let now = Instant::now();
        cap.schedule_gdi_reprobe(now);
        assert!(cap.take_due_gdi_reprobe(now));
        assert!(!cap.take_due_gdi_reprobe(now));
    }

    #[test]
    fn forced_gdi_and_all_monitors_skip_dxgi_probes() {
        for (monitor, force_gdi) in [
            (0, true),
            (usize::from(rcremote::proto::ALL_MONITORS), false),
        ] {
            let mut cap = Capturer::uninitialized(monitor, force_gdi);
            assert!(matches!(cap.inner, Backend::Gdi(None)));
            cap.display_changed();
            cap.schedule_gdi_reprobe(Instant::now());
            assert!(cap.gdi_reprobe.is_none());
            assert!(!cap.take_due_gdi_reprobe(Instant::now()));

            cap.observe_desktop(false);
            cap.observe_desktop(true);
            assert!(matches!(cap.inner, Backend::Gdi(None)));
        }
    }

    #[test]
    fn desktop_interruption_is_retained_even_if_the_desktop_returns_between_stream_ticks() {
        let mut cap = Capturer::uninitialized(0, false);
        cap.inner = Backend::Gdi(None);
        cap.display_changed();
        assert!(cap.gdi_reprobe.is_some());
        cap.dxgi_failures = DXGI_RETRY - 1;
        cap.consecutive_failures = 2;
        cap.needs_keyframe = true;

        cap.observe_desktop(false);
        assert!(cap.desktop_unavailable());
        assert!(matches!(cap.inner, Backend::Dxgi(None)));
        assert_eq!(cap.dxgi_failures, 0);
        assert_eq!(cap.consecutive_failures, 0);
        assert!(cap.gdi_reprobe.is_none());
        assert!(!cap.needs_keyframe);

        cap.recover_retry_at = Instant::now() + Duration::from_secs(60);
        cap.observe_desktop(true);
        assert!(!cap.desktop_unavailable());
        assert!(cap.recovering);
        assert!(cap.recover_retry_at <= Instant::now());
        assert!(cap.take_desktop_interruption());
        assert!(!cap.take_desktop_interruption());
    }

    #[test]
    fn a_second_switch_during_gdi_recovery_is_reported_once() {
        let mut cap = Capturer::uninitialized(0, true);
        cap.observe_desktop(false);
        assert!(cap.take_desktop_interruption());

        cap.observe_desktop(false);
        assert!(!cap.take_desktop_interruption());
        cap.observe_desktop(true);
        cap.observe_desktop(false);

        assert!(cap.take_desktop_interruption());
        assert!(cap.recovering);
        assert!(matches!(cap.inner, Backend::Gdi(None)));
    }
}
