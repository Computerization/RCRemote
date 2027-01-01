//! UAC 安全桌面桥接的 SYSTEM 服务监督进程（`--secure-desktop-service`）。
//!
//! 职责：按会话拉起 / 回收 `--secure-desktop-bridge <session>` 子进程。
//! 桥接进程必须运行在用户会话里才能附着 WinSta0 的安全桌面，而服务本身在
//! Session 0 —— 所以用「复制自身主令牌 + SetTokenInformation(TokenSessionId)」
//! 得到目标会话的 SYSTEM 令牌，再 CreateProcessAsUserW 启动桥接。
//!
//! 会话事件（SERVICE_CONTROL_SESSIONCHANGE）驱动增删；另有低频兜底轮询，
//! 防止事件丢失导致桥接缺席。停止服务时终止全部桥接。

#![cfg(windows)]

use crate::secure_desktop::{self, wide, SERVICE_NAME};
use crate::virtual_display::service as virtual_display;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, LookupPrivilegeValueW, SecurityImpersonation,
    SetTokenInformation, TokenPrimary, TokenSessionId, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSQueryUserToken, WTSGetActiveConsoleSessionId,
    WTS_SESSION_INFOW,
};
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, SetEvent,
    TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON,
};

const POLL_INTERVAL: Duration = Duration::from_secs(5);
const STATUS_ERROR: u32 = 1064; // ERROR_EXCEPTION_IN_SERVICE
static STOP: AtomicBool = AtomicBool::new(false);
static WAKE: OnceLock<mpsc::SyncSender<u32>> = OnceLock::new();
/// 需要重新对账的会话（0 = 全量）。由控制处理器写入，主循环消费。
static PENDING: Mutex<Option<u32>> = Mutex::new(None);

pub fn dispatch() -> i32 {
    let name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_ptr().cast_mut()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    let (wake_tx, wake_rx) = mpsc::sync_channel::<u32>(8);
    let _ = WAKE.set(wake_tx);
    let Ok(handle) = (unsafe {
        RegisterServiceCtrlHandlerExW(PCWSTR(wide(SERVICE_NAME).as_ptr()), Some(control), None)
    }) else {
        return;
    };
    if report(handle, SERVICE_START_PENDING, 0, 1, 3000).is_err() {
        return;
    }
    let Some(sid) = secure_desktop::Config::load()
        .ok()
        .and_then(|config| config.user_sid)
    else {
        let _ = report(handle, SERVICE_STOPPED, STATUS_ERROR, 0, 0);
        return;
    };
    if let Err(error) = enable_privileges() {
        secure_desktop::log_line(&error);
        let _ = report(handle, SERVICE_STOPPED, STATUS_ERROR, 0, 0);
        return;
    }
    let mut bridges: HashMap<u32, Bridge> = HashMap::new();
    reconcile(&mut bridges, None, &sid);
    if report(handle, SERVICE_RUNNING, 0, 0, 0).is_err() {
        terminate_all(&mut bridges);
        return;
    }
    let (display_stop, display_stop_rx) = mpsc::channel();
    let display_worker = thread::Builder::new()
        .name("virtual-display".into())
        .spawn(move || virtual_display::run(display_stop_rx));
    if let Err(error) = &display_worker {
        secure_desktop::log_line(&format!("虚拟显示器线程启动失败: {error}"));
    }
    loop {
        if STOP.load(Ordering::Acquire) {
            break;
        }
        // 等待会话事件或兜底超时；两者都触发一次对账。
        let pending = match wake_rx.recv_timeout(POLL_INTERVAL) {
            Ok(session) => Some(session),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let pending = PENDING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .or(pending);
        if STOP.load(Ordering::Acquire) {
            break;
        }
        reap_dead(&mut bridges);
        reconcile(&mut bridges, pending, &sid);
    }
    let _ = report(handle, SERVICE_STOP_PENDING, 0, 1, 5000);
    drop(display_stop);
    terminate_all(&mut bridges);
    if let Ok(worker) = display_worker {
        if worker.join().is_err() {
            secure_desktop::log_line("虚拟显示器线程异常退出");
        }
    }
    let _ = report(handle, SERVICE_STOPPED, 0, 0, 0);
}

unsafe extern "system" fn control(code: u32, event: u32, data: *mut c_void, _: *mut c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP.store(true, Ordering::Release);
            if let Some(wake) = WAKE.get() {
                let _ = wake.try_send(0);
            }
            0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            let session = if data.is_null() {
                0
            } else {
                // WTSSESSION_NOTIFICATION { cbSize, dwSessionId }
                unsafe { *(data as *const u32).add(1) }
            };
            match event {
                WTS_SESSION_LOGON | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => {
                    request_reconcile(session);
                }
                WTS_SESSION_LOGOFF => {
                    request_reconcile(session);
                }
                _ => {}
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
    }
}

fn request_reconcile(session: u32) {
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(session);
    if let Some(wake) = WAKE.get() {
        let _ = wake.try_send(session);
    }
}

fn report(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    error: u32,
    checkpoint: u32,
    wait_ms: u32,
) -> windows::core::Result<()> {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        },
        dwWin32ExitCode: error,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: checkpoint,
        dwWaitHint: wait_ms,
    };
    unsafe { SetServiceStatus(handle, &status) }
}

