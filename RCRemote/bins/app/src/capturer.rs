//! 统一采集接口：DXGI 优先，失败时**重建 DXGI**，只在其根本不可用时回退 GDI
//!
//! 重要经验（实测踩坑）：
//!   1. 一旦 DXGI Desktop Duplication 成功激活，同进程再对屏幕 DC 做 GDI BitBlt
//!      会返回失败（`BitBlt failed`）。因此"A 失败就切 B"的朴素回退是错的。
//!   2. `DuplicateOutput` 返回 `E_ACCESSDENIED (0x80070005)` 的常见原因是
//!      **另一个进程正持有桌面复制**（模拟器、录屏软件、上一个没退干净的自己）。
//!      这属于"稍后就好"的临时状态，重试能成功，不该立刻降级 GDI。
//!   3. 采集连续失败时必须做两件事：日志限流（否则一秒刷十几行把日志打爆）
//!      和向调用方暴露失败次数（让上层能通知客户端，而不是让用户对着黑屏猜）。

#![cfg(windows)]

use crate::capture::GdiCapturer;
use crate::dxgi::DxgiCapturer;
use std::time::{Duration, Instant};

const DXGI_RETRY: u32 = 8;
const LOG_INTERVAL: Duration = Duration::from_secs(2);

pub enum Backend {
    Dxgi(Option<DxgiCapturer>),
    Gdi(GdiCapturer),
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
    /// 连续抓屏失败次数（成功一次就清零）
    pub consecutive_failures: u32,
    /// DXGI 单次等待超时（毫秒）。由上层按目标帧率设置：
    /// 必须明显小于帧间隔，否则一次超时直接吃掉两帧。
    grab_timeout_ms: u32,
    last_log: Instant,
}

impl Capturer {
    pub fn new_with(monitor: usize, force_gdi: bool) -> Result<Self, String> {
        if !force_gdi {
            // 桌面复制被他人占用是暂时的，启动阶段也重试几轮再决定降级
            for attempt in 1..=3 {
                match DxgiCapturer::new(monitor) {
                    Ok(d) => {
                        let (w, h, stride, origin, mi) =
                            (d.width, d.height, d.stride, d.origin, d.monitor_index);
                        rcremote::info!("采集后端: DXGI Desktop Duplication ({w}x{h})");
                        return Ok(Capturer {
                            inner: Backend::Dxgi(Some(d)),
                            width: w,
                            height: h,
                            stride,
                            origin,
                            monitor_index: mi,
                            needs_keyframe: true,
                            dxgi_failures: 0,
                            force_gdi: false,
                            consecutive_failures: 0,
                            grab_timeout_ms: 30,
                            last_log: Instant::now(),
                        });
                    }
                    Err(e) => {
                        if attempt == 3 {
                            rcremote::warn2!("DXGI 不可用（{e}），改用 GDI 采集");
                        } else {
                            std::thread::sleep(Duration::from_millis(250));
                        }
                    }
                }
            }
        } else {
            rcremote::info!("按启动参数强制使用 GDI 采集");
        }
        let g = GdiCapturer::new(monitor)?;
        let (w, h, stride, origin, mi) = (g.width, g.height, g.stride, g.origin, g.monitor_index);
        rcremote::info!("采集后端: GDI BitBlt ({w}x{h})");
        Ok(Capturer {
            inner: Backend::Gdi(g),
            width: w,
            height: h,
            stride,
            origin,
            monitor_index: mi,
            needs_keyframe: true,
            dxgi_failures: 0,
            force_gdi: true,
            consecutive_failures: 0,
            grab_timeout_ms: 30,
            last_log: Instant::now(),
        })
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
        let r = self.grab_inner(collect_damage);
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
            Backend::Gdi(g) => {
                if buf.len() == self.stride * self.height as usize {
                    g.buf = buf;
                }
            }
        }
    }

    fn grab_inner(&mut self, collect_damage: bool) -> Result<Option<Vec<u8>>, String> {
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
            Backend::Gdi(g) => {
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
        }
    }

    fn fallback_to_gdi(&mut self) -> Result<Option<Vec<u8>>, String> {
        let g = GdiCapturer::new(self.monitor_index)?;
        self.width = g.width;
        self.height = g.height;
        self.stride = g.stride;
        self.origin = g.origin;
        self.needs_keyframe = true;
        self.force_gdi = true;
        self.inner = Backend::Gdi(g);
        rcremote::info!("已降级为 GDI 采集");
        Ok(None)
    }

    pub fn switch_monitor(&mut self, index: usize) -> Result<(), String> {
        if !self.force_gdi && index != usize::from(rcremote::proto::ALL_MONITORS) {
            if let Ok(d) = DxgiCapturer::new(index) {
                self.width = d.width;
                self.height = d.height;
                self.stride = d.stride;
                self.origin = d.origin;
                self.monitor_index = d.monitor_index;
                self.inner = Backend::Dxgi(Some(d));
                self.needs_keyframe = true;
                self.dxgi_failures = 0;
                return Ok(());
            }
        }
        let g = GdiCapturer::new(index)?;
        self.width = g.width;
        self.height = g.height;
        self.stride = g.stride;
        self.origin = g.origin;
        self.monitor_index = g.monitor_index;
        self.inner = Backend::Gdi(g);
        self.needs_keyframe = true;
        Ok(())
    }

    pub fn display_changed(&mut self) {
        if let Backend::Dxgi(slot) = &mut self.inner {
            *slot = None;
            self.dxgi_failures = 0;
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
