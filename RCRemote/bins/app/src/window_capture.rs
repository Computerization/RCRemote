use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{factory, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
    GraphicsCaptureSession, IDirect3D11CaptureFramePool, IDirect3D11CaptureFramePoolStatics2,
    IGraphicsCaptureSessionStatics,
};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, GetSystemMetricsForDpi, SetThreadDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::*;

pub(crate) const MAX_WINDOWS: usize = 96;

struct Apartment;

impl Apartment {
    fn enter() -> windows::core::Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

pub(crate) fn supported() -> bool {
    Apartment::enter().is_ok_and(|_apartment| {
        // Avoid caching factories across the lifetime of WinRT apartments on
        // successive network and capture threads.
        let support = factory::<GraphicsCaptureSession, IGraphicsCaptureSessionStatics>();
        support.is_ok_and(|support| {
            let mut available = false;
            let status = unsafe {
                (Interface::vtable(&support).IsSupported)(support.as_raw(), &mut available)
            };
            status.is_ok()
                && available
                && factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().is_ok()
        })
    })
}

// Carry the identity across threads without making WinRT objects Send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    handle: isize,
    thread: u32,
    process: u32,
}

impl Window {
    fn from_handle(hwnd: HWND) -> Option<Self> {
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process)) };
        (thread != 0).then_some(Self {
            handle: hwnd.0 as isize,
            thread,
            process,
        })
    }

    fn hwnd(self) -> HWND {
        HWND(self.handle as *mut _)
    }

    fn exists(self) -> bool {
        Self::from_handle(self.hwnd()) == Some(self)
    }

    pub(crate) fn visible(self) -> bool {
        let hwnd = self.hwnd();
        if !self.exists() || !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return false;
        }
        let mut cloaked = 0u32;
        let mut affinity = 0u32;
        unsafe {
            DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4).is_ok()
                && cloaked == 0
                && (GetWindowDisplayAffinity(hwnd, &mut affinity).is_err() || affinity == 0)
        }
    }

    pub(crate) fn temporarily_hidden(self) -> bool {
        !self.visible() && self.exists()
    }

    pub(crate) fn title(self) -> String {
        let mut text = [0u16; 384];
        let len = unsafe { GetWindowTextW(self.hwnd(), &mut text) } as usize;
        String::from_utf16_lossy(&text[..len]).trim().to_owned()
    }

    pub(crate) fn minimized(self) -> bool {
        unsafe { IsIconic(self.hwnd()) }.as_bool()
    }

    pub(crate) fn activate(self, restore: bool) {
        if self.visible() {
            if restore && self.minimized() {
                let _ = unsafe { ShowWindowAsync(self.hwnd(), SW_RESTORE) };
            }
            let focused = unsafe { SetForegroundWindow(self.hwnd()) }.as_bool();
            if !focused {
                let _ = unsafe {
                    SetWindowPos(
                        self.hwnd(),
                        HWND_TOP,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    )
                };
            }
        }
    }

    fn active_surface(self) -> Self {
        let foreground = unsafe { GetForegroundWindow() };
        if foreground != self.hwnd()
            && unsafe { GetAncestor(foreground, GA_ROOTOWNER) } == self.hwnd()
        {
            if let Some(dialog) = self.owned_dialog(foreground) {
                return dialog;
            }
        }
        // Keep an owned dialog in view if an unrelated local app takes focus.
        let popup = unsafe { GetLastActivePopup(self.hwnd()) };
        self.owned_dialog(popup).unwrap_or(self)
    }

    fn owned_dialog(self, hwnd: HWND) -> Option<Self> {
        let dialog = Self::from_handle(hwnd)?;
        if dialog == self || !dialog.visible() || dialog.minimized() {
            return None;
        }
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        if style & WS_EX_NOACTIVATE.0 != 0 {
            return None;
        }
        let owner_enabled = unsafe { IsWindowEnabled(self.hwnd()) }.as_bool();
        // Untitled transient popups must not take over the mirrored view.
        (!owner_enabled || !dialog.title().is_empty()).then_some(dialog)
    }

    pub(crate) fn bounds(self) -> Option<RECT> {
        if !self.visible() || self.minimized() {
            return None;
        }
        let mut rect = RECT::default();
        unsafe {
            DwmGetWindowAttribute(
                self.hwnd(),
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut rect as *mut RECT).cast(),
                std::mem::size_of::<RECT>() as u32,
            )
        }
        .ok()?;
        (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
    }

    pub(crate) fn under_pointer(self, point: POINT) -> bool {
        unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) == self.hwnd() }
    }

    pub(crate) fn focused(self) -> bool {
        unsafe { GetForegroundWindow() == self.hwnd() }
    }

    pub(crate) fn resize(self, width: u32, height: u32) {
        if !(1..=16384).contains(&width)
            || !(1..=16384).contains(&height)
            || width as usize * height as usize > rcremote::assembler::MAX_FRAME_PIXELS
        {
            return;
        }
        let Some(bounds) = self.bounds() else { return };
        let hwnd = self.hwnd();
        let mut outer = RECT::default();
        unsafe {
            if GetAncestor(hwnd, GA_ROOTOWNER) != hwnd {
                return;
            }
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            if !allows_resize(style) {
                rcremote::dbg2!("window_resize_fixed_frame requested={}x{}", width, height);
                return;
            }
            let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            if IsZoomed(hwnd).as_bool() {
                // Update the normal placement and restore in one request to
                // keep Windows from showing the old restored size first.
                let mut placement = WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                if GetWindowPlacement(hwnd, &mut placement).is_ok() {
                    let dpi = GetDpiForWindow(hwnd);
                    let padding = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                    let (horizontal, vertical) = if style & WS_THICKFRAME.0 != 0 {
                        (GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + padding,
                         GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + padding)
                    } else {
                        (0, 0)
                    };
                    placement.rcNormalPosition.right = placement.rcNormalPosition.left + width as i32 + 2 * horizontal;
                    placement.rcNormalPosition.bottom = placement.rcNormalPosition.top + height as i32 + vertical;
                    placement.flags = WPF_ASYNCWINDOWPLACEMENT;
                    placement.showCmd = SW_SHOWNORMAL.0 as u32;
                    if let Err(error) = SetWindowPlacement(hwnd, &placement) {
                        rcremote::warn2!("window_resize_restore_failed code={:#x}", error.code().0);
                    }
                }
            } else if GetWindowRect(hwnd, &mut outer).is_ok() {
                let trim_x = (outer.right - outer.left - (bounds.right - bounds.left)).max(0);
                let trim_y = (outer.bottom - outer.top - (bounds.bottom - bounds.top)).max(0);
                // Enqueue even a request for the current size. A preceding
                // asynchronous resize might still be waiting on the app thread.
                if let Err(error) = SetWindowPos(hwnd, None, 0, 0, width as i32 + trim_x, height as i32 + trim_y,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS) {
                    rcremote::warn2!("window_resize_native_failed code={:#x}", error.code().0);
                }
            }
            if !previous.is_invalid() { let _ = SetThreadDpiAwarenessContext(previous); }
        }
    }
}

