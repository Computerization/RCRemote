//! 统一采集接口：DXGI 优先，失败时**重建 DXGI**，只在其根本不可用时回退 GDI
//!
//! 重要经验（实测踩坑）：
//!   一旦 DXGI Desktop Duplication 成功激活，同进程再对屏幕 DC 做 GDI BitBlt
//!   会返回失败（空画面 / BitBlt failed）。因此"A 失败就切 B"的朴素回退是错的。
//!   正确策略：
//!     * DXGI 初始化失败（远程桌面会话/驱动不支持）→ 整场用 GDI
//!     * DXGI 运行中 access lost（分辨率变化/锁屏/UAC 桌面）→ 重建 DXGI，重试有限次
//!     * 重建仍失败才最终降级 GDI（此时已确认 DXGI 用不了）

#![cfg(windows)]

use crate::capture::GdiCapturer;
use crate::dxgi::DxgiCapturer;

const DXGI_RETRY: u32 = 5;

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
}

impl Capturer {
    pub fn new(monitor: usize) -> Result<Self, String> {
        Self::new_with(monitor, false)
    }

    pub fn new_with(monitor: usize, force_gdi: bool) -> Result<Self, String> {
        if !force_gdi {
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
                    });
                }
                Err(e) => {
                    rcremote::warn2!("DXGI 不可用（{e}），全程使用 GDI 采集");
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
        })
    }

    /// 抓一帧；Ok(None) 表示本轮无新内容
    pub fn grab(&mut self) -> Result<Option<Vec<u8>>, String> {
        match &mut self.inner {
            Backend::Dxgi(slot) => {
                if slot.is_none() {
                    // 尝试重建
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
                                rcremote::warn2!("DXGI 重建失败 {DXGI_RETRY} 次（{e}），降级 GDI");
                                return self.fallback_to_gdi();
                            }
                            std::thread::sleep(std::time::Duration::from_millis(200));
                            return Ok(None);
                        }
                    }
                }
                let d = slot.as_mut().unwrap();
                match d.grab() {
                    Ok(true) => Ok(Some(d.frame().to_vec())),
                    Ok(false) => Ok(None),
                    Err(e) => {
                        // access lost：先置空，下轮重建
                        rcremote::warn2!("DXGI 采集中断: {e}，准备重建");
                        *slot = None;
                        Ok(None)
                    }
                }
            }
            Backend::Gdi(g) => match g.grab() {
                Ok(d) => Ok(Some(d.to_vec())),
                Err(e) => {
                    rcremote::warn2!("GDI 抓屏失败({e})，重建采集资源");
                    g.reinit()?;
                    let d = g.grab()?;
                    Ok(Some(d.to_vec()))
                }
            },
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
        if !self.force_gdi {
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
        let mut g = GdiCapturer::new(index)?;
        g.switch_monitor(index)?;
        self.width = g.width;
        self.height = g.height;
        self.stride = g.stride;
        self.origin = g.origin;
        self.monitor_index = g.monitor_index;
        self.inner = Backend::Gdi(g);
        self.needs_keyframe = true;
        Ok(())
    }

    pub fn backend_name(&self) -> &'static str {
        match self.inner {
            Backend::Dxgi(_) => "DXGI",
            Backend::Gdi(_) => "GDI",
        }
    }
}
