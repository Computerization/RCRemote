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

/// An advisory signal from ordinary process metadata. A matching process is
/// possible during other desktop transitions, so it never affects input gates.
pub(crate) fn uac_prompt_may_be_active() -> bool {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;

    let mut current_session = 0;
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut current_session) }.is_err() {
        return false;
    }
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return false;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut listed = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    let mut found = false;
    while listed {
        let name = entry.szExeFile.split(|&unit| unit == 0).next().unwrap_or_default();
        if String::from_utf16_lossy(name).eq_ignore_ascii_case("consent.exe") {
            let mut session = 0;
            if unsafe { ProcessIdToSessionId(entry.th32ProcessID, &mut session) }.is_ok()
                && session == current_session
            {
                found = true;
                break;
            }
        }
        listed = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snapshot) };
    found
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
    last_geometry_check: Option<Instant>,
    frame_filter: GdiFrameFilter,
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
            last_geometry_check: None,
            frame_filter: GdiFrameFilter::default(),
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
            } else {
                self.last_geometry_check = Some(Instant::now());
            }
            result
        }
    }
    unsafe fn release(&mut self) {
        self.dib_pixels = None;
        self.frame_filter.reset();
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
        self.grab_changed(true)?;
        Ok(&self.buf)
    }

    pub(crate) fn display_changed(&mut self) {
        self.last_geometry_check = None;
        self.frame_filter.reset();
    }

    /// Keep the comparison frame private, as the output Vec can be taken or recycled.
    pub(crate) fn grab_changed(&mut self, force_frame: bool) -> Result<bool, String> {
        if self
            .last_geometry_check
            .is_none_or(|checked| checked.elapsed() >= Duration::from_millis(500))
        {
            if geometry(self.monitor_index)?
                != (self.origin.0, self.origin.1, self.width, self.height)
            {
                return Err("屏幕布局发生变化".into());
            }
            self.last_geometry_check = Some(Instant::now());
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
            Ok(self.frame_filter.copy_frame(
                std::slice::from_raw_parts(pixels.as_ptr(), len),
                force_frame,
                &mut self.buf,
            ))
        }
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

#[derive(Default)]
struct GdiFrameFilter {
    last_pixels: Vec<u8>,
    changed_frames: u8,
    skip_comparisons: u8,
}

impl GdiFrameFilter {
    fn reset(&mut self) {
        self.last_pixels.clear();
        self.changed_frames = 0;
        self.skip_comparisons = 0;
    }

    fn copy_frame(&mut self, pixels: &[u8], force_frame: bool, out: &mut Vec<u8>) -> bool {
        if force_frame {
            self.reset();
        }
        let mut source = pixels;
        if self.skip_comparisons != 0 {
            self.skip_comparisons -= 1;
        } else if self.last_pixels == pixels {
            self.changed_frames = 0;
            return false;
        } else {
            self.changed_frames += u8::from(!self.last_pixels.is_empty());
            if self.changed_frames == 2 {
                // 连续变化时减少留存比较帧的成本。六轮后重新检查画面是否停止变化。
                self.reset();
                self.skip_comparisons = 6;
            } else {
                self.last_pixels.clear();
                self.last_pixels.extend_from_slice(pixels);
                source = &self.last_pixels;
            }
        }
        out.clear();
        out.extend_from_slice(source);
        true
    }
}

impl Drop for GdiCapturer {
    fn drop(&mut self) {
        unsafe { self.release() }
    }
}

#[cfg(test)]
#[test]
fn gdi_dedup_keeps_first_forced_and_changed_frames() {
    let mut filter = GdiFrameFilter::default();
    let mut output = Vec::new();
    let mut pixels = [0u8; 128];
    assert!(filter.copy_frame(&pixels, false, &mut output));
    assert_eq!(std::mem::take(&mut output), pixels);

    output = vec![0xa5; pixels.len()];
    assert!(!filter.copy_frame(&pixels, false, &mut output));
    assert!(output.iter().all(|&byte| byte == 0xa5));
    assert!(filter.copy_frame(&pixels, true, &mut output));
    assert_eq!(output, pixels);

    pixels[127] = 1;
    assert!(filter.copy_frame(&pixels, false, &mut output));
    assert_eq!(output, pixels);
    assert!(!filter.copy_frame(&pixels, false, &mut output));

    filter.reset(); // DIB reinitialization or explicit display change.
    assert!(filter.copy_frame(&pixels, false, &mut output));
    assert_eq!(output, pixels);
}

#[cfg(test)]
#[test]
fn gdi_resumes_dedup_after_motion_and_forces_a_frame_during_motion() {
    let mut filter = GdiFrameFilter::default();
    let mut output = Vec::new();
    for pixel in [1, 2, 3] {
        assert!(filter.copy_frame(&[pixel], false, &mut output));
        assert_eq!(output, [pixel]);
    }
    assert_ne!(filter.skip_comparisons, 0);
    assert!(filter.copy_frame(&[3], true, &mut output));
    assert!(!filter.copy_frame(&[3], false, &mut output));

    for pixel in [2, 1] {
        assert!(filter.copy_frame(&[pixel], false, &mut output));
    }
    for _ in 0..7 {
        assert!(filter.copy_frame(&[1], false, &mut output));
        assert_eq!(output, [1]);
    }
    assert!(!filter.copy_frame(&[1], false, &mut output));
}
