//! Winlogon 安全桌面桥接进程（`--secure-desktop-bridge <session>`，由 SYSTEM 服务拉起）。
//!
//! 本进程以 SYSTEM 身份运行在用户会话里，但默认仍在 "Default" 桌面上。只要系统把
//! 输入桌面切到 "Winlogon" 安全桌面（锁屏 / 登录界面 / 欢迎屏幕、UAC 同意提示、
//! 系统提示），工作线程就附着到该桌面：用 GDI 抓取整个虚拟屏幕、用 SendInput
//! 注入远端输入，再经命名管道把画面回传给普通用户 GUI 进程里的客户端
//! （`secure_desktop`）。桌面切回 "Default" 时桥接继续注入输入，GUI 进程恢复普通采集，
//! 连接与编码链路始终不中断 —— 主控端在同一个窗口里连续操作。
//!
//! 线程模型：
//!   * 读线程（本线程）：阻塞读管道，把握手后的输入消息塞进队列，应答 Ping；
//!   * 工作线程：附着安全桌面抓屏 + 消费输入队列注入。两者共用一个写锁串行化
//!     管道写入（读不加锁，避免阻塞读期间饿死画面回传）。

#![cfg(windows)]

use crate::secure_desktop::{
    self, wide, wire, Config, Cursor, Pipe, SecureKind, KEY_LEN, PROTOCOL_VERSION,
};
use rcremote::input::{HeldInput, InputInjector, KeyMsg, MouseMsg};
use std::collections::{BTreeMap, VecDeque};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, BOOL, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ, SRCCOPY,
};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::{
    GetTokenInformation, RevertToSelf, TokenSessionId, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    ImpersonateNamedPipeClient, NAMED_PIPE_MODE, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, OpenEventW, OpenProcess, OpenThreadToken,
    QueryFullProcessImageNameW, WaitForSingleObject, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// 抓屏帧率上限（安全桌面多为静态对话框，无需高帧率）。
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// 安全桌面不可见时的轮询间隔。
const IDLE_INTERVAL: Duration = Duration::from_millis(200);
/// 即使画面未变也至少每秒回传一帧，维持主控端活性判断。
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);
const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;

