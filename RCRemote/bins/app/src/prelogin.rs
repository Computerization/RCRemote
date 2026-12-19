//! Pre-login hosting: keep the device reachable from boot, before anyone signs in.
//!
//! Windows keeps the sign-in screen (LogonUI) on the `Winlogon` desktop of the
//! console session. No user process exists yet, so the GUI cannot run. The
//! secure-desktop service starts a SYSTEM bridge inside every session; when a
//! session has no signed-in user (boot → sign-in, sign-out, switch user) that
//! bridge additionally hosts the sign-in screen itself:
//!
//!   * the capture thread attaches to `WinSta0\Winlogon` and captures it with
//!     GDI; `poll_desktop()` then reports the desktop as available;
//!   * the ordinary Hub worker runs against the machine-scoped profile the
//!     signed-in user published, so the device shows online and accepts the
//!     same connections as the GUI;
//!   * a direct QUIC listener serves the LAN connection code the GUI uses;
//!   * the standard `server` session path serves controllers, so a controller
//!     can type the password on the remote sign-in screen.
//!
//! A supervisor thread runs for the lifetime of the bridge. It hosts the
//! sign-in screen whenever the session has no user and hands back to the GUI as
//! soon as a user signs in, so a later sign-out returns control to the remote
//! host again.
//!
//! The machine-scoped files hold only what the pre-login host needs: the Hub
//! profile the user already enrolled with, the LAN connection code and the
//! device identity seed. They are written by the GUI under
//! `%ProgramData%\RCRemoteSecureDesktop\prelogin`, whose ACL admits only
//! SYSTEM, Administrators and the enrolled user.

#![cfg(windows)]

use crate::secure_desktop;
use rcremote::proto::{Reader, Writer};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{GetCurrentThreadId, WaitForSingleObject};

/// Poll cadence while waiting for the sign-in screen or for the user to sign in.
const POLL: Duration = Duration::from_millis(500);
/// The sign-in screen may flip through other desktops for a moment during a
/// sign-in; require it to be gone this long before handing over.
const HANDOFF: Duration = Duration::from_millis(500);
const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;

static RUNNING: AtomicBool = AtomicBool::new(false);

/// Subdirectory the installer grants the enrolled user write access to; the
/// pre-login host (SYSTEM) reads what the GUI publishes here.
fn state_dir() -> PathBuf {
    secure_desktop::program_data_dir()
        .expect("ProgramData is required for secure pre-login state")
        .join("prelogin")
}

/// Machine-scoped copy of the signed-in user's Hub profile.
pub(crate) fn profile_path() -> PathBuf {
    state_dir().join("prelogin-profile.dpapi")
}

/// Machine-scoped LAN connection code and device identity seed.
pub(crate) fn access_path() -> PathBuf {
    state_dir().join("prelogin-access.dpapi")
}

/// Does this session currently have a signed-in user? `false` means the
/// sign-in screen (or a lock during switch-user) is what a controller sees.
pub(crate) fn session_has_user(session: u32) -> Option<bool> {
    let mut token = HANDLE::default();
    match unsafe { WTSQueryUserToken(session, &mut token) } {
        Ok(()) => {
            let _ = unsafe { CloseHandle(token) };
            Some(true)
        }
        Err(error) if secure_desktop::win32_code(&error) == 1008 => Some(false),
        Err(_) => None,
    }
}

/// Publish the signed-in user's Hub profile with machine scope so the
/// pre-login host reaches the same Hub device. Empty bytes withdraw it.
pub(crate) fn publish_profile(profile_bytes: &[u8]) -> Result<(), String> {
    let path = profile_path();
    if profile_bytes.is_empty() {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        };
    }
    crate::dpapi::write_machine_protected(path, profile_bytes)
}