fn allows_resize(style: u32) -> bool {
    // Apps with custom chrome can advertise maximization without a native sizing frame.
    style & WS_THICKFRAME.0 != 0
        || (style & WS_CAPTION.0 != WS_CAPTION.0 && style & WS_MAXIMIZEBOX.0 != 0)
}

#[cfg(test)]
#[test]
fn custom_chrome_with_maximize_can_resize_but_fixed_dialogs_cannot() {
    assert!(allows_resize(WS_OVERLAPPEDWINDOW.0));
    assert!(allows_resize((WS_POPUP | WS_SYSMENU | WS_MAXIMIZEBOX).0));
    assert!(!allows_resize((WS_POPUP | WS_CAPTION | WS_SYSMENU).0));
}

pub(crate) fn catalog() -> Vec<(Window, String)> {
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        let windows = unsafe { &mut *(data.0 as *mut Vec<(Window, String)>) };
        if let Some(window) = Window::from_handle(hwnd).filter(|w| w.visible()) {
            let tool =
                unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } & WS_EX_TOOLWINDOW.0 as isize != 0;
            if !tool && unsafe { GetAncestor(hwnd, GA_ROOTOWNER) } == hwnd {
                let title = window.title();
                if !title.is_empty() {
                    windows.push((window, title));
                }
            }
        }
        (windows.len() < MAX_WINDOWS).into()
    }
    let mut windows = Vec::new();
    let _ = unsafe { EnumWindows(Some(visit), LPARAM((&mut windows as *mut Vec<_>) as isize)) };
    windows
}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

pub(crate) struct Pixels {
    pub window: Window,
    pub bounds: RECT,
    pub data: Vec<u8>,
}

pub(crate) struct Stream {
    root: Window,
    source: Option<Source>,
    buffered: Vec<u8>,
    waiting_since: Instant,
}

impl Stream {
    pub(crate) fn new(root: Window) -> Self {
        root.activate(true);
        Self {
            root,
            source: None,
            buffered: Vec::new(),
            waiting_since: Instant::now(),
        }
    }

    pub(crate) fn suspend(&mut self) {
        self.source = None;
        self.waiting_since = Instant::now();
    }

    pub(crate) fn recycle(&mut self, data: Vec<u8>) {
        self.buffered = data;
    }