/// 读线程 → 工作线程 的输入命令。
enum InputCmd {
    Move {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    Button {
        button: u8,
        down: bool,
    },
    Wheel {
        delta: i16,
        horizontal: bool,
    },
    Key {
        vk: u16,
        scancode: u16,
        extended: bool,
        down: bool,
    },
    Unicode(Vec<u16>),
}

struct Shared {
    write_lock: Mutex<()>,
    queue: Mutex<VecDeque<InputCmd>>,
    stop: AtomicBool,
    epoch: AtomicU32,
    wake: Condvar,
}

/// 进程入口：创建命名管道并循环服务客户端，直到进程被服务回收。
pub fn run(session: u32) -> i32 {
    if secure_desktop::current_user_sid().as_deref() != Some("S-1-5-18") || session == 0 {
        return 1;
    }
    let Some(parent_pid) = std::env::args()
        .nth(3)
        .and_then(|arg| arg.parse::<u32>().ok())
    else {
        return 1;
    };
    let stop_name = wide(&crate::secure_service::stop_event_name(parent_pid, session));
    let Ok(stop_event) = (unsafe {
        OpenEventW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            PCWSTR(stop_name.as_ptr()),
        )
    }) else {
        return 1;
    };
    let stop_event = Pipe(stop_event);
    let Ok(parent) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, parent_pid) }) else {
        return 1;
    };
    let parent = Pipe(parent);
    let stopping = || unsafe {
        WaitForSingleObject(stop_event.0, 0) == WAIT_OBJECT_0
            || WaitForSingleObject(parent.0, 0) == WAIT_OBJECT_0
    };
    secure_desktop::log_line(&format!(
        "桥接启动 session={session} pid={}",
        std::process::id()
    ));
    if secure_desktop::current_session_id() != session {
        secure_desktop::log_line("桥接会话号与服务指定不一致，退出");
        return 1;
    }
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            secure_desktop::log_line(&format!("桥接读取配置失败: {e}"));
            return 1;
        }
    };
    if config.client_path.is_none() {
        secure_desktop::log_line("桥接配置缺少 client_path，退出");
        return 1;
    }
    let key = match secure_desktop::read_key() {
        Ok(k) => k,
        Err(e) => {
            secure_desktop::log_line(&format!("桥接读取密钥失败: {e}"));
            return 1;
        }
    };
    let name = wide(&secure_desktop::pipe_name(session));
    let _guard = match SecurityDescriptor::new(config.user_sid.as_deref()) {
        Some(g) => g,
        None => {
            secure_desktop::log_line("桥接构造管道安全描述符失败，退出");
            return 1;
        }
    };
    let pipe_mode: NAMED_PIPE_MODE =
        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    // 桥接在本会话里常驻监督：没有用户时托管登录界面，用户登录后交还给 GUI，
    // 再次注销时重新接管。监督线程只做低频判断，不干扰管道服务。
    {
        let (stop_addr, parent_addr) = (stop_event.0 .0 as usize, parent.0 .0 as usize);
        let _ = std::thread::Builder::new()
            .name("prelogin-host".into())
            .spawn(move || {
                let _ = crate::prelogin::host(
                    session,
                    HANDLE(stop_addr as *mut core::ffi::c_void),
                    HANDLE(parent_addr as *mut core::ffi::c_void),
                );
            });
    }
    while !stopping() && !rcremote::util::is_shutdown() {
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                pipe_mode,
                1,
                64 * 1024,
                64 * 1024,
                0,
                Some(&_guard.attributes),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            secure_desktop::log_line("桥接创建命名管道失败，1s 后重试");
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        let pipe = Pipe(handle);
        while !stopping() {
            match secure_desktop::pipe_operation(
                handle,
                Some(Duration::from_millis(250)),
                |operation| unsafe { ConnectNamedPipe(handle, Some(operation)) },
            ) {
                Ok(_) => {
                    serve(handle, &config, &key, &stopping);
                    break;
                }
                Err(e) if secure_desktop::win32_code(&e) == ERROR_PIPE_CONNECTED.0 => {
                    serve(handle, &config, &key, &stopping);
                    break;
                }
                Err(e) if secure_desktop::win32_code(&e) == WAIT_TIMEOUT.0 => {}
                Err(_) => break,
            }
        }
        let _ = unsafe { DisconnectNamedPipe(handle) };
        drop(pipe);
    }
    secure_desktop::log_line("桥接退出");
    0
}

/// 服务单个客户端：握手 → 启动工作线程 → 阻塞读输入直到断开。
fn serve(handle: HANDLE, config: &Config, key: &[u8; KEY_LEN], stopping: &impl Fn() -> bool) {
    if stopping() {
        return;
    }
    if let Err(reason) = handshake(handle, config, key) {
        secure_desktop::log_line(&format!("桥接拒绝客户端: {reason}"));
        let body = hello_ack(false, &reason);
        let _ = secure_desktop::write_message(handle, &body);
        return;
    }
    if secure_desktop::write_message(handle, &hello_ack(true, secure_desktop::MACHINE_UPDATE_CAPABILITY)).is_err() {
        return;
    }
    let shared = Arc::new(Shared {
        write_lock: Mutex::new(()),
        queue: Mutex::new(VecDeque::new()),
        stop: AtomicBool::new(false),
        epoch: AtomicU32::new(0),
        wake: Condvar::new(),
    });
    let worker_shared = shared.clone();
    // HANDLE 含裸指针、非 Send；以地址传入闭包，在工作线程内重建。
    let handle_addr = handle.0 as usize;
    let worker = std::thread::Builder::new()
        .name("secure-desktop-bridge".into())
        .spawn(move || worker(HANDLE(handle_addr as *mut core::ffi::c_void), worker_shared));
    let Ok(worker) = worker else { return };
    let read_result = read_loop(handle, &shared, stopping);
    shared.stop.store(true, Ordering::Release);
    shared.wake.notify_one();
    let _ = worker.join();
    if let Err(e) = read_result {
        secure_desktop::log_line(&format!("桥接客户端断开: {e}"));
    }
}

