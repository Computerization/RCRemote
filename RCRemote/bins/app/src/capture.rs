//! 屏幕采集：GDI BitBlt（兼容性最好，支持所有 Windows 版本与多显示器）
//!
//! 性能优化（避免常见 bug）：
//! * 复用 HDC / HBITMAP，不每帧重建
//! * 只做一次 GetDIBits，直接写入可复用 Vec
//! * 支持多显示器热切换（switch_monitor）

#![cfg(windows)]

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
            let (x, y, w, h) = geometry(monitor_index)?;
            let mut cap = GdiCapturer {
                hdc_screen: HDC::default(),
                hdc_mem: HDC::default(),
                bmp: HBITMAP::default(),
                old_bmp: HGDIOBJ::default(),
                width: w,
                height: h,
                stride: (w as usize) * 4,
                buf: Vec::new(),
                origin: (x, y),
                monitor_index,
                last_geometry_check: Instant::now(),
            };
            cap.alloc()?;
            Ok(cap)
        }
    }

    unsafe fn alloc(&mut self) -> Result<(), String> {
        self.hdc_screen = GetDC(None);
        if self.hdc_screen.is_invalid() {
            return Err("GetDC failed".into());
        }
        self.hdc_mem = CreateCompatibleDC(self.hdc_screen);
        if self.hdc_mem.is_invalid() {
            return Err("CreateCompatibleDC failed".into());
        }
        self.bmp = CreateCompatibleBitmap(self.hdc_screen, self.width, self.height);
        if self.bmp.is_invalid() {
            return Err("CreateCompatibleBitmap failed".into());
        }
        self.old_bmp = SelectObject(self.hdc_mem, self.bmp);
        self.stride = (self.width as usize) * 4;
        self.buf = vec![0u8; self.stride * self.height as usize];
        Ok(())
    }

    /// 切换显示器（重新分配位图）——修复"切屏后画面错乱"
    /// 重建 GDI 资源（桌面切换 / 会话解锁后 HDC 可能失效）
    pub fn reinit(&mut self) -> Result<(), String> {
        unsafe {
            let (x, y, w, h) = geometry(self.monitor_index)?;
            self.release();
            self.width = w;
            self.height = h;
            self.origin = (x, y);
            self.alloc()
        }
    }
    unsafe fn release(&mut self) {
        if !self.hdc_mem.is_invalid() {
            if !self.old_bmp.is_invalid() {
                SelectObject(self.hdc_mem, self.old_bmp);
                self.old_bmp = HGDIOBJ::default();
            }
            if !self.bmp.is_invalid() {
                let _ = DeleteObject(self.bmp);
                self.bmp = HBITMAP::default();
            }
            let _ = DeleteDC(self.hdc_mem);
            self.hdc_mem = HDC::default();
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
        unsafe {
            let ok = BitBlt(
                self.hdc_mem,
                0,
                0,
                self.width,
                self.height,
                self.hdc_screen,
                self.origin.0,
                self.origin.1,
                SRCCOPY,
            );
            if ok.is_err() {
                return Err("BitBlt failed".into());
            }
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: self.width,
                    biHeight: -self.height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: (self.stride * self.height as usize) as u32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let lines = GetDIBits(
                self.hdc_mem,
                self.bmp,
                0,
                self.height as u32,
                Some(self.buf.as_mut_ptr() as *mut _),
                &mut bi,
                DIB_RGB_COLORS,
            );
            if lines == 0 {
                return Err("GetDIBits failed".into());
            }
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
