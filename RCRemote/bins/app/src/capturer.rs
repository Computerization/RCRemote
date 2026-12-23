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
use crate::dxgi::{AcquisitionCounts, DxgiCapturer, GrabError as DxgiGrabError};
use std::time::{Duration, Instant};

const DXGI_RETRY: u32 = 8;
const GDI_REPROBE_ATTEMPTS: u8 = 3;
const GDI_REPROBE_INTERVAL: Duration = Duration::from_millis(125);
// Overlapping sessions can temporarily exhaust Desktop Duplication. The
// older owner may leave long after the short display-change probe burst.
const REPROBE_INITIAL: Duration = Duration::from_secs(1);
const REPROBE_MAX: Duration = Duration::from_secs(30);
const LOG_INTERVAL: Duration = Duration::from_secs(2);

enum Backend {
    Dxgi(Option<DxgiCapturer>),
    Gdi(Option<GdiCapturer>),
}

#[derive(Debug, PartialEq)]
pub(crate) enum Captured {
    Pixels(Vec<u8>),
    // Borrow the current texture from the capturer only during synchronous encode.
    Texture,
}

enum Grab {
    Frame(Captured),
    Idle,
    Failed,
}

pub struct Capturer {
    inner: Backend,
    window: Option<crate::window_capture::Stream>,
    pub(crate) window_surface: Option<crate::window_capture::Window>,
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
    fallback_retry: Option<(Instant, Duration)>,
    /// 供调用方识别本轮无画面是故障还是空闲。空闲轮显示 0。
    pub consecutive_failures: u32,
    failure_streak: u32,
    /// DXGI 单次等待超时（毫秒）。由上层按目标帧率设置：
    /// 必须明显小于帧间隔，否则一次超时直接吃掉两帧。
    grab_timeout_ms: u32,
    last_log: Instant,
    desktop_unavailable: bool,
    desktop_interrupted: bool,
    recovering: bool,
    recover_retry_at: Instant,
    /// 上一轮是否在用 UAC 安全桌面桥接帧（用于进出安全桌面时强制关键帧）。
    secure_streaming: bool,
    secure_generation: u64,
}

impl Capturer {
    fn prefers_dxgi(monitor: usize, force_gdi: bool) -> bool {
        // Pre-login hosting captures the Winlogon desktop, which DXGI Desktop
        // Duplication cannot duplicate; only GDI BitBlt reaches it.
        !force_gdi
            && !crate::server::is_prelogin()
            && monitor != usize::from(rcremote::proto::ALL_MONITORS)
    }

    fn uninitialized(monitor: usize, force_gdi: bool) -> Self {
        Self {
            window: None,
            window_surface: None,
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
            fallback_retry: None,
            consecutive_failures: 0,
            failure_streak: 0,
            grab_timeout_ms: 30,
            last_log: Instant::now(),
            desktop_unavailable: false,
            desktop_interrupted: false,
            recovering: false,
            recover_retry_at: Instant::now(),
            secure_streaming: false,
            secure_generation: 0,
        }
    }