/// 校验协议版本、密钥、客户端映像路径、会话号与用户 SID。
fn handshake(handle: HANDLE, config: &Config, key: &[u8; KEY_LEN]) -> Result<(), String> {
    let body = secure_desktop::read_message_limit(handle, 1 + 4 + KEY_LEN + 4)?;
    let mut c = Cursor::new(&body);
    if c.u8()? != wire::HELLO {
        return Err("首条消息不是 Hello".into());
    }
    if c.u32()? != PROTOCOL_VERSION {
        return Err("协议版本不匹配".into());
    }
    let presented = c.take(KEY_LEN)?;
    if presented != key.as_slice() {
        return Err("密钥不匹配".into());
    }
    let claimed_pid = c.u32()?;
    if c.remaining() != 0 {
        return Err("Hello 包含多余数据".into());
    }
    let mut pid = 0u32;
    unsafe { GetNamedPipeClientProcessId(handle, &mut pid) }
        .map_err(|e| format!("查询客户端进程失败: {e}"))?;
    if pid != claimed_pid {
        return Err("客户端进程号不一致".into());
    }
    let mut client_session = 0u32;
    if unsafe { ProcessIdToSessionId(pid, &mut client_session) }.is_err()
        || client_session != secure_desktop::current_session_id()
    {
        return Err("客户端会话号不一致".into());
    }
    let expected_path = config.client_path.as_ref().ok_or("配置缺少 client_path")?;
    let actual_path = process_image_path(pid).ok_or("无法读取客户端映像路径")?;
    if !secure_desktop::same_path(&actual_path, expected_path) {
        return Err(format!(
            "客户端映像路径不符: {} != {}",
            actual_path.display(),
            expected_path.display()
        ));
    }
    let expected_sid = config.user_sid.as_deref().ok_or("配置缺少用户 SID")?;
    if secure_desktop::process_user_sid(pid).as_deref() != Some(expected_sid)
        || !pipe_client_matches(handle, expected_sid, client_session)
    {
        return Err("无法验证客户端用户 SID".into());
    }
    Ok(())
}

fn pipe_client_matches(handle: HANDLE, expected_sid: &str, expected_session: u32) -> bool {
    unsafe {
        if ImpersonateNamedPipeClient(handle).is_err() {
            return false;
        }
        let mut token = HANDLE::default();
        let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token);
        if RevertToSelf().is_err() {
            std::process::abort();
        }
        if opened.is_err() {
            return false;
        }
        let token = Pipe(token);
        let mut session = 0u32;
        let mut size = 0;
        GetTokenInformation(
            token.0,
            TokenSessionId,
            Some((&mut session as *mut u32).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut size,
        )
        .is_ok()
            && session == expected_session
            && secure_desktop::token_user_sid(token.0).as_deref() == Some(expected_sid)
    }
}