    pub(crate) fn grab(&mut self) -> Result<Option<Pixels>, String> {
        if !self.root.visible() {
            if self.root.exists() {
                if self.source.is_some() {
                    self.suspend();
                }
                return Ok(None);
            }
            return Err("window closed or unavailable".into());
        }
        let target = self.root.active_surface();
        let Some(bounds) = target.bounds() else {
            return if self.source.is_none() && self.waiting_since.elapsed() < Duration::from_secs(4)
            {
                Ok(None)
            } else {
                Err("window minimized or unavailable".into())
            };
        };
        if self
            .source
            .as_ref()
            .is_none_or(|source| source.target != target)
        {
            self.source = None;
            self.source = Some(Source::new(target).map_err(|e| e.to_string())?);
            self.waiting_since = Instant::now();
        }
        let source = self.source.as_mut().unwrap();
        if source.closed.load(Ordering::Acquire) {
            if target != self.root {
                self.suspend();
                return Ok(None);
            }
            return Err("window capture closed".into());
        }
        let pixels = source
            .grab(bounds, &mut self.buffered)
            .map_err(|e| e.to_string())?;
        // A static app may stop presenting after the resize frame was consumed
        // by Recreate. Restart only when the last delivered geometry is stale.
        let size = (bounds.right - bounds.left, bounds.bottom - bounds.top);
        if pixels.is_some() || source.delivered == Some(size) {
            self.waiting_since = Instant::now();
        } else if source.delivered.is_some() && self.waiting_since.elapsed() >= Duration::from_millis(350) {
            self.suspend();
            return Ok(None);
        }
        if pixels.is_some()
            || source.delivered.is_some()
            || self.waiting_since.elapsed() < Duration::from_secs(4)
        {
            Ok(pixels)
        } else {
            Err("no window frames received".into())
        }
    }
}

fn cursorless_pool(
    device: &ID3D11Device, item: &GraphicsCaptureItem, size: SizeInt32, format: DirectXPixelFormat,
) -> windows::core::Result<(IDirect3DDevice, Direct3D11CaptureFramePool, GraphicsCaptureSession)> {
    let dxgi: IDXGIDevice = device.cast()?;
    let runtime_device: IDirect3DDevice =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()? };
    let pool_factory =
        factory::<Direct3D11CaptureFramePool, IDirect3D11CaptureFramePoolStatics2>()?;
    let pool: Direct3D11CaptureFramePool = unsafe {
        let mut result = std::ptr::null_mut();
        (Interface::vtable(&pool_factory).CreateFreeThreaded)(
            pool_factory.as_raw(),
            runtime_device.as_raw(),
            format,
            2,
            size,
            &mut result,
        )
        .ok()?;
        windows::core::Type::from_abi(result)?
    };
    let session = pool.CreateCaptureSession(item)?;
    // The controller already draws its own pointer over the native viewport.
    session.SetIsCursorCaptureEnabled(false)?;
    Ok((runtime_device, pool, session))
}

// WinRT initialization must be balanced on the calling thread, even if the
// capturer subsequently moves to another worker.
thread_local! {
    static CAPTURE_RUNTIME: Option<Apartment> = Apartment::enter().ok();
}

pub(crate) struct MonitorStream {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    item: GraphicsCaptureItem,
    closed: Arc<AtomicBool>,
    token: windows::Foundation::EventRegistrationToken,
    size: SizeInt32,
    _device: IDirect3DDevice,
    started: Instant,
    delivered: bool,
}

impl MonitorStream {
    pub(crate) fn new(device: &ID3D11Device, monitor: windows::Win32::Graphics::Gdi::HMONITOR, hdr: bool) -> windows::core::Result<Self> {
        CAPTURE_RUNTIME.with(|_| ());
        let item: GraphicsCaptureItem = unsafe {
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForMonitor(monitor)?
        };
        let format = if hdr { DirectXPixelFormat::R16G16B16A16Float } else { FORMAT };
        let size = item.Size()?;
        let (runtime, pool, session) = cursorless_pool(device, &item, size, format)?;
        let closed = Arc::new(AtomicBool::new(false));
        let signal = closed.clone();
        let token = item.Closed(&TypedEventHandler::new(move |_, _| {
            signal.store(true, Ordering::Release);
            Ok(())
        }))?;
        session.StartCapture()?;
        Ok(Self { session, pool, item, closed, token, size, _device: runtime, started: Instant::now(), delivered: false })
    }

    pub(crate) fn next(&mut self) -> windows::core::Result<Option<(Direct3D11CaptureFrame, windows::Win32::Graphics::Dxgi::IDXGIResource)>> {
        CAPTURE_RUNTIME.with(|_| ());
        if self.closed.load(Ordering::Acquire) {
            return Err(windows::Win32::Foundation::E_FAIL.into());
        }
        let pool: IDirect3D11CaptureFramePool = self.pool.cast()?;
        let mut latest = None;
        for _ in 0..2 {
            let mut raw = std::ptr::null_mut();
            unsafe { (Interface::vtable(&pool).TryGetNextFrame)(pool.as_raw(), &mut raw).ok()? };
            if raw.is_null() { break; }
            latest = Some(unsafe { Direct3D11CaptureFrame::from_raw(raw) });
        }
        let Some(frame) = latest else {
            if !self.delivered && self.started.elapsed() > Duration::from_secs(2) {
                return Err(windows::core::Error::from_win32());
            }
            return Ok(None);
        };
        let size = frame.ContentSize()?;
        let expected = self.size;
        if size.Width != expected.Width || size.Height != expected.Height {
            return Err(windows::core::Error::from_win32());
        }
        let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let resource = unsafe { surface.GetInterface()? };
        self.delivered = true;
        Ok(Some((frame, resource)))
    }
}

