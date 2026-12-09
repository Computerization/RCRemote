//! 屏幕采集：GDI BitBlt（兼容性最好，支持所有 Windows 版本与多显示器）
//!
//! 性能优化（避免常见 bug）：
//! * 复用 HDC / HBITMAP，不每帧重建
//! * BitBlt 写入自顶向下的 32 位 DIB，再复制到可回收的帧 Vec
//! * 支持多显示器热切换

#![cfg(windows)]

use std::ptr::NonNull;
use std::time::{Duration, Instant};

pub fn virtual_bounds() -> (i32, i32, i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::StationsAndDesktops::{
    GetThreadDesktop, GetUserObjectInformationW, UOI_IO,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
};

/// Check the thread's assigned desktop without opening the active desktop.
pub(crate) fn is_input_desktop() -> windows::core::Result<bool> {
    unsafe {
        let desktop = GetThreadDesktop(GetCurrentThreadId())?;
        let mut receiving_input = BOOL::default();
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_IO,
            Some((&mut receiving_input as *mut BOOL).cast()),
            std::mem::size_of::<BOOL>() as u32,
            None,
        )?;
        Ok(receiving_input.as_bool())
    }
}

pub struct MonitorInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

#[repr(C)]
struct MonitorInfoExLocal {
    cb_size: u32,
    rc_monitor: RECT,
    rc_work: RECT,
    dw_flags: u32,
    sz_device: [u16; 32],
}

pub fn enumerate_monitors() -> Vec<(String, i32, i32)> {
    enumerate_monitor_infos()
        .into_iter()
        .map(|m| (m.name, m.width, m.height))
        .collect()
}

pub fn enumerate_monitor_infos() -> Vec<MonitorInfo> {
    let mut list: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(monitor_enum_proc),
            LPARAM(&mut list as *mut _ as isize),
        );
    }
    if list.is_empty() {
        unsafe {
            let dc = GetDC(None);
            if !dc.is_invalid() {
                let w = GetDeviceCaps(dc, HORZRES);
                let h = GetDeviceCaps(dc, VERTRES);
                let _ = ReleaseDC(None, dc);
                list.push(MonitorInfo {
                    name: "\\\\.\\DISPLAY1".to_string(),
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                    primary: true,
                });
            }
        }
    }
    list
}

unsafe extern "system" fn monitor_enum_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let list = &mut *(data.0 as *mut Vec<MonitorInfo>);
    let mut mi = MonitorInfoExLocal {
        cb_size: std::mem::size_of::<MonitorInfoExLocal>() as u32,
        rc_monitor: RECT::default(),
        rc_work: RECT::default(),
        dw_flags: 0,
        sz_device: [0; 32],
    };
    if GetMonitorInfoW(hmon, &mut mi as *mut _ as *mut MONITORINFO).as_bool() {
        let end = mi
            .sz_device
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(mi.sz_device.len());
        let name = String::from_utf16_lossy(&mi.sz_device[..end]);
        list.push(MonitorInfo {
            name,
            x: mi.rc_monitor.left,
            y: mi.rc_monitor.top,
            width: mi.rc_monitor.right - mi.rc_monitor.left,
            height: mi.rc_monitor.bottom - mi.rc_monitor.top,
            primary: mi.dw_flags & 1 != 0,
        });
    }
    BOOL(1)
}

/// 采集器：复用 GDI 资源
pub struct GdiCapturer {
    hdc_screen: HDC,
    hdc_mem: HDC,
    bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    dib_pixels: Option<(NonNull<u8>, usize)>,
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    pub buf: Vec<u8>,
    pub origin: (i32, i32),
    pub monitor_index: usize,
    last_geometry_check: Instant,
}

unsafe impl Send for GdiCapturer {}

fn geometry(monitor_index: usize) -> Result<(i32, i32, i32, i32), String> {
    if monitor_index == usize::from(rcremote::proto::ALL_MONITORS) {
        let (x, y, w, h) = virtual_bounds();
        if w <= 0
            || h <= 0
            || w > 16384
            || h > 16384
            || w as usize * h as usize > rcremote::assembler::MAX_FRAME_PIXELS
        {
            return Err("全部屏幕的合计分辨率超出采集范围".into());
        }
        return Ok((x, y, w, h));
    }
    let monitors = enumerate_monitor_infos();
    let monitor = monitors.get(monitor_index).ok_or("no monitor")?;
    Ok((
        monitor.x,
        monitor.y,
        monitor.width.max(1),
        monitor.height.max(1),
    ))
}