fn read_loop(handle: HANDLE, shared: &Shared, stopping: &impl Fn() -> bool) -> Result<(), String> {
    loop {
        if shared.stop.load(Ordering::Acquire) || stopping() {
            return Ok(());
        }
        if !secure_desktop::wait_for_message(handle)? {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let body = secure_desktop::read_message_limit(handle, 1 + 4 + 4096 * 2 + 4)?;
        if let [wire::MACHINE_UPDATE, request @ ..] = body.as_slice() {
            if let Err(error) = crate::machine_update::start(request) {
                secure_desktop::log_line(&format!("Background update was not started: {error}"));
            }
            continue;
        }
        let mut c = Cursor::new(&body);
        let kind = c.u8()?;
        let cmd = match kind {
            wire::MOVE => InputCmd::Move {
                x: c.i32()?,
                y: c.i32()?,
                w: c.i32()?,
                h: c.i32()?,
            },
            wire::BUTTON => InputCmd::Button {
                button: c.u8()?,
                down: c.u8()? == 1,
            },
            wire::WHEEL => InputCmd::Wheel {
                delta: c.i16()?,
                horizontal: c.u8()? == 1,
            },
            wire::KEY => InputCmd::Key {
                vk: c.u16()?,
                scancode: c.u16()?,
                extended: c.u8()? == 1,
                down: c.u8()? == 1,
            },
            wire::UNICODE => {
                let count = c.u32()? as usize;
                if count > 4096 {
                    return Err("Unicode 消息过长".into());
                }
                let mut units = Vec::with_capacity(count);
                for _ in 0..count {
                    units.push(c.u16()?);
                }
                InputCmd::Unicode(units)
            }
            wire::PING => {
                if c.remaining() != 0 {
                    return Err("Ping 包含多余数据".into());
                }
                let _guard = shared.write_lock.lock().unwrap_or_else(|e| e.into_inner());
                secure_desktop::write_message(handle, &[wire::PONG])?;
                continue;
            }
            other => return Err(format!("未知客户端消息 {other}")),
        };
        let epoch = c.u32()?;
        if c.remaining() != 0 {
            return Err("客户端消息包含多余数据".into());
        }
        loop {
            if shared.stop.load(Ordering::Acquire) || stopping() {
                return Ok(());
            }
            let mut queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            if epoch == 0 || shared.epoch.load(Ordering::Acquire) != epoch {
                break;
            }
            if queue.len() < 256 {
                queue.push_back(cmd);
                shared.wake.notify_one();
                break;
            }
            if matches!(cmd, InputCmd::Move { .. }) {
                break;
            }
            drop(queue);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// 当前安全桌面的种类：前台 consent.exe 是 UAC 同意提示；其余（LogonUI 的锁屏 /
/// 登录 / 欢迎屏幕、系统提示）按登录界面处理。种类只影响主控端提示，不影响采集与注入。
fn classify_secure_desktop(consent_path: &std::path::Path) -> SecureKind {
    if foreground_consent(consent_path).is_some() {
        SecureKind::Consent
    } else {
        SecureKind::Logon
    }
}

/// 工作线程：附着安全桌面抓屏 + 注入输入。
fn worker(handle: HANDLE, shared: Arc<Shared>) {
    let Ok(original) = (unsafe { GetThreadDesktop(GetCurrentThreadId()) }) else {
        shared.stop.store(true, Ordering::Release);
        return;
    };
    let mut attached: Option<HDESK> = None;
    let mut gdi: Option<SecureGdi> = None;
    let mut injector = InputInjector::new();
    let mut holds = BridgeHolds::default();
    let mut last_send = Instant::now() - KEEPALIVE_INTERVAL;
    let mut epoch = 0u32;
    let mut kind = SecureKind::Unknown;
    let mut system_directory = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(Some(&mut system_directory)) } as usize;
    if length == 0 || length >= system_directory.len() {
        shared.stop.store(true, Ordering::Release);
        return;
    }
    let consent_path =
        std::path::PathBuf::from(String::from_utf16_lossy(&system_directory[..length]))
            .join("consent.exe");

    let mut attached_name: Option<&str> = None;
    while !shared.stop.load(Ordering::Acquire) {
        // Only supported interactive desktops receive input. An inaccessible
        // or unknown desktop revokes the route, never guesses Default.
        let current_name = input_desktop_name();
        let target = bridge_desktop(current_name.as_deref());
        let current_kind = if target == Some("Winlogon") {
            classify_secure_desktop(&consent_path)
        } else {
            SecureKind::Unknown
        };
        if target != attached_name || current_kind != kind {
            shared.epoch.store(0, Ordering::Release);
            shared.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
            holds.release_all();
            gdi = None;
            if let Some(desktop) = attached.take() {
                if unsafe { SetThreadDesktop(original) }.is_err() {
                    secure_desktop::log_line("恢复工作线程桌面失败");
                    break;
                }
                let _ = unsafe { CloseDesktop(desktop) };
            }
            attached_name = None;
            kind = SecureKind::Unknown;
            if send_desktop(handle, &shared, 0, kind).is_err() { break; }
        }
        if let Some(name) = target {
            if attached.is_none() {
                if let Ok(desktop) = unsafe {
                    OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false,
                        DESKTOP_ACCESS_FLAGS(GENERIC_ALL_ACCESS))
                } {
                    if desktop_name(desktop).as_deref() == Some(name)
                        && unsafe { SetThreadDesktop(desktop) }.is_ok()
                    {
                        attached = Some(desktop);
                        attached_name = Some(name);
                        kind = current_kind;
                        epoch = epoch.wrapping_add(1).max(1);
                        shared.epoch.store(epoch, Ordering::Release);
                        let announced = if name == "Default" {
                            send_normal_desktop(handle, &shared, epoch)
                        } else {
                            send_desktop(handle, &shared, epoch, kind)
                        };
                        if announced.is_err() { break; }
                        secure_desktop::log_line(&format!(
                            "输入桥接已附着 {name} kind={kind:?} epoch={epoch}"
                        ));
                    } else {
                        let _ = unsafe { CloseDesktop(desktop) };
                    }
                }
            }
            if attached.is_some() {
                if name == "Winlogon" {
                    if gdi.is_none() {
                        match SecureGdi::new() {
                            Ok(capture) => gdi = Some(capture),
                            Err(error) => {
                                secure_desktop::log_line(&format!("初始化安全桌面抓屏失败: {error}"));
                                break;
                            }
                        }
                    }
                    let cap = gdi.as_mut().unwrap();
                    let frame = match cap.capture() {
                        Ok(Some(frame)) => Some(frame),
                        Ok(None) if last_send.elapsed() >= KEEPALIVE_INTERVAL => cap.last_frame(),
                        Ok(None) => None,
                        Err(error) => {
                            secure_desktop::log_line(&format!("桥接抓屏失败: {error}"));
                            break;
                        }
                    };
                    if let Some(frame) = frame.filter(|_| input_desktop_name().as_deref() == Some(name)) {
                        let body = encode_frame(&frame);
                        let guard = shared.write_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let ok = secure_desktop::write_message(handle, &body).is_ok();
                        drop(guard);
                        if !ok { break; }
                        last_send = Instant::now();
                    }
                }
                drain_inputs(&shared, &mut injector, &mut holds, || {
                    input_desktop_name().as_deref() == Some(name)
                });
                if name == "Winlogon" {
                    std::thread::sleep(FRAME_INTERVAL);
                } else {
                    // Input wakes immediately; idle desktop changes are checked
                    // at 20 Hz without capturing the ordinary user's screen.
                    let queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = shared.wake.wait_timeout_while(queue, Duration::from_millis(50),
                        |queue| queue.is_empty() && !shared.stop.load(Ordering::Acquire));
                }
                continue;
            }
        }
        std::thread::sleep(IDLE_INTERVAL);
    }

    // 退出前恢复线程桌面并释放资源。
    shared.epoch.store(0, Ordering::Release);
    shared.stop.store(true, Ordering::Release);
    holds.release_all();
    drop(gdi);
    if let Some(desktop) = attached.take() {
        if unsafe { SetThreadDesktop(original) }.is_ok() {
            let _ = unsafe { CloseDesktop(desktop) };
        } else {
            secure_desktop::log_line("工作线程退出时恢复桌面失败");
        }
    }
}

fn bridge_desktop(name: Option<&str>) -> Option<&'static str> {
    match name {
        Some("Default") => Some("Default"),
        Some("Winlogon") => Some("Winlogon"),
        _ => None,
    }
}

fn drain_inputs(
    shared: &Shared,
    injector: &mut InputInjector,
    holds: &mut BridgeHolds,
    prompt_is_current: impl Fn() -> bool,
) {
    let pending = std::mem::take(&mut *shared.queue.lock().unwrap_or_else(|e| e.into_inner()));
    for cmd in pending {
        if shared.stop.load(Ordering::Acquire) || !prompt_is_current() {
            break;
        }
        match cmd {
            InputCmd::Move { x, y, w, h } => {
                injector.inject_mouse(MouseMsg::Move {
                    x,
                    y,
                    abs: true,
                    w,
                    h,
                });
            }
            InputCmd::Button { button, down } => {
                holds.update(HeldInput::Button(button), down, InputInjector::inject_held);
            }
            InputCmd::Wheel { delta, horizontal } => {
                injector.inject_mouse(MouseMsg::Wheel { delta, horizontal });
            }
            InputCmd::Key {
                vk,
                scancode,
                extended,
                down,
            } => {
                let input = if scancode != 0 {
                    Some(HeldInput::ScanCode { scancode, extended })
                } else {
                    HeldInput::from_vk(vk)
                };
                if let Some(input) = input {
                    holds.update(input, down, InputInjector::inject_held);
                }
            }
            InputCmd::Unicode(units) => injector.inject_key(KeyMsg::Unicode(units)),
        }
    }
    if !shared.stop.load(Ordering::Acquire) && holds.has_pending() && prompt_is_current() {
        holds.retry_pending(InputInjector::inject_held);
    }
}

fn foreground_consent(expected: &std::path::Path) -> Option<u32> {
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_invalid() {
        return None;
    }
    let mut pid = 0;
    if unsafe { GetWindowThreadProcessId(foreground, Some(&mut pid)) } == 0 {
        return None;
    }
    let path = process_image_path(pid)?;
    (secure_desktop::same_path(&path, expected)
        && secure_desktop::process_user_sid(pid).as_deref() == Some("S-1-5-18"))
    .then_some(pid)
}

#[derive(Default)]
struct BridgeHolds {
    // A true value marks a delivered press whose release needs retrying.
    entries: BTreeMap<HeldInput, bool>,
}

impl BridgeHolds {
    fn update(
        &mut self,
        input: HeldInput,
        down: bool,
        mut submit: impl FnMut(HeldInput, bool) -> bool,
    ) {
        if down {
            if submit(input, true) {
                self.entries.insert(input, false);
            }
        } else if let Some(pending) = self.entries.get_mut(&input) {
            if submit(input, false) {
                self.entries.remove(&input);
            } else {
                *pending = true;
            }
        }
    }

    fn has_pending(&self) -> bool {
        self.entries.values().any(|pending| *pending)
    }

    fn retry_pending(&mut self, mut submit: impl FnMut(HeldInput, bool) -> bool) {
        self.entries
            .retain(|input, pending| !*pending || !submit(*input, false));
    }

    fn release_all(&mut self) {
        for pending in self.entries.values_mut() {
            *pending = true;
        }
        for _ in 0..3 {
            self.retry_pending(InputInjector::inject_held);
            if self.entries.is_empty() {
                return;
            }
        }
        secure_desktop::log_line("安全桌面结束，有按键或鼠标按钮未能释放");
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_never_routes_an_unknown_or_unavailable_desktop_to_default() {
        assert_eq!(bridge_desktop(Some("Default")), Some("Default"));
        assert_eq!(bridge_desktop(Some("Winlogon")), Some("Winlogon"));
        assert_eq!(bridge_desktop(None), None);
        assert_eq!(bridge_desktop(Some("Screen-saver")), None);
    }

    #[test]
    fn secure_bridge_retries_only_releases_for_delivered_presses() {
        let mut holds = BridgeHolds::default();
        let released = HeldInput::Button(0);
        let retained = HeldInput::Button(1);
        let failed = HeldInput::Button(2);
        holds.update(released, true, |_, _| true);
        holds.update(retained, true, |_, _| true);
        holds.update(failed, true, |_, _| false);
        holds.update(failed, false, |_, _| panic!("press never reached Windows"));
        holds.update(released, false, |_, _| false);
        assert!(holds.has_pending());
        holds.retry_pending(|input, down| {
            assert_eq!(input, released);
            assert!(!down);
            true
        });
        assert_eq!(holds.entries, BTreeMap::from([(retained, false)]));
    }
}

fn send_desktop(handle: HANDLE, shared: &Shared, epoch: u32, kind: SecureKind) -> Result<(), String> {
    let _guard = shared.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut body = vec![wire::DESKTOP];
    body.extend_from_slice(&epoch.to_le_bytes());
    body.push(kind.to_wire());
    secure_desktop::write_message(handle, &body)
}

fn send_normal_desktop(handle: HANDLE, shared: &Shared, epoch: u32) -> Result<(), String> {
    let _guard = shared.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut body = vec![wire::NORMAL_DESKTOP];
    body.extend_from_slice(&epoch.to_le_bytes());
    secure_desktop::write_message(handle, &body)
}

fn hello_ack(ok: bool, reason: &str) -> Vec<u8> {
    let mut body = vec![wire::HELLO_ACK, u8::from(ok)];
    body.extend_from_slice(&(reason.len() as u32).to_le_bytes());
    body.extend_from_slice(reason.as_bytes());
    body
}

fn encode_frame(frame: &secure_desktop::SecureFrame) -> Vec<u8> {
    let mut body = Vec::with_capacity(21 + frame.pixels.len());
    body.push(wire::FRAME);
    body.extend_from_slice(&frame.origin.0.to_le_bytes());
    body.extend_from_slice(&frame.origin.1.to_le_bytes());
    body.extend_from_slice(&frame.width.to_le_bytes());
    body.extend_from_slice(&frame.height.to_le_bytes());
    body.extend_from_slice(&(frame.stride as u32).to_le_bytes());
    body.extend_from_slice(&frame.pixels);
    body
}

fn input_desktop_name() -> Option<String> {
    let desktop = unsafe {
        OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(GENERIC_ALL_ACCESS),
        )
    }
    .ok()?;
    let name = desktop_name(desktop);
    let _ = unsafe { CloseDesktop(desktop) };
    name
}

fn desktop_name(desktop: HDESK) -> Option<String> {
    let mut buf = [0u16; 256];
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            None,
        )
        .ok()?;
    }
    let end = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn process_image_path(pid: u32) -> Option<std::path::PathBuf> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(process);
        result.ok()?;
        Some(std::path::PathBuf::from(String::from_utf16_lossy(
            &buf[..size as usize],
        )))
    }
}