/// Remove the published code before rotating it, so an old code cannot return
/// after reboot if writing its replacement fails.
pub(crate) fn withdraw_access() -> Result<(), String> {
    match std::fs::remove_file(access_path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Publish the LAN connection code and device seed for the pre-login host.
/// Best effort: without it the pre-login host only serves Hub connections.
pub(crate) fn publish_access(port: u16, token: &str, seed: &[u8]) -> Result<(), String> {
    let mut writer = Writer::new();
    writer.u16(port).str(token).bytes(seed);
    crate::dpapi::write_machine_protected(access_path(), &writer.finish())
}

/// Read an enrolled-user publication without following a file reparse point.
/// The installer protects the parent directory against replacement.
pub(crate) fn read_published(path: &std::path::Path, limit: u64) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let file = match std::fs::OpenOptions::new().read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let meta = file.metadata().map_err(|error| error.to_string())?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || meta.len() > limit {
        return Err("预登录文件无效或超出大小限制".into());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > limit { return Err("预登录文件超出大小限制".into()); }
    Ok(Some(bytes))
}

struct Access {
    port: u16,
    token: String,
    seed: Vec<u8>,
}

fn load_access() -> Option<Access> {
    let encrypted = read_published(&access_path(), 4096).ok()??;
    let clear = crate::dpapi::protected_machine(&encrypted, false).ok()?;
    let mut reader = Reader::new(&clear);
    let port = reader.u16().ok()?;
    let token = reader.str().ok()?;
    let seed = reader.rest().to_vec();
    if token.is_empty() || seed.len() != 32 {
        return None;
    }
    Some(Access { port, token, seed })
}

// ---------------------------------------------------------------------------
// Desktop attachment
// ---------------------------------------------------------------------------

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

/// Is the sign-in / secure desktop the one a controller would see right now?
pub(crate) fn winlogon_is_input() -> bool {
    let desktop = unsafe {
        OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(GENERIC_ALL_ACCESS),
        )
    };
    let Ok(desktop) = desktop else { return false };
    let name = desktop_name(desktop);
    let _ = unsafe { CloseDesktop(desktop) };
    name.as_deref() == Some("Winlogon")
}

/// Keeps the calling thread on `WinSta0\Winlogon` so GDI BitBlt reaches the
/// sign-in screen. Dropping restores the thread's previous desktop.
pub(crate) struct Attached {
    previous: HDESK,
    winlogon: HDESK,
}

impl Attached {
    pub(crate) fn attach() -> Option<Self> {
        let previous = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
        let desktop = unsafe {
            OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(GENERIC_ALL_ACCESS),
            )
        }
        .ok()?;
        if desktop_name(desktop).as_deref() != Some("Winlogon") {
            let _ = unsafe { CloseDesktop(desktop) };
            return None;
        }
        if unsafe { SetThreadDesktop(desktop) }.is_err() {
            let _ = unsafe { CloseDesktop(desktop) };
            return None;
        }
        secure_desktop::log_line(&format!(
            "预登录托管：采集线程已附着 Winlogon 桌面 tid={}",
            unsafe { GetCurrentThreadId() }
        ));
        Some(Self {
            previous,
            winlogon: desktop,
        })
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        unsafe {
            let _ = SetThreadDesktop(self.previous);
            let _ = CloseDesktop(self.winlogon);
        }
    }
}

// ---------------------------------------------------------------------------
// Host entry
// ---------------------------------------------------------------------------

/// Supervisor started once per session bridge. Hosts the sign-in screen
/// whenever the session has no user (boot, sign-out, switch user) and hands
/// back to the GUI as soon as a user signs in. It keeps watching so a later
/// sign-out returns control to the remote host again.
pub(crate) fn host(session: u32, stop: HANDLE, parent: HANDLE) -> i32 {
    if session == 0 || secure_desktop::current_session_id() != session {
        return 1;
    }
    let stopping = || unsafe {
        WaitForSingleObject(stop, 0) == WAIT_OBJECT_0
            || WaitForSingleObject(parent, 0) == WAIT_OBJECT_0
            || rcremote::util::is_shutdown()
    };
    while !stopping() {
        if session_has_user(session) == Some(false) && winlogon_is_input() {
            host_once(session, &stopping);
            // Keep the ended flag set until the next host starts, so old
            // sessions cannot resume privileged operations after handover.
            RUNNING.store(false, Ordering::Release);
        }
        std::thread::sleep(POLL);
    }
    0
}

/// Host the sign-in screen until a user signs in, then return.
fn host_once(session: u32, stopping: &impl Fn() -> bool) -> i32 {
    let access = load_access();
    let device = access
        .as_ref()
        .and_then(|access| rcremote::session::DeviceKey::from_seed(&access.seed).ok());
    let hub_ready = crate::hub::LocalProfile::machine(profile_path()).has_token();
    if device.is_none() && !hub_ready {
        secure_desktop::log_line("预登录托管：用户尚未发布连接码或组织服务配置，退出");
        return 1;
    }
    if let Some(device) = device {
        crate::device::install_override(device);
    }
    let _ = std::env::set_current_dir(std::env::temp_dir());
    RUNNING.store(true, Ordering::Release);
    crate::server::set_prelogin(true);
    secure_desktop::log_line(&format!(
        "预登录托管启动 session={session} pid={} lan={} hub={}",
        std::process::id(),
        access.is_some(),
        hub_ready
    ));

    let platform = crate::hub::PlatformHost::default();
    let grants = platform.grants.clone();
    let controllers = platform.controllers.clone();
    let direct_address = access.as_ref().and_then(|access| {
        rcremote::nat::local_ipv4().filter(|ip| !ip.is_loopback())
            .map(|ip| std::net::SocketAddrV4::new(ip, access.port))
    });
    let mut agent = hub_ready.then(|| crate::hub::Agent::with_machine_profile(platform));
    if let Some(agent) = agent.as_mut() {
        agent.update_addresses(direct_address.into_iter().collect());
    }
    let listener = access.and_then(|access| {
        let listener =
            rcremote::quic::Listener::bind((std::net::Ipv4Addr::UNSPECIFIED, access.port)).ok()?;
        let config = std::sync::Arc::new(crate::server::ServerConfig {
            port: access.port,
            token: std::sync::Arc::new(std::sync::Mutex::new(access.token.clone())),
            organization_grants: Some(grants),
            controllers: Some(controllers),
            prelogin: true,
            ..Default::default()
        });
        std::thread::Builder::new()
            .name("prelogin-listener".into())
            .spawn(move || {
                if let Err(error) = crate::server::run_listener(config, listener) {
                    secure_desktop::log_line(&format!("预登录监听退出: {error}"));
                }
            })
            .ok()
    });

    let result = serve(session, agent.as_mut(), stopping);
    crate::server::end_prelogin();
    if let Some(agent) = agent.take() {
        drop(agent);
    }
    // Let the listener thread observe the handover before this bridge resumes
    // its pipe role; the controller reconnects to the signed-in user's GUI.
    if let Some(listener) = listener {
        let _ = listener.join();
    }
    // Only after an actual sign-in, start the enrolled user's normal GUI with
    // that user's token and environment. Its single-instance guard handles an
    // already-running copy without changing the user's startup preference.
    if !stopping() && session_has_user(session) == Some(true) {
        if let Err(error) = start_user_gui(session) {
            secure_desktop::log_line(&format!("登录后启动桌面进程失败: {error}"));
        }
    }
    secure_desktop::log_line("预登录托管退出");
    result
}