    pub fn new_with(monitor: usize, force_gdi: bool) -> Result<Self, String> {
        let mut cap = Self::uninitialized(monitor, force_gdi);
        if !cap.poll_desktop() || crate::secure_desktop::secure_active() {
            return Ok(cap);
        }
        if matches!(cap.inner, Backend::Dxgi(_)) {
            for attempt in 1..=3 {
                match DxgiCapturer::new(monitor) {
                    Ok(d) => {
                        rcremote::info!(
                            "采集后端: DXGI Desktop Duplication ({}x{})",
                            d.width,
                            d.height
                        );
                        cap.set_dxgi(d);
                        return Ok(cap);
                    }
                    Err(e) => {
                        if !cap.poll_desktop() || crate::secure_desktop::secure_active() {
                            return Ok(cap);
                        }
                        if attempt == 3 {
                            rcremote::warn2!("DXGI 不可用（{e}），改用 GDI 采集");
                        } else {
                            std::thread::sleep(Duration::from_millis(250));
                        }
                    }
                }
                if !cap.poll_desktop() || crate::secure_desktop::secure_active() {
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
        (
            self.width,
            self.height,
            self.stride,
            self.origin,
            self.monitor_index,
        ) = (d.width, d.height, d.stride, d.origin, d.monitor_index);
        self.inner = Backend::Dxgi(Some(d));
        self.needs_keyframe = true;
        self.gdi_reprobe = None;
        self.fallback_retry = None;
    }

    fn set_gdi(&mut self, g: GdiCapturer) {
        (
            self.width,
            self.height,
            self.stride,
            self.origin,
            self.monitor_index,
        ) = (g.width, g.height, g.stride, g.origin, g.monitor_index);
        self.inner = Backend::Gdi(Some(g));
        self.needs_keyframe = true;
        self.gdi_reprobe = None;
        self.start_fallback_retry(Instant::now());
    }

    pub fn poll_desktop(&mut self) -> bool {
        // UAC 安全桌面：普通桌面不可采集，但 SYSTEM 桥接正在回传安全桌面画面，
        // 对上层视为"桌面可用"，让推流与恢复流程继续走关键帧/确认链路。
        if crate::secure_desktop::secure_active() {
            self.observe_desktop(true);
            return true;
        }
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

    pub(crate) fn take_dxgi_acquisitions(&mut self) -> AcquisitionCounts {
        match &mut self.inner {
            Backend::Dxgi(Some(dxgi)) => dxgi.take_acquisition_counts(),
            _ => AcquisitionCounts::default(),
        }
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
        self.interrupt_capture();
    }

    pub(crate) fn interrupt_capture(&mut self) {
        if let Some(window) = &mut self.window {
            window.suspend();
            self.window_surface = None;
        }
        self.inner = if Self::prefers_dxgi(self.monitor_index, self.force_gdi) {
            Backend::Dxgi(None)
        } else {
            Backend::Gdi(None)
        };
        self.desktop_interrupted = true;
        self.recovering = true;
        self.recover_retry_at = Instant::now();
        self.needs_keyframe = false;
        self.dxgi_failures = 0;
        self.gdi_reprobe = None;
        self.fallback_retry = None;
        self.consecutive_failures = 0;
        self.failure_streak = 0;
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

    fn start_fallback_retry(&mut self, now: Instant) {
        self.fallback_retry = self
            .is_gdi_fallback()
            .then_some((now + REPROBE_INITIAL, REPROBE_INITIAL));
    }

    fn take_due_gdi_reprobe(&mut self, now: Instant) -> bool {
        if !self.is_gdi_fallback() {
            return false;
        }
        if self.gdi_reprobe.is_none() {
            let Some((due, delay)) = self.fallback_retry else {
                return false;
            };
            if now < due {
                return false;
            }
            let delay = (delay * 2).min(REPROBE_MAX);
            self.fallback_retry = Some((now + delay, delay));
            return true;
        }
        let Some((due, attempts)) = self.gdi_reprobe else {
            return false;
        };
        if now < due {
            return false;
        }
        if attempts == 1 && self.fallback_retry.is_some() {
            self.start_fallback_retry(now);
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
    pub(crate) fn grab_stream(&mut self, collect_damage: bool, gpu: bool) -> Result<Option<Captured>, String> {
        if let Some(window) = &mut self.window {
            if crate::secure_desktop::secure_active() || !is_input_desktop().unwrap_or(false) {
                window.suspend();
                self.window_surface = None;
                return Ok(None);
            }
            let Some(frame) = window.grab()? else { return Ok(None) };
            let width = frame.bounds.right - frame.bounds.left;
            let height = frame.bounds.bottom - frame.bounds.top;
            self.needs_keyframe |= self.window_surface != Some(frame.window)
                || (self.width, self.height) != (width, height);
            self.window_surface = Some(frame.window);
            self.width = width;
            self.height = height;
            self.stride = width as usize * 4;
            self.origin = (frame.bounds.left, frame.bounds.top);
            return Ok(Some(Captured::Pixels(frame.data)));
        }
        // UAC 安全桌面：绕过 DXGI/GDI，直接用 SYSTEM 桥接回传的整屏帧裁剪到本监视器。
        if crate::secure_desktop::secure_active() {
            return self.grab_secure();
        }
        if self.secure_streaming {
            // 刚离开安全桌面：强制一帧关键帧，让主控端从安全画面切回普通桌面。
            self.secure_streaming = false;
            // The previous duplication may have survived a brief desktop switch
            // without an access-lost error. Never reuse its pre-lock texture.
            self.display_changed();
            self.needs_keyframe = true;
        }
        if !self.poll_desktop() || (self.recovering && Instant::now() < self.recover_retry_at) {
            self.consecutive_failures = 0;
            return Ok(None);
        }
        // GDI updates the capture rectangle when it rebuilds after a layout change.
        let was_gdi_fallback = self.is_gdi_fallback();
        let old_layout = (self.origin, self.width, self.height);
        let mut r = self.grab_inner(collect_damage, gpu);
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
                Ok(Some(frame)) => r = Ok(Grab::Frame(Captured::Pixels(frame))),
                Ok(None) => {}
                Err(e) => Self::throttle(&mut self.last_log, format!("DXGI 恢复尝试失败: {e}")),
            }
            if !self.poll_desktop() {
                return Ok(None);
            }
        }
        self.finish_grab(r)
    }

    /// 用 SYSTEM 桥接回传的安全桌面整屏帧，裁剪出本监视器区域。
    /// 几何与正常采集保持一致，主控端输入映射无需改动。
    fn grab_secure(&mut self) -> Result<Option<Captured>, String> {
        let Some(frame) = crate::secure_desktop::take_frame(&mut self.secure_generation) else {
            return Ok(None);
        };
        if frame.width <= 0 || frame.height <= 0 || frame.pixels.is_empty() {
            return Ok(None);
        }
        let all_monitors = self.monitor_index == usize::from(rcremote::proto::ALL_MONITORS);
        let (mx, my, mw, mh) = if all_monitors {
            (frame.origin.0, frame.origin.1, frame.width, frame.height)
        } else {
            self.secure_monitor_rect()
        };
        if mw <= 0 || mh <= 0 {
            return Ok(None);
        }
        // 监视器矩形换算到安全帧局部坐标并裁剪到帧边界。
        let left = (mx - frame.origin.0).clamp(0, frame.width);
        let top = (my - frame.origin.1).clamp(0, frame.height);
        let right = (mx + mw - frame.origin.0).clamp(0, frame.width);
        let bottom = (my + mh - frame.origin.1).clamp(0, frame.height);
        let cw = right - left;
        let ch = bottom - top;
        if cw <= 0 || ch <= 0 {
            return Ok(None);
        }
        let geometry_changed =
            self.origin != (mx, my) || self.width != cw || self.height != ch;
        let pixels = if all_monitors && cw == frame.width && ch == frame.height {
            frame.pixels.clone()
        } else {
            let out_stride = cw as usize * 4;
            let mut out = vec![0u8; out_stride * ch as usize];
            let row_len = cw as usize * 4;
            for row in 0..ch as usize {
                let src = (top as usize + row) * frame.stride + left as usize * 4;
                let dst = row * out_stride;
                if src + row_len <= frame.pixels.len() {
                    out[dst..dst + row_len].copy_from_slice(&frame.pixels[src..src + row_len]);
                }
            }
            out
        };
        self.origin = (mx, my);
        self.width = cw;
        self.height = ch;
        self.stride = cw as usize * 4;
        if !self.secure_streaming || geometry_changed {
            self.needs_keyframe = true;
        }
        self.secure_streaming = true;
        self.recovering = false;
        self.consecutive_failures = 0;
        self.failure_streak = 0;
        Ok(Some(Captured::Pixels(pixels)))
    }

    /// 本监视器在虚拟屏幕中的矩形；几何未初始化时回退到枚举/整屏。
    fn secure_monitor_rect(&self) -> (i32, i32, i32, i32) {
        if self.width > 0 && self.height > 0 {
            return (self.origin.0, self.origin.1, self.width, self.height);
        }
        let infos = crate::capture::enumerate_monitor_infos();
        if let Some(info) = infos.get(self.monitor_index) {
            (info.x, info.y, info.width, info.height)
        } else {
            crate::capture::virtual_bounds()
        }
    }

    fn finish_grab(&mut self, result: Result<Grab, String>) -> Result<Option<Captured>, String> {
        match result {
            Ok(Grab::Frame(frame)) => {
                self.recovering = false;
                self.dxgi_failures = 0;
                self.failure_streak = 0;
                self.consecutive_failures = 0;
                Ok(Some(frame))
            }
            Ok(Grab::Idle) => {
                self.consecutive_failures = 0;
                Ok(None)
            }
            failure => {
                self.failure_streak = self.failure_streak.saturating_add(1);
                self.consecutive_failures = self.failure_streak;
                if self.recovering {
                    if let Err(e) = failure {
                        Self::throttle(&mut self.last_log, format!("桌面采集恢复中: {e}"));
                    }
                    self.recover_retry_at = Instant::now() + Duration::from_millis(300);
                    return Ok(None);
                }
                failure.map(|_| None)
            }
        }
    }

    pub(crate) fn texture(&self) -> Option<&windows::Win32::Graphics::Direct3D11::ID3D11Texture2D> {
        match &self.inner {
            Backend::Dxgi(Some(d)) => d.texture(),
            _ => None,
        }
    }

    /// 本次抓帧相对前一次成功采集的更新范围，坐标为采集纹理像素。
    /// 每项为 [left, top, right, bottom]，右、下边界不包含在内。
    /// 仅在 `grab_stream(true, false)` 返回新帧后才可能有更新范围。
    pub fn damage(&self) -> Option<&[[i32; 4]]> {
        match &self.inner {
            Backend::Dxgi(Some(d)) => d.damage(),
            _ => None,
        }
    }

    /// 把用完的缓冲还回来复用，避免下一帧重新分配（4K 一次 33MB）
    pub fn recycle(&mut self, buf: Vec<u8>) {
        if let Some(window) = &mut self.window {
            window.recycle(buf);
            return;
        }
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

    fn grab_inner(&mut self, collect_damage: bool, gpu: bool) -> Result<Grab, String> {
        match self.inner {
            Backend::Dxgi(None) => match DxgiCapturer::new(self.monitor_index) {
                Ok(d) => {
                    self.set_dxgi(d);
                    rcremote::info!("DXGI 已重建");
                }
                Err(e) => {
                    let result = self.dxgi_failed("重建", e);
                    if matches!(result, Ok(Grab::Failed))
                        && !self.recovering
                        && !self.is_gdi_fallback()
                    {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    return result;
                }
            },
            Backend::Gdi(None) => self.set_gdi(GdiCapturer::new(self.monitor_index)?),
            _ => {}
        }
        match &mut self.inner {
            Backend::Dxgi(Some(d)) => {
                // 让 DXGI 的等待时间跟着当前帧率走，避免一次超时吃掉多帧
                d.set_timeout_ms(self.grab_timeout_ms);
                match d.grab_stream(collect_damage, gpu) {
                    Ok(true) if d.texture().is_some() => Ok(Grab::Frame(Captured::Texture)),
                    Ok(true) => Ok(Grab::Frame(Captured::Pixels(d.take_frame()))),
                    Ok(false) => Ok(Grab::Idle),
                    Err(DxgiGrabError::Capture(e)) => self.dxgi_failed("采集", e),
                    Err(DxgiGrabError::Readback(e)) => self.dxgi_failed("读回", e),
                }
            }
            Backend::Gdi(Some(g)) => {
                // 推流可用上一次像素响应网络恢复、关键帧和编码器尾部补帧。
                let force_frame =
                    self.needs_keyframe || self.recovering || self.failure_streak != 0;
                match g.grab_changed(force_frame) {
                    Ok(true) => Ok(Grab::Frame(Captured::Pixels(std::mem::take(&mut g.buf)))),
                    Ok(false) => Ok(Grab::Idle),
                    Err(e) => {
                        Self::throttle(
                            &mut self.last_log,
                            format!("GDI 抓屏失败({e})，重建采集资源"),
                        );
                        if g.reinit().is_err() {
                            // 重建都失败就当作"本轮没拿到画面"，让上层按失败计数处理，
                            // 而不是在这里无限重试刷屏。
                            std::thread::sleep(Duration::from_millis(300));
                            return Ok(Grab::Failed);
                        }
                        self.width = g.width;
                        self.height = g.height;
                        self.stride = g.stride;
                        self.origin = g.origin;
                        self.needs_keyframe = true;
                        match g.grab() {
                            Ok(_) => Ok(Grab::Frame(Captured::Pixels(std::mem::take(&mut g.buf)))),
                            Err(e2) => {
                                Self::throttle(
                                    &mut self.last_log,
                                    format!("GDI 抓屏仍然失败: {e2}"),
                                );
                                std::thread::sleep(Duration::from_millis(300));
                                Ok(Grab::Failed)
                            }
                        }
                    }
                }
            }
            _ => unreachable!("capture backend initialized above"),
        }
    }

    pub(crate) fn recover_silent_dxgi(&mut self) -> bool {
        if !matches!(self.inner, Backend::Dxgi(Some(_)))
            || self.secure_streaming || crate::secure_desktop::secure_active()
            || !is_input_desktop().unwrap_or(false)
        {
            return false;
        }
        // Release duplication before BitBlt. Never transmit this probe frame.
        self.inner = Backend::Dxgi(None);
        self.needs_keyframe = true;
        let Ok(mut gdi) = GdiCapturer::new(self.monitor_index) else { return false };
        if gdi.grab().is_err() || !is_input_desktop().unwrap_or(false)
            || crate::secure_desktop::secure_active()
        {
            return false;
        }
        self.set_gdi(gdi);
        true
    }

    fn dxgi_failed(&mut self, stage: &str, error: String) -> Result<Grab, String> {
        // 先释放 DXGI 资源，GDI 才能取得屏幕 DC。
        self.inner = Backend::Dxgi(None);
        if !self.poll_desktop() {
            return Ok(Grab::Idle);
        }
        if self.count_dxgi_failure() {
            Self::throttle(
                &mut self.last_log,
                format!(
                    "DXGI 连续失败 {} 次（{stage}: {error}），降级 GDI",
                    self.dxgi_failures
                ),
            );
            self.inner = Backend::Gdi(None);
            self.set_gdi(GdiCapturer::new(self.monitor_index)?);
            rcremote::info!("已降级为 GDI 采集");
        } else {
            Self::throttle(
                &mut self.last_log,
                format!("DXGI {stage}失败（{error}），准备重建"),
            );
        }
        Ok(Grab::Failed)
    }

    fn count_dxgi_failure(&mut self) -> bool {
        self.dxgi_failures = self.dxgi_failures.saturating_add(1);
        self.dxgi_failures >= DXGI_RETRY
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
                self.dxgi_failures = 0;
                return Ok(());
            }
        }
        if !self.poll_desktop() {
            return Ok(());
        }
        let g = GdiCapturer::new(index)?;
        self.set_gdi(g);
        self.dxgi_failures = 0;
        Ok(())
    }

    pub fn display_changed(&mut self) {
        match &mut self.inner {
            Backend::Dxgi(slot) => {
                *slot = None;
                self.dxgi_failures = 0;
            }
            Backend::Gdi(g) => {
                if let Some(g) = g {
                    g.display_changed();
                }
                self.schedule_gdi_reprobe(Instant::now());
            }
        }
    }

    pub fn backend_name(&self) -> &'static str {
        if self.window.is_some() {
            return "WGC";
        }
        if self.secure_streaming {
            return "Winlogon";
        }
        match self.inner {
            Backend::Dxgi(_) => "DXGI",
            Backend::Gdi(_) => "GDI",
        }
    }

    pub(crate) fn select_window(&mut self, target: Option<crate::window_capture::Window>) {
        let desktop_interrupted = self.desktop_interrupted;
        self.interrupt_capture();
        self.desktop_interrupted = desktop_interrupted;
        self.window = target.map(crate::window_capture::Stream::new);
        self.window_surface = None;
        self.needs_keyframe = true;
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
    fn only_a_valid_frame_clears_dxgi_failures_during_rebuilds() {
        let mut cap = Capturer::uninitialized(0, false);
        for i in 1..=DXGI_RETRY {
            assert_eq!(cap.count_dxgi_failure(), i == DXGI_RETRY);
            assert_eq!(cap.finish_grab(Ok(Grab::Failed)).unwrap(), None);
            assert_eq!(cap.consecutive_failures, i);
            assert_eq!(cap.finish_grab(Ok(Grab::Idle)).unwrap(), None);
            assert_eq!(cap.consecutive_failures, 0);
            assert_eq!(cap.dxgi_failures, i);
        }
        assert_eq!(
            cap.finish_grab(Ok(Grab::Frame(Captured::Pixels(vec![1])))).unwrap(),
            Some(Captured::Pixels(vec![1]))
        );
        assert_eq!(cap.dxgi_failures, 0);
        assert_eq!(cap.consecutive_failures, 0);
        assert!(!cap.count_dxgi_failure());
        assert_eq!(cap.finish_grab(Ok(Grab::Failed)).unwrap(), None);
        assert_eq!(cap.consecutive_failures, 1);
    }

    #[test]
    fn desktop_recovery_counts_failures_and_waits_for_a_frame() {
        let mut cap = Capturer::uninitialized(0, true);
        cap.observe_desktop(false);
        cap.observe_desktop(true);
        assert_eq!(cap.finish_grab(Err("rebuild failed".into())).unwrap(), None);
        assert_eq!(cap.consecutive_failures, 1);
        assert!(cap.recover_retry_at > Instant::now());
        assert_eq!(cap.finish_grab(Ok(Grab::Idle)).unwrap(), None);
        assert!(cap.recovering);
        assert_eq!(cap.finish_grab(Ok(Grab::Failed)).unwrap(), None);
        assert_eq!(cap.consecutive_failures, 2);
        assert_eq!(
            cap.finish_grab(Ok(Grab::Frame(Captured::Pixels(vec![1])))).unwrap(),
            Some(Captured::Pixels(vec![1]))
        );
        assert!(!cap.recovering);
        assert_eq!(cap.consecutive_failures, 0);
    }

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
    #[ignore = "requires an unlocked Windows desktop and an available DXGI output"]
    fn live_first_frame_fallback_works_while_recovering_after_lock() {
        let mut cap = Capturer::uninitialized(0, false);
        cap.observe_desktop(false);
        cap.observe_desktop(true);
        cap.set_dxgi(DxgiCapturer::new(0).unwrap());
        assert!(cap.recovering && cap.needs_keyframe);
        assert!(cap.recover_silent_dxgi());
        assert!(matches!(cap.grab_stream(false, false), Ok(Some(Captured::Pixels(_)))));
        assert!(!cap.recovering && cap.needs_keyframe);
    }

    #[test]
    #[ignore = "requires an unlocked Windows desktop and an available DXGI output"]
    fn live_silent_dxgi_recovery_starts_a_fresh_frame() {
        let mut cap = Capturer::new_with(0, false).unwrap();
        assert_eq!(cap.backend_name(), "DXGI");
        cap.needs_keyframe = false;
        assert!(cap.recover_silent_dxgi());
        assert!(cap.needs_keyframe && cap.fallback_retry.is_some());
        assert_eq!(cap.backend_name(), "GDI");
        assert!(matches!(cap.grab_stream(false, false), Ok(Some(Captured::Pixels(_)))));
    }

    #[test]
    #[ignore = "requires an unlocked Windows desktop and an available DXGI output"]
    fn live_gdi_fallback_recovers_after_duplicate_owner_exits() {
        // Keep all pixels in memory; this does not start a network listener.
        let owner = DxgiCapturer::new(0).unwrap();
        let mut cap = Capturer::uninitialized(0, false);
        cap.set_gdi(GdiCapturer::new(0).unwrap());
        cap.set_target_fps(60);
        let start = Instant::now();
        let mut owner = Some(owner);
        let mut gdi_calls = 0;
        let mut gdi_elapsed = Duration::ZERO;
        while start.elapsed() < Duration::from_secs(10) {
            if start.elapsed() >= Duration::from_millis(1500) {
                drop(owner.take());
            }
            let tick = Instant::now();
            let frame = cap.grab_stream(false, false).unwrap().map(|f| match f {
                Captured::Pixels(data) => data,
                Captured::Texture => panic!("CPU capture requested"),
            });
            if cap.backend_name() == "DXGI" {
                assert!(cap.needs_keyframe);
                assert!(cap.fallback_retry.is_none());
                assert_eq!(frame.unwrap().len(), cap.stride * cap.height as usize);
                println!(
                    "DXGI restored at {}ms, {}x{}, GDI calls={gdi_calls} total_ms={}",
                    start.elapsed().as_millis(),
                    cap.width,
                    cap.height,
                    gdi_elapsed.as_millis()
                );
                return;
            }
            gdi_elapsed += tick.elapsed();
            gdi_calls += 1;
            if let Some(data) = frame {
                cap.recycle(data);
                cap.needs_keyframe = false;
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        panic!("DXGI did not deliver a recovery frame");
    }

    #[test]
    fn overlapping_session_fallback_retries_without_a_display_change() {
        let mut cap = Capturer::uninitialized(0, false);
        cap.inner = Backend::Gdi(None);
        let start = Instant::now();
        cap.start_fallback_retry(start);
        for seconds in [1, 3, 7, 15, 31, 61, 91] {
            let due = start + Duration::from_secs(seconds);
            assert!(!cap.take_due_gdi_reprobe(due - Duration::from_millis(1)));
            assert!(cap.take_due_gdi_reprobe(due));
            assert!(!cap.take_due_gdi_reprobe(due));
        }
        cap.interrupt_capture();
        assert!(cap.fallback_retry.is_none());
    }

    #[test]
    fn forced_gdi_and_all_monitors_skip_dxgi_probes() {
        for (monitor, force_gdi) in [
            (0, true),
            (usize::from(rcremote::proto::ALL_MONITORS), false),
        ] {
            let mut cap = Capturer::uninitialized(monitor, force_gdi);
            assert!(matches!(cap.inner, Backend::Gdi(None)));
            cap.start_fallback_retry(Instant::now());
            assert!(cap.fallback_retry.is_none());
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