/// Enable the privileges used for session token lookup, reassignment and launch.
fn enable_privileges() -> Result<(), String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .map_err(|e| format!("打开服务令牌失败: {e}"))?;
        let token = secure_desktop::Pipe(token);
        for name in [
            "SeTcbPrivilege",
            "SeAssignPrimaryTokenPrivilege",
            "SeIncreaseQuotaPrivilege",
        ] {
            let mut luid = windows::Win32::Foundation::LUID::default();
            LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(wide(name).as_ptr()), &mut luid)
                .map_err(|e| format!("查询 {name} 失败: {e}"))?;
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            AdjustTokenPrivileges(token.0, false, Some(&privileges), 0, None, None)
                .map_err(|e| format!("启用 {name} 失败: {e}"))?;
            let status = GetLastError();
            if status != ERROR_SUCCESS {
                return Err(format!("服务令牌无法启用 {name}（Win32 {}）", status.0));
            }
        }
    }
    Ok(())
}

struct Bridge {
    process: HANDLE,
    stop: secure_desktop::Pipe,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.process);
        }
    }
}

/// 当前值得拉起桥接的会话集合：登记用户的活动会话，以及还没有用户登录的
/// 控制台会话（开机登录界面 / 注销 / 切换用户），后者由桥接自己托管登录画面。
fn active_sessions(sid: &str) -> Vec<u32> {
    let mut sessions = Vec::new();
    unsafe {
        let mut info: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
        let mut count = 0u32;
        if WTSEnumerateSessionsW(HANDLE::default(), 0, 1, &mut info, &mut count).is_err() {
            return sessions;
        }
        for i in 0..count as usize {
            let entry = &*info.add(i);
            // Session 0 是服务会话；只关心有交互桌面的会话。
            if entry.SessionId != 0 && (entry.State == WTSActive || entry.SessionId == WTSGetActiveConsoleSessionId()) {
                let mut token = HANDLE::default();
                if let Err(error) = WTSQueryUserToken(entry.SessionId, &mut token) {
                    // Only the active console with a confirmed absent token is
                    // eligible; other errors must never be treated as no user.
                    if secure_desktop::win32_code(&error) == 1008
                        && entry.SessionId == windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId()
                    {
                        sessions.push(entry.SessionId);
                    }
                    continue;
                }
                let token = secure_desktop::Pipe(token);
                if secure_desktop::token_user_sid(token.0).as_deref() == Some(sid) {
                    sessions.push(entry.SessionId);
                }
            }
        }
        WTSFreeMemory(info.cast());
    }
    sessions
}

fn reap_dead(bridges: &mut HashMap<u32, Bridge>) {
    bridges.retain(|_, bridge| unsafe { WaitForSingleObject(bridge.process, 0) != WAIT_OBJECT_0 });
}

fn reconcile(bridges: &mut HashMap<u32, Bridge>, only: Option<u32>, sid: &str) {
    let wanted = active_sessions(sid);
    // 回收不再活跃会话的桥接。
    let stale: Vec<u32> = bridges
        .keys()
        .copied()
        .filter(|s| !wanted.contains(s))
        .collect();
    for session in stale {
        if let Some(bridge) = bridges.remove(&session) {
            terminate(&bridge);
        }
    }
    for session in wanted {
        if let Some(target) = only {
            if target != 0 && target != session {
                continue;
            }
        }
        if bridges.contains_key(&session) {
            continue;
        }
        match spawn_bridge(session) {
            Ok(bridge) => {
                bridges.insert(session, bridge);
            }
            Err(e) => {
                secure_desktop::log_line(&format!("会话 {session} 桥接启动失败: {e}"));
            }
        }
    }
}