impl Drop for MonitorStream {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

struct Source {
    target: Window,
    item: GraphicsCaptureItem,
    closed: Arc<AtomicBool>,
    closed_token: windows::Foundation::EventRegistrationToken,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    runtime_device: IDirect3DDevice,
    staging: Option<ID3D11Texture2D>,
    size: SizeInt32,
    delivered: Option<(i32, i32)>,
    _apartment: Apartment,
}

impl Source {
    fn new(target: Window) -> windows::core::Result<Self> {
        let apartment = Apartment::enter()?;
        let item: GraphicsCaptureItem = unsafe {
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?
                .CreateForWindow(target.hwnd())?
        };
        let size = item.Size()?;
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device = device.unwrap();
        let (runtime_device, pool, session) = cursorless_pool(&device, &item, size, FORMAT)?;
        let closed = Arc::new(AtomicBool::new(false));
        let signal = closed.clone();
        let closed_token = item.Closed(&TypedEventHandler::new(move |_, _| {
            signal.store(true, Ordering::Release);
            Ok(())
        }))?;
        session.StartCapture()?;
        Ok(Self {
            target,
            item,
            closed,
            closed_token,
            pool,
            session,
            device,
            context: context.unwrap(),
            runtime_device,
            staging: None,
            size,
            delivered: None,
            _apartment: apartment,
        })
    }