/// 整个虚拟屏幕的 GDI 抓屏器（自顶向下 32 位 DIB，复用资源）。
struct SecureGdi {
    hdc_screen: HDC,
    hdc_mem: HDC,
    bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    bits: NonNull<u8>,
    len: usize,
    width: i32,
    height: i32,
    stride: usize,
    origin: (i32, i32),
    last: Vec<u8>,
}

impl SecureGdi {
    fn new() -> Result<Self, String> {
        let (x, y, w, h) = virtual_screen();
        if w <= 0 || h <= 0 || w > 16384 || h > 16384 {
            return Err("虚拟屏幕几何非法".into());
        }
        let stride = w as usize * 4;
        let len = stride * h as usize;
        if len > wire::MAX_MESSAGE_BYTES - 21 {
            return Err("安全桌面画面超出管道帧大小限制".into());
        }
        unsafe {
            let hdc_screen = GetDC(None);
            if hdc_screen.is_invalid() {
                return Err("GetDC 失败".into());
            }
            let hdc_mem = CreateCompatibleDC(hdc_screen);
            if hdc_mem.is_invalid() {
                ReleaseDC(None, hdc_screen);
                return Err("CreateCompatibleDC 失败".into());
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut capture = Self {
                hdc_screen,
                hdc_mem,
                bmp: HBITMAP::default(),
                old_bmp: HGDIOBJ::default(),
                bits: NonNull::dangling(),
                len,
                width: w,
                height: h,
                stride,
                origin: (x, y),
                last: Vec::new(),
            };
            let mut bits = std::ptr::null_mut();
            capture.bmp = CreateDIBSection(hdc_screen, &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| format!("CreateDIBSection 失败: {e}"))?;
            capture.bits = NonNull::new(bits.cast()).ok_or("DIB 无像素指针")?;
            capture.bits.as_ptr().write_bytes(0, len);
            capture.old_bmp = SelectObject(hdc_mem, capture.bmp);
            if capture.old_bmp.is_invalid() {
                return Err("SelectObject 失败".into());
            }
            Ok(capture)
        }
    }

    /// 抓一帧；与上一帧相同则返回 None（静态对话框去重）。
    fn capture(&mut self) -> Result<Option<secure_desktop::SecureFrame>, String> {
        let (x, y, w, h) = virtual_screen();
        if (x, y, w, h) != (self.origin.0, self.origin.1, self.width, self.height) {
            return Err("屏幕布局变化".into());
        }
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
            .map_err(|_| "BitBlt 失败")?;
            if !GdiFlush().as_bool() {
                return Err("GdiFlush 失败".into());
            }
            let slice = std::slice::from_raw_parts(self.bits.as_ptr(), self.len);
            if slice == self.last.as_slice() {
                return Ok(None);
            }
            self.last.clear();
            self.last.extend_from_slice(slice);
            Ok(Some(secure_desktop::SecureFrame {
                origin: self.origin,
                width: self.width,
                height: self.height,
                stride: self.stride,
                pixels: self.last.clone(),
            }))
        }
    }