fn start_user_gui(session: u32) -> Result<(), String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::Threading::{CreateProcessAsUserW, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW};
    let config = secure_desktop::Config::load()?;
    let executable = config.client_path.ok_or("未配置桌面程序")?;
    let expected_sid = config.user_sid.ok_or("未登记用户")?;
    let mut token = HANDLE::default();
    unsafe { WTSQueryUserToken(session, &mut token) }.map_err(|e| e.to_string())?;
    let token = secure_desktop::Pipe(token);
    if secure_desktop::token_user_sid(token.0).as_deref() != Some(expected_sid.as_str()) {
        return Err("当前登录用户与登记账号不同".into());
    }
    let mut environment = std::ptr::null_mut();
    unsafe { CreateEnvironmentBlock(&mut environment, token.0, false) }.map_err(|e| e.to_string())?;
    let app = secure_desktop::wide(&executable.to_string_lossy());
    let mut command = secure_desktop::wide(&format!("\"{}\"", executable.display()));
    let mut desktop = secure_desktop::wide(r"winsta0\default");
    let startup = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()), ..Default::default() };
    let mut info = PROCESS_INFORMATION::default();
    let result = unsafe { CreateProcessAsUserW(token.0, PCWSTR(app.as_ptr()), PWSTR(command.as_mut_ptr()),
        None, None, false, CREATE_UNICODE_ENVIRONMENT, Some(environment), PCWSTR::null(), &startup, &mut info) };
    unsafe { let _ = DestroyEnvironmentBlock(environment); }
    result.map_err(|e| e.to_string())?;
    unsafe { let _ = CloseHandle(info.hThread); let _ = CloseHandle(info.hProcess); }
    Ok(())
}

fn serve(
    session: u32,
    mut agent: Option<&mut crate::hub::Agent>,
    stopping: &impl Fn() -> bool,
) -> i32 {
    let mut handoff_since: Option<Instant> = None;
    loop {
        if stopping() {
            return 0;
        }
        if let Some(agent) = agent.as_deref_mut() {
            let _ = agent.poll();
        }
        if session_has_user(session) == Some(true) && !winlogon_is_input() {
            // A user signed in: the desktop is theirs and the GUI will host.
            let since = *handoff_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= HANDOFF {
                secure_desktop::log_line("预登录托管：用户已登录，交还给桌面进程");
                return 0;
            }
        } else {
            handoff_since = None;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_file_read_checks_size_and_regular_file() {
        let path = std::env::temp_dir().join(format!("rcr-published-{}", rcremote::crypto::gen_token()));
        std::fs::write(&path, b"1234").unwrap();
        assert_eq!(read_published(&path, 4).unwrap().unwrap(), b"1234");
        assert!(read_published(&path, 3).is_err());
        assert!(!matches!(read_published(&std::env::temp_dir(), 100), Ok(Some(_))));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn access_round_trips_through_machine_scope() {
        let original = access_path();
        let path = std::env::temp_dir().join(format!(
            "rcr-prelogin-{}.dpapi",
            rcremote::crypto::gen_token()
        ));
        let mut writer = Writer::new();
        writer.u16(9000).str("abc").bytes(&[7u8; 32]);
        crate::dpapi::write_machine_protected(path.clone(), &writer.finish()).unwrap();
        let encrypted = std::fs::read(&path).unwrap();
        let clear = crate::dpapi::protected_machine(&encrypted, false).unwrap();
        let mut reader = Reader::new(&clear);
        assert_eq!(reader.u16().unwrap(), 9000);
        assert_eq!(reader.str().unwrap(), "abc");
        assert_eq!(reader.rest(), &[7u8; 32]);
        let _ = std::fs::remove_file(path);
        assert!(original.ends_with("prelogin-access.dpapi"));
    }
}