impl GdiCapturer {
    pub fn new(monitor_index: usize) -> Result<Self, String> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let mut cap = GdiCapturer {
            hdc_screen: HDC::default(),
            hdc_mem: HDC::default(),
            bmp: HBITMAP::default(),
            old_bmp: HGDIOBJ::default(),
            dib_pixels: None,
            width: 0,
            height: 0,
            stride: 0,
            buf: Vec::new(),
            origin: (0, 0),
            monitor_index,
            last_geometry_check: Instant::now(),
        };
        cap.reinit()?;
        Ok(cap)
    }

    unsafe fn alloc(&mut self, (x, y, width, height): (i32, i32, i32, i32)) -> Result<(), String> {
        // 32 位 DIB 的每行本身就满足 DWORD 对齐。
        let stride = (width as usize)
            .checked_mul(4)
            .ok_or("GDI frame too large")?;
        let len = stride
            .checked_mul(height as usize)
            .filter(|&len| len <= isize::MAX as usize)
            .ok_or("GDI frame too large")?;
        self.hdc_screen = GetDC(None);
        if self.hdc_screen.is_invalid() {
            return Err("GetDC failed".into());
        }
        self.hdc_mem = CreateCompatibleDC(self.hdc_screen);
        if self.hdc_mem.is_invalid() {
            return Err("CreateCompatibleDC failed".into());
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        self.bmp = CreateDIBSection(self.hdc_screen, &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("CreateDIBSection failed: {e}"))?;
        let pixels =
            NonNull::<u8>::new(bits.cast()).ok_or("CreateDIBSection returned no pixels")?;
        // 初始化未被 BitBlt 覆盖的像素，例如首次采集遇到裁剪时。
        pixels.as_ptr().write_bytes(0, len);
        self.old_bmp = SelectObject(self.hdc_mem, self.bmp);
        if self.old_bmp.is_invalid() {
            return Err("SelectObject failed".into());
        }
        self.dib_pixels = Some((pixels, len));
        self.origin = (x, y);
        self.width = width;
        self.height = height;
        self.stride = stride;
        Ok(())
    }

    /// 根据当前屏幕布局重建 GDI 资源，也用于桌面切换或解锁后恢复失效的 HDC。
    pub fn reinit(&mut self) -> Result<(), String> {
        let layout = geometry(self.monitor_index)?;
        unsafe {
            self.release();
            let result = self.alloc(layout);
            if result.is_err() {
                self.release();
            }
            result
        }
    }
    unsafe fn release(&mut self) {
        self.dib_pixels = None;
        if !self.hdc_mem.is_invalid() {
            if !self.old_bmp.is_invalid() {
                SelectObject(self.hdc_mem, self.old_bmp);
                self.old_bmp = HGDIOBJ::default();
            }
            let _ = DeleteDC(self.hdc_mem);
            self.hdc_mem = HDC::default();
        }
        if !self.bmp.is_invalid() {
            let _ = DeleteObject(self.bmp);
            self.bmp = HBITMAP::default();
        }
        if !self.hdc_screen.is_invalid() {
            let _ = ReleaseDC(None, self.hdc_screen);
            self.hdc_screen = HDC::default();
        }
    }

    /// 截一帧到内部缓冲（BGRA，上下正序）
    pub fn grab(&mut self) -> Result<&[u8], String> {
        if self.last_geometry_check.elapsed() >= Duration::from_millis(500) {
            self.last_geometry_check = Instant::now();
            if geometry(self.monitor_index)?
                != (self.origin.0, self.origin.1, self.width, self.height)
            {
                return Err("屏幕布局发生变化".into());
            }
        }
        let (pixels, len) = self
            .dib_pixels
            .ok_or("GDI capture surface is unavailable")?;
        unsafe {
            BitBlt(
                self.hdc_mem,
                0,
                0,
                self.width,
                self.height,
                self.hdc_screen,
                self.origin.0,
                self.origin.1,
                SRCCOPY,
            )
            .map_err(|_| "BitBlt failed")?;
            // GDI 可以批处理写操作，CPU 读取 DIB 前必须完成这些写入。
            if !GdiFlush().as_bool() {
                return Err("GdiFlush failed".into());
            }
            // DIB 像素会覆盖整帧，保留 Vec 的容量即可，无需先将其清零。
            self.buf.clear();
            self.buf
                .extend_from_slice(std::slice::from_raw_parts(pixels.as_ptr(), len));
        }
        Ok(&self.buf)
    }

    /// 虚拟桌面总尺寸
    pub fn virtual_desktop() -> (i32, i32) {
        unsafe {
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if w > 0 && h > 0 {
                return (w, h);
            }
            let dc = GetDC(None);
            let (w, h) = (GetDeviceCaps(dc, HORZRES), GetDeviceCaps(dc, VERTRES));
            let _ = ReleaseDC(None, dc);
            (w, h)
        }
    }
}

impl Drop for GdiCapturer {
    fn drop(&mut self) {
        unsafe { self.release() }
    }
}