    fn grab(
        &mut self,
        bounds: RECT,
        buffer: &mut Vec<u8>,
    ) -> windows::core::Result<Option<Pixels>> {
        // The WinRT ABI can return S_OK with a null frame on an idle window.
        let mut raw = std::ptr::null_mut();
        let pool: IDirect3D11CaptureFramePool = self.pool.cast()?;
        unsafe { (Interface::vtable(&pool).TryGetNextFrame)(pool.as_raw(), &mut raw).ok()? };
        if raw.is_null() {
            return Ok(None);
        }
        let frame = unsafe { Direct3D11CaptureFrame::from_raw(raw) };
        let size = frame.ContentSize()?;
        if size.Width <= 0
            || size.Height <= 0
            || size.Width > 16384
            || size.Height > 16384
            || size.Width as usize * size.Height as usize > rcremote::assembler::MAX_FRAME_PIXELS
        {
            return Err(windows::core::Error::from_win32());
        }
        if (size.Width, size.Height) != (self.size.Width, self.size.Height) {
            frame.Close()?;
            self.pool.Recreate(&self.runtime_device, FORMAT, 2, size)?;
            self.size = size;
            self.staging = None;
            return Ok(None);
        }
        // A frame queued before a resize cannot be used with the new coordinates.
        if size.Width != bounds.right - bounds.left || size.Height != bounds.bottom - bounds.top {
            return Ok(None);
        }
        let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { surface.GetInterface()? };
        // During a rapid resize, an older pool surface can carry the new
        // content size. Never read beyond the actual mapped texture.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width != size.Width as u32 || desc.Height != size.Height as u32
            || desc.Format != windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM
        {
            return Ok(None);
        }
        if self.staging.is_none() {
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut self.staging))?
            };
        }
        let staging = self.staging.as_ref().unwrap();
        let stride = size.Width as usize * 4;
        buffer.resize(stride * size.Height as usize, 0);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context.CopyResource(staging, &texture);
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            if mapped.pData.is_null() || (mapped.RowPitch as usize) < stride {
                self.context.Unmap(staging, 0);
                return Err(windows::Win32::Foundation::E_FAIL.into());
            }
            for (y, row) in buffer.chunks_exact_mut(stride).enumerate() {
                let source = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
                std::ptr::copy_nonoverlapping(source, row.as_mut_ptr(), stride);
            }
            self.context.Unmap(staging, 0);
        }
        self.delivered = Some((size.Width, size.Height));
        Ok(Some(Pixels {
            window: self.target,
            bounds,
            data: std::mem::take(buffer),
        }))
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{self, FrameInfo, NetEvent, VideoMode};
    use crate::server::ServerConfig;
    use rcremote::proto::WindowCursor;
    use rcremote::quic::Listener;
    use std::sync::{atomic::AtomicUsize, mpsc};
    use windows::core::w;
    use windows::Win32::Foundation::{LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::CreateSolidBrush;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    static LAST_CHAR: AtomicUsize = AtomicUsize::new(0);
    static CHAR_COUNT: AtomicUsize = AtomicUsize::new(0);
    static WHEELS: AtomicUsize = AtomicUsize::new(0);
    static CLICKS: AtomicUsize = AtomicUsize::new(0);
    const CLOSE_FIXTURE_POPUP: u32 = WM_APP + 1;
    const SET_FIXTURE_CURSOR: u32 = WM_APP + 2;

    unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        match msg {
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            WM_CHAR => {
                if [usize::from(b'W'), usize::from(b'X'), '窗' as usize].contains(&w.0) {
                    CHAR_COUNT.fetch_add(1, Ordering::Relaxed);
                    LAST_CHAR.store(w.0, Ordering::Release);
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                WHEELS.fetch_add(1, Ordering::Relaxed);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                CLICKS.fetch_add(1, Ordering::Relaxed);
                LRESULT(0)
            }
            WM_SETCURSOR if l.0 as u16 == HTCLIENT as u16 => unsafe {
                use windows::Win32::Graphics::Gdi::ScreenToClient;
                let mut point = POINT::default();
                let mut client = RECT::default();
                let _ = GetCursorPos(&mut point);
                let _ = ScreenToClient(hwnd, &mut point);
                let _ = GetClientRect(hwnd, &mut client);
                let icon = if point.x < client.right / 2 { IDC_IBEAM } else { IDC_SIZENWSE };
                SetCursor(LoadCursorW(None, icon).unwrap());
                LRESULT(1)
            },
            SET_FIXTURE_CURSOR => unsafe {
                SetCursor(LoadCursorW(None, IDC_HAND).unwrap());
                LRESULT(0)
            },
            WM_APP => {
                unsafe {
                    let popup = CreateWindowExW(
                        WS_EX_TOPMOST,
                        w!("STATIC"),
                        w!("RCRemote Window Stream Dialog"),
                        WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
                        220, 220, 350, 190,
                        hwnd, None, GetModuleHandleW(None).unwrap(), None,
                    ).unwrap();
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, popup.0 as isize);
                    let _ = SetForegroundWindow(popup);
                }
                LRESULT(0)
            }
            CLOSE_FIXTURE_POPUP => {
                unsafe {
                    let popup = HWND(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut _);
                    let _ = DestroyWindow(popup);
                    let _ = SetForegroundWindow(hwnd);
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
        }
    }

    fn fixture(auxiliary: bool, extended_style: WINDOW_EX_STYLE) -> (Window, std::thread::JoinHandle<()>) {
        let (send, receive) = mpsc::channel();
        let thread = std::thread::spawn(move || unsafe {
            let (class, title, x, y) = if auxiliary {
                (w!("RCRemoteAuxiliaryWindowFixture"), w!("RCRemote Auxiliary Window Test"), 650, 110)
            } else {
                (w!("RCRemoteWindowStreamFixture"), w!("RCRemote Window Stream Test"), 120, 125)
            };
            let instance = GetModuleHandleW(None).unwrap();
            let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x002050e0));
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    hInstance: instance.into(),
                    lpszClassName: class,
                    hbrBackground: brush,
                    lpfnWndProc: Some(window_proc),
                    ..Default::default()
                }),
                0
            );
            let window = CreateWindowExW(
                extended_style,
                class,
                title,
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                y,
                482,
                359,
                None,
                None,
                instance,
                None,
            )
            .unwrap();
            send.send(Window::from_handle(window).unwrap()).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
        (
            receive.recv_timeout(Duration::from_secs(3)).unwrap(),
            thread,
        )
    }

    fn event<T>(
        events: &mpsc::Receiver<NetEvent>,
        mut accept: impl FnMut(NetEvent) -> Option<T>,
    ) -> T {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            let received = events
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .expect("window stream event");
            if let NetEvent::ConnectionFailed(ref error) | NetEvent::Disconnected(ref error) =
                received
            {
                panic!("loopback session closed: {error}");
            }
            if let Some(value) = accept(received) {
                return value;
            }
        }
    }

    fn surface(events: &mpsc::Receiver<NetEvent>, selection: u32) -> (u32, String) {
        event(events, |message| match message {
            NetEvent::WindowSurface {
                request,
                epoch,
                title,
            } if request == selection => Some((epoch, title)),
            _ => None,
        })
    }

    fn picture(events: &mpsc::Receiver<NetEvent>, epoch: u32) -> Arc<FrameInfo> {
        event(events, |message| match message {
            NetEvent::Frame(latest) => latest
                .lock()
                .unwrap()
                .take()
                .filter(|frame| frame.epoch == epoch),
            _ => None,
        })
    }

    fn expect_cursor(handle: &client::ClientHandle, expected: WindowCursor) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while handle.window_cursor() != expected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut info = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        unsafe { GetCursorInfo(&mut info).unwrap() };
        assert_eq!(handle.window_cursor(), expected, "pointer {:?}", info.ptScreenPos);
    }

    #[test]
    #[ignore = "requires an unlocked Windows desktop"]
    fn hiding_a_live_window_keeps_its_stream_open() {
        let (window, gui) = fixture(false, WS_EX_NOACTIVATE);
        let mut stream = Stream {
            root: window,
            source: None,
            buffered: Vec::new(),
            waiting_since: Instant::now(),
        };
        let _ = unsafe { ShowWindowAsync(window.hwnd(), SW_HIDE) };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !window.temporarily_hidden() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let hidden = window.temporarily_hidden();
        let waiting = matches!(stream.grab(), Ok(None));
        let _ = unsafe { ShowWindowAsync(window.hwnd(), SW_SHOWNOACTIVATE) };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !window.visible() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let shown = window.visible();
        unsafe { PostMessageW(window.hwnd(), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap() };
        gui.join().unwrap();
        assert!(hidden && waiting && shown);
        assert!(stream.grab().is_err());
    }

    #[test]
    #[ignore = "requires an unlocked Windows desktop"]
    fn maximized_window_restores_to_the_requested_visible_size() {
        let (window, gui) = fixture(false, WS_EX_NOACTIVATE);
        let _ = unsafe { ShowWindowAsync(window.hwnd(), SW_MAXIMIZE) };
        let maximized = || unsafe { IsZoomed(window.hwnd()) }.as_bool();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !maximized() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(maximized(), "test window did not maximize");
        let target = [531, 403];
        let visible_size = || window.bounds().map(|bounds| {
            [(bounds.right - bounds.left) as u32, (bounds.bottom - bounds.top) as u32]
        });
        let reached = || !maximized() && visible_size().is_some_and(|[width, height]| {
            width.abs_diff(target[0]) <= 1 && height.abs_diff(target[1]) <= 1
        });
        // Wait for the asynchronous window and compositor updates before
        // retrying the requested size, as the controller does for a new frame.
        for _ in 0..3 {
            window.resize(target[0], target[1]);
            let deadline = Instant::now() + Duration::from_millis(350);
            while !reached() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if reached() { break; }
        }
        let restored = !maximized();
        let size = visible_size();
        unsafe { PostMessageW(window.hwnd(), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap() };
        gui.join().unwrap();
        assert!(restored, "test window did not restore");
        assert!(size.is_some_and(|[width, height]| {
            width.abs_diff(target[0]) <= 1 && height.abs_diff(target[1]) <= 1
        }), "requested {target:?}, got {size:?}");
    }

    #[test]
    #[ignore = "requires an unlocked Windows desktop and foreground access"]
    fn window_stream_loopback_selects_scopes_and_returns_to_desktop() {
        unsafe { let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2); }
        assert!(supported());
        let (window, gui) = fixture(false, WS_EX_TOPMOST);
        let (auxiliary, auxiliary_gui) = fixture(true, WS_EX_TOPMOST);
        let mut original = POINT::default();
        unsafe { GetCursorPos(&mut original).unwrap() };
        std::thread::sleep(Duration::from_millis(450));
        let start = window.bounds().unwrap();
        assert!(window.under_pointer(POINT { x: start.left + 90, y: start.top + 100 }), "test area is obscured");
        unsafe { SetCursorPos(start.left + 90, start.top + 100).unwrap() };
        let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let token = "window-fixture";
        let host = std::thread::spawn(move || {
            let config = ServerConfig {
                token: Arc::new(std::sync::Mutex::new(token.into())),
                ..ServerConfig::default()
            };
            crate::server::run_listener(Arc::new(config), listener).unwrap();
        });
        let transport = rcremote::quic::QuicTransport::connect(
            &address.to_string(),
            Duration::from_secs(5),
            &Default::default(),
        )
        .unwrap();
        let mut connection = rcremote::net::Conn::new(Box::new(transport)).unwrap();
        let version =
            rcremote::session::authenticate_client(&mut connection, "window fixture", token, true)
                .unwrap();
        let (send, receive) = mpsc::channel();
        let handle = client::start_authenticated_for_test(connection, version, send);
        event(&receive, |event| {
            matches!(event, NetEvent::WindowWorkspaceAvailable(true)).then_some(())
        });
        handle.set_quality(78, 60, 0, false, false, Default::default());
        handle.set_video_mode(VideoMode::Desktop);
        let initial = event(&receive, |event| match event {
            NetEvent::Frame(latest) => latest.lock().unwrap().take(),
            _ => None,
        });
        let visible = window.under_pointer(POINT { x: start.left + 90, y: start.top + 100 });
        unsafe { SetCursorPos(original.x, original.y).unwrap() };
        assert!(visible, "test area was obscured during capture");
        let pointer = original;
        let base = (start.top + 100) as usize * initial.stride + (start.left + 150) as usize * 4;
        let reference = &initial.data[base..base + 3];
        assert!(reference[2] > reference[0].saturating_add(80), "expected red fixture, got {reference:?}");
        for y in start.top + 80..start.top + 120 {
            for x in start.left + 70..start.left + 110 {
                let offset = y as usize * initial.stride + x as usize * 4;
                let pixel = &initial.data[offset..offset + 3];
                assert!(pixel.iter().zip(reference).all(|(a,b)| a.abs_diff(*b) < 50), "cursor in desktop at ({x},{y}): {pixel:?} vs {reference:?}");
            }
        }
        drop(initial);
        handle.set_input_epoch(u32::MAX);
        handle.track_pointer(0, Some(eframe::egui::ViewportId::ROOT));
        let bounds = window.bounds().unwrap();
        handle.pointer_move(bounds.left + 101, bounds.top + 111, Some(0));
        expect_cursor(&handle, WindowCursor::Text);
        handle.pointer_move(bounds.right - 90, bounds.top + 100, Some(0));
        expect_cursor(&handle, WindowCursor::ResizeNwSe);
        handle.pointer_wheel(-120, false, Some(0));
        let deadline = Instant::now() + Duration::from_secs(2);
        while WHEELS.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        unsafe { SetCursorPos(pointer.x, pointer.y).unwrap() };
        assert_eq!(WHEELS.load(Ordering::Acquire), 1);
        handle.leave_pointer(eframe::egui::ViewportId::ROOT);
        handle.set_input_epoch(0);
        handle.list_windows();
        let (id, auxiliary_id) = event(&receive, |message| match message {
            NetEvent::RemoteWindows(entries) => {
                let id = |title| entries.iter().find(|(_, entry)| entry == title).unwrap().0;
                Some((id("RCRemote Window Stream Test"), id("RCRemote Auxiliary Window Test")))
            }
            _ => None,
        });
        handle.select_window(1, id);
        let (epoch, title) = surface(&receive, 1);
        assert_ne!(epoch, 0);
        assert_eq!(title, "RCRemote Window Stream Test");
        let frame = picture(&receive, epoch);
        let bounds = window.bounds().unwrap();
        assert_eq!(
            (frame.width, frame.height),
            (
                (bounds.right - bounds.left) as u32,
                (bounds.bottom - bounds.top) as u32
            )
        );
        let middle = frame.height as usize / 2 * frame.stride + frame.width as usize / 2 * 4;
        assert!(
            frame.data[middle + 2] > 190 && frame.data[middle] < 65,
            "the captured center must come from the fixture"
        );
        // An injected click can activate the fixture even when Windows denies
        // SetForegroundWindow to the background test process.
        let mut pointer = POINT::default();
        unsafe { GetCursorPos(&mut pointer).unwrap() };
        handle.set_input_epoch(epoch);
        handle.send_mouse_move(frame.width as i32 / 2, frame.height as i32 / 2);
        handle.send_mouse_button(0, true);
        handle.send_mouse_button(0, false);
        let end = Instant::now() + Duration::from_secs(2);
        while CLICKS.load(Ordering::Acquire) == 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        if CLICKS.load(Ordering::Acquire) != 1 {
            let mut current = POINT::default();
            unsafe { GetCursorPos(&mut current).unwrap() };
            let mut class = [0; 128];
            let len = unsafe { GetClassNameW(WindowFromPoint(current), &mut class) } as usize;
            unsafe { SetCursorPos(pointer.x, pointer.y).unwrap() };
            panic!("fixture click missed: pointer={current:?}, bounds={bounds:?}, class={}", String::from_utf16_lossy(&class[..len]));
        }
        assert!(window.focused());
        handle.track_window_cursor(Some(eframe::egui::ViewportId::ROOT));
        handle.send_mouse_move(90, 100);
        expect_cursor(&handle, WindowCursor::Text);
        handle.send_mouse_move(frame.width as i32 - 90, 100);
        expect_cursor(&handle, WindowCursor::ResizeNwSe);
        unsafe { PostMessageW(window.hwnd(), SET_FIXTURE_CURSOR, WPARAM(0), LPARAM(0)).unwrap() };
        expect_cursor(&handle, WindowCursor::Hand);
        unsafe { SetCursorPos(bounds.left - 10, bounds.top - 10).unwrap() };
        expect_cursor(&handle, WindowCursor::Arrow);
        unsafe { SetCursorPos(pointer.x, pointer.y).unwrap() };
        handle.set_input_epoch(epoch.wrapping_add(1));
        handle.send_text(&[b'X'.into()]);
        handle.set_input_epoch(epoch);
        handle.send_text(&[b'W'.into()]);
        let end = Instant::now() + Duration::from_secs(2);
        while LAST_CHAR.load(Ordering::Acquire) == 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(LAST_CHAR.load(Ordering::Acquire), usize::from(b'W'));
        assert_eq!(CHAR_COUNT.load(Ordering::Acquire), 1);
        unsafe { PostMessageW(window.hwnd(), WM_APP, WPARAM(0), LPARAM(0)).unwrap() };
        let (dialog_epoch, dialog_title) = surface(&receive, 1);
        assert_eq!(dialog_title, "RCRemote Window Stream Dialog");
        assert_ne!(dialog_epoch, epoch);
        assert_ne!(picture(&receive, dialog_epoch).width, frame.width);
        unsafe { PostMessageW(window.hwnd(), CLOSE_FIXTURE_POPUP, WPARAM(0), LPARAM(0)).unwrap() };
        let (root_epoch, root_title) = surface(&receive, 1);
        assert_eq!(root_title, title);
        assert_eq!(picture(&receive, root_epoch).width, frame.width);
        let _ = unsafe { ShowWindowAsync(window.hwnd(), SW_MAXIMIZE) };
        let (maximized_epoch, _) = surface(&receive, 1);
        let _ = picture(&receive, maximized_epoch);
        assert!(unsafe { IsZoomed(window.hwnd()) }.as_bool());
        let target = [531, 403];
        std::thread::sleep(Duration::from_millis(350));
        for _ in 0..3 {
            handle.resize_window(maximized_epoch, target);
            std::thread::sleep(Duration::from_millis(180));
            if !unsafe { IsZoomed(window.hwnd()) }.as_bool() { break; }
        }
        assert!(!unsafe { IsZoomed(window.hwnd()) }.as_bool(), "failed to restore {:?}", window.bounds());
        let (mut restored_epoch, _) = surface(&receive, 1);
        assert!(!unsafe { IsZoomed(window.hwnd()) }.as_bool());
        let mut restored = picture(&receive, restored_epoch);
        // A maximized window has different DWM margins. The controller can
        // repeat its final intent on the restored epoch with measured margins.
        if restored.width.abs_diff(target[0]) > 1 || restored.height.abs_diff(target[1]) > 1 {
            handle.resize_window(restored_epoch, target);
            (restored_epoch, _) = surface(&receive, 1);
            restored = picture(&receive, restored_epoch);
        }
        let bounds = window.bounds().unwrap();
        assert_eq!([(bounds.right - bounds.left) as u32, (bounds.bottom - bounds.top) as u32], [restored.width, restored.height]);
        assert!(restored.width.abs_diff(target[0]) <= 1 && restored.height.abs_diff(target[1]) <= 1);
        let aux_picture = |size: Option<[u32; 2]>| event(&receive, |message| match message {
            NetEvent::WindowPictures(latest) => match latest.lock().unwrap().remove(&7) {
                Some(crate::window_workspace::Update::Picture(picture)) if size.is_none_or(|size| size == picture.surface_size) => Some(picture),
                _ => None,
            },
            _ => None,
        });
        handle.open_window(7, auxiliary_id);
        let aux = aux_picture(None::<[u32; 2]>);
        assert!(aux.epoch >= crate::window_workspace::EXTRA_EPOCH_START);
        let resized = [aux.surface_size[0] + 75, aux.surface_size[1] + 45];
        handle.resize_window(aux.epoch, resized);
        let mut aux_resized = aux_picture(None);
        if aux_resized.surface_size != resized {
            handle.resize_window(aux_resized.epoch, resized);
            aux_resized = aux_picture(Some(resized));
        }
        assert_ne!(aux.epoch, aux_resized.epoch);
        let bounds = auxiliary.bounds().unwrap();
        assert_eq!([(bounds.right - bounds.left) as u32, (bounds.bottom - bounds.top) as u32], resized);
        handle.set_input_epoch(aux_resized.epoch);
        handle.send_mouse_move(100, 100);
        handle.send_mouse_button(0, true);
        handle.send_mouse_button(0, false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !auxiliary.focused() && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(10)); }
        assert!(auxiliary.focused());
        handle.track_window_cursor(Some(eframe::egui::ViewportId::from_hash_of("auxiliary")));
        expect_cursor(&handle, WindowCursor::Text);
        handle.set_input_epoch(aux.epoch);
        assert_eq!(handle.window_cursor(), WindowCursor::Arrow);
        handle.send_text(&[b'X'.into()]);
        handle.set_input_epoch(aux_resized.epoch);
        handle.send_text(&['窗' as u16]);
        let deadline = Instant::now() + Duration::from_secs(2);
        while LAST_CHAR.load(Ordering::Acquire) != '窗' as usize && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(10)); }
        assert_eq!(LAST_CHAR.load(Ordering::Acquire), '窗' as usize);
        assert_eq!(CHAR_COUNT.load(Ordering::Acquire), 2);
        handle.close_window(7);
        assert!(auxiliary.visible(), "closing a view leaves its remote application running");
        handle.select_window(2, 0);
        let (desktop_epoch, desktop_title) = surface(&receive, 2);
        assert_ne!(desktop_epoch, 0);
        assert!(desktop_title.is_empty());
        let desktop = picture(&receive, desktop_epoch);
        assert_ne!((desktop.width, desktop.height), (frame.width, frame.height));
        handle.select_window(3, id);
        let (second_epoch, second_title) = surface(&receive, 3);
        assert_eq!(second_title, title);
        assert_eq!(picture(&receive, second_epoch).width, restored.width);
        unsafe { PostMessageW(window.hwnd(), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap() };
        gui.join().unwrap();
        assert_eq!(surface(&receive, 3).0, 0);
        handle.select_window(4, 0);
        let (epoch, title) = surface(&receive, 4);
        assert!(title.is_empty());
        assert_eq!(picture(&receive, epoch).width, desktop.width);
        unsafe { PostMessageW(auxiliary.hwnd(), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap() };
        auxiliary_gui.join().unwrap();
        handle.disconnect();
        rcremote::util::request_shutdown();
        host.join().unwrap();
    }
}