    /// 用最近一帧重建回传体（静态画面 keepalive 用）。
    fn last_frame(&self) -> Option<secure_desktop::SecureFrame> {
        if self.last.is_empty() {
            return None;
        }
        Some(secure_desktop::SecureFrame {
            origin: self.origin,
            width: self.width,
            height: self.height,
            stride: self.stride,
            pixels: self.last.clone(),
        })
    }
}

impl Drop for SecureGdi {
    fn drop(&mut self) {
        unsafe {
            if !self.hdc_mem.is_invalid() {
                if !self.old_bmp.is_invalid() {
                    SelectObject(self.hdc_mem, self.old_bmp);
                }
                let _ = DeleteDC(self.hdc_mem);
            }
            if !self.bmp.is_invalid() {
                let _ = DeleteObject(self.bmp);
            }
            if !self.hdc_screen.is_invalid() {
                ReleaseDC(None, self.hdc_screen);
            }
        }
    }
}

fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// 持有管道安全描述符（SYSTEM 全权 + 指定用户读写），退出时 LocalFree。
pub(crate) struct SecurityDescriptor {
    sd: PSECURITY_DESCRIPTOR,
    pub(crate) attributes: SECURITY_ATTRIBUTES,
}

impl SecurityDescriptor {
    fn new(user_sid: Option<&str>) -> Option<Self> {
        let sid = user_sid?;
        // FILE_CREATE_PIPE_INSTANCE shares a bit with FILE_APPEND_DATA.
        let sddl = format!(
            "O:SYD:P(A;;GA;;;SY)(A;;{:#x};;;{sid})",
            secure_desktop::PIPE_CLIENT_ACCESS
        );
        Self::from_sddl(&sddl)
    }

    pub(crate) fn from_sddl(sddl: &str) -> Option<Self> {
        let text = wide(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(text.as_ptr()),
                1,
                &mut sd,
                None,
            )
            .ok()?;
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: BOOL(0),
        };
        Some(Self { sd, attributes })
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(HLOCAL(self.sd.0));
        }
    }
}