fn terminate(bridge: &Bridge) {
    unsafe {
        let _ = SetEvent(bridge.stop.0);
        if WaitForSingleObject(bridge.process, 5000) != WAIT_OBJECT_0 {
            secure_desktop::log_line("桥接停止超时，强制终止");
            let _ = TerminateProcess(bridge.process, 1);
            let _ = WaitForSingleObject(bridge.process, 1000);
        }
    }
}

fn terminate_all(bridges: &mut HashMap<u32, Bridge>) {
    for (_, bridge) in bridges.drain() {
        terminate(&bridge);
    }
}

fn duplicate_bridge_primary_token() -> Result<secure_desktop::Pipe, String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut token,
        )
        .map_err(|e| format!("打开进程令牌失败: {e}"))?;
        let token = secure_desktop::Pipe(token);
        let mut primary = HANDLE::default();
        // SetTokenInformation(TokenSessionId) checks both adjustment rights.
        DuplicateTokenEx(
            token.0,
            TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID | TOKEN_ASSIGN_PRIMARY
                | TOKEN_DUPLICATE | TOKEN_QUERY,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
        .map_err(|e| format!("复制令牌失败: {e}"))?;
        Ok(secure_desktop::Pipe(primary))
    }
}

/// 以目标会话的 SYSTEM 身份启动桥接进程。
fn spawn_bridge(session: u32) -> Result<Bridge, String> {
    unsafe {
        let parent = std::process::id();
        let name = wide(&stop_event_name(parent, session));
        let descriptor = crate::secure_bridge::SecurityDescriptor::from_sddl("O:SYD:P(A;;GA;;;SY)")
            .ok_or("无法创建停止事件的安全描述符")?;
        let event = CreateEventW(
            Some(&descriptor.attributes),
            true,
            false,
            PCWSTR(name.as_ptr()),
        )
        .map_err(|e| format!("创建停止事件失败: {e}"))?;
        let already_exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let stop = secure_desktop::Pipe(event);
        if already_exists {
            return Err("桥接停止事件已存在".into());
        }
        let exe = std::env::current_exe().map_err(|e| format!("定位自身路径失败: {e}"))?;
        let primary = duplicate_bridge_primary_token()?;
        SetTokenInformation(
            primary.0,
            TokenSessionId,
            (&session as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .map_err(|e| format!("设置令牌会话失败: {e}"))?;
        let mut desktop = wide(r"winsta0\default");
        let mut command = wide(&format!(
            "\"{}\" --secure-desktop-bridge {session} {parent}",
            exe.display()
        ));
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        CreateProcessAsUserW(
            primary.0,
            PCWSTR::null(),
            PWSTR(command.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup,
            &mut info,
        )
        .map_err(|e| format!("CreateProcessAsUserW 失败: {e}"))?;
        let _ = CloseHandle(info.hThread);
        // 校验子进程确实落在目标会话（令牌会话设置偶尔被策略拒绝）。
        let mut child_session = 0u32;
        if ProcessIdToSessionId(info.dwProcessId, &mut child_session).is_err()
            || child_session != session
        {
            let _ = TerminateProcess(info.hProcess, 0);
            let _ = CloseHandle(info.hProcess);
            return Err(format!("桥接落在会话 {child_session}，期望 {session}"));
        }
        Ok(Bridge {
            process: info.hProcess,
            stop,
        })
    }
}

pub(crate) fn stop_event_name(parent: u32, session: u32) -> String {
    format!(r"Global\{SERVICE_NAME}-stop-{parent}-{session}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

    #[test]
    fn bridge_token_grants_both_session_adjustment_rights() {
        let primary = duplicate_bridge_primary_token().expect("duplicate the test process token");
        let session = secure_desktop::current_session_id();
        // The copy belongs to this test. Windows must reach the caller privilege
        // check even when the test runner lacks the service's SeTcbPrivilege.
        let result = unsafe {
            SetTokenInformation(
                primary.0,
                TokenSessionId,
                (&session as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        if let Err(error) = result {
            assert_eq!(
                secure_desktop::win32_code(&error),
                ERROR_PRIVILEGE_NOT_HELD.0,
                "unexpected failure while setting the duplicate token session: {error}"
            );
        }
    }
}
