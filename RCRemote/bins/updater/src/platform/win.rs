use super::{invalid, Result};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::OpenOptionsExt,
    io::AsRawHandle,
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::null_mut;
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::*,
    NetworkManagement::IpHelper::{GetExtendedUdpTable, UDP_TABLE_OWNER_PID},
    Security::{
        EqualSid, GetLengthSid, GetTokenInformation, TokenElevation, TokenSessionId, TokenUser,
        TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::*,
    System::Com::CoTaskMemFree,
    System::Registry::{RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ},
    System::SystemInformation::GetSystemDirectoryW,
    System::{Diagnostics::ToolHelp::*, Threading::*},
    UI::Shell::{
        FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Programs,
        SHGetKnownFolderPath, ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC,
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    },
    UI::WindowsAndMessaging::*,
};

fn known_folder(id: &windows_sys::core::GUID) -> Result<PathBuf> {
    let mut name = null_mut();
    let hr = unsafe { SHGetKnownFolderPath(id, 0, null_mut(), &mut name) };
    if hr < 0 || name.is_null() {
        return Err(io::Error::other(format!(
            "known folder lookup failed ({hr:#x})"
        )));
    }
    let mut len = 0;
    while unsafe { *name.add(len) } != 0 {
        len += 1;
    }
    let value = std::ffi::OsString::from_wide(unsafe { std::slice::from_raw_parts(name, len) });
    unsafe { CoTaskMemFree(name.cast()) };
    Ok(value.into())
}

pub(super) fn local_app_data() -> Result<PathBuf> {
    known_folder(&FOLDERID_LocalAppData)
}

#[path = "../../../windows_install.rs"]
mod windows_install;
pub(super) use windows_install::machine_exe;

pub(super) fn retarget_legacy_shortcuts(images: &[PathBuf], machine: &Path) -> Result<()> {
    if images.is_empty() {
        return Ok(());
    }
    let desktop = known_folder(&FOLDERID_Desktop)?;
    let programs = known_folder(&FOLDERID_Programs)?;
    redirect_shortcuts(images, machine, &desktop, &programs)
}

fn system_powershell() -> Result<PathBuf> {
    let mut system = [0u16; 32768];
    let length = unsafe { GetSystemDirectoryW(system.as_mut_ptr(), system.len() as u32) };
    if length == 0 || length as usize >= system.len() {
        return Err(invalid());
    }
    Ok(
        PathBuf::from(std::ffi::OsString::from_wide(&system[..length as usize]))
            .join(r"WindowsPowerShell\v1.0\powershell.exe"),
    )
}

fn redirect_shortcuts(
    images: &[PathBuf],
    machine: &Path,
    desktop: &Path,
    programs: &Path,
) -> Result<()> {
    let mut targets = Vec::new();
    for image in images {
        let image = std::fs::canonicalize(image).and_then(super::local_path)?;
        let name: Vec<_> = image.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut short = [0u16; 32768];
        let size =
            unsafe { GetShortPathNameW(name.as_ptr(), short.as_mut_ptr(), short.len() as u32) };
        if size > 0 && (size as usize) < short.len() {
            let path = std::ffi::OsString::from_wide(&short[..size as usize]);
            if let Ok(alias) = super::local_path(path.into()) {
                targets.push(alias.to_string_lossy().into_owned());
            }
        }
        targets.push(image.to_string_lossy().into_owned());
    }
    let script = r"
$ErrorActionPreference = 'Stop'
$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')
$shell = New-Object -ComObject WScript.Shell
$targets = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
foreach ($target in $env:RCR_LINK_OLD.Split('|')) { [void]$targets.Add($target) }
$paths = @(
    [IO.Path]::Combine($env:RCR_LINK_DESKTOP, 'RCRemote.lnk')
    [IO.Path]::Combine($env:RCR_LINK_PROGRAMS, 'RCRemote.lnk')
    [IO.Path]::Combine($env:RCR_LINK_PROGRAMS, 'RCRemote', 'RCRemote.lnk')
)
$failed = $false
foreach ($path in $paths) {
    try {
        if (![IO.File]::Exists($path) -or ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint)) { continue }
        $link = $shell.CreateShortcut($path)
        if (![IO.Path]::IsPathRooted($link.TargetPath)) { continue }
        $target = [IO.Path]::GetFullPath($link.TargetPath)
        if ($targets.Contains($target)) {
            $link.TargetPath = $env:RCR_LINK_MACHINE
            $link.WorkingDirectory = [IO.Path]::GetDirectoryName($env:RCR_LINK_MACHINE)
            $link.Save()
        }
    } catch {
        [Console]::Error.WriteLine($_.Exception.Message)
        $failed = $true
    }
}
if ($failed) { exit 1 }
";
    let output = Command::new(system_powershell()?)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .env("RCR_LINK_OLD", targets.join("|"))
        .env("RCR_LINK_MACHINE", machine)
        .env("RCR_LINK_DESKTOP", desktop)
        .env("RCR_LINK_PROGRAMS", programs)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "shortcut handoff failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

const RUN_KEY: windows_sys::core::PCWSTR =
    windows_sys::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_NAME: windows_sys::core::PCWSTR = windows_sys::w!("RCRemote");

fn user_string(
    key: windows_sys::core::PCWSTR,
    name: windows_sys::core::PCWSTR,
) -> Result<Option<String>> {
    let mut value = vec![0u16; 32768];
    let mut bytes = (value.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_REG_SZ,
            null_mut(),
            value.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(Some(String::from_utf16_lossy(
        &value[..(bytes as usize / 2).saturating_sub(1)],
    )))
}

pub(super) fn legacy_startup_exe() -> Result<Option<PathBuf>> {
    Ok(user_string(RUN_KEY, RUN_NAME)?.and_then(|value| {
        let path = value.strip_prefix('"')?.strip_suffix('"')?;
        super::local_path(PathBuf::from(path)).ok()
    }))
}

pub(super) fn registered_legacy_install() -> Result<Option<PathBuf>> {
    use windows_install::UNINSTALL_KEY as KEY;
    let Some(path) = user_string(KEY, windows_sys::w!("InstallLocation"))? else {
        return Ok(None);
    };
    let Some(command) = user_string(KEY, windows_sys::w!("UninstallString"))? else {
        return Ok(None);
    };
    let directory = super::local_path(PathBuf::from(path))?;
    let Some(uninstaller) = command
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'))
    else {
        return Ok(None);
    };
    let uninstaller = super::local_path(PathBuf::from(uninstaller))?;
    let name = uninstaller
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let is_inno = name
        .strip_prefix("unins")
        .and_then(|name| name.strip_suffix(".exe"))
        .is_some_and(|index| index.len() == 3 && index.bytes().all(|c| c.is_ascii_digit()));
    if !is_inno
        || !fixed_disk(&directory)
        || !uninstaller
            .parent()
            .is_some_and(|parent| super::same_path(parent, &directory))
    {
        return Ok(None);
    }
    let _directory = pin_directories(&directory)?;
    let _uninstaller = read_locked(&uninstaller)?;
    let _record = read_locked(&uninstaller.with_extension("dat"))?;
    Ok(Some(directory.join("rcr.exe")))
}

pub(super) fn retarget_legacy_startup(legacy: &Path) -> Result<()> {
    if !legacy_startup_exe()?.is_some_and(|path| super::same_path(&path, legacy)) {
        return Ok(());
    }
    let target = machine_exe()?;
    let new_value: Vec<u16> = Some(u16::from(b'"'))
        .into_iter()
        .chain(target.as_os_str().encode_wide())
        .chain([u16::from(b'"'), 0])
        .collect();
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_NAME,
            REG_SZ,
            new_value.as_ptr().cast(),
            (new_value.len() * 2) as u32,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

pub(super) enum ElevatedSetup {
    Consent(Handle),
    Brokered { token: String, deadline: Instant },
}

impl ElevatedSetup {
    pub(super) fn start(path: &Path, token: &str) -> Result<Self> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let parameters: Vec<u16> = format!(
            "/RCRUPDATE={token} /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /RESTARTEXITCODE=3010"
        )
        .encode_utf16()
        .chain(Some(0))
        .collect();
        let mut directory = [0u16; 32768];
        let length = unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) };
        if length == 0 || length as usize >= directory.len() {
            return Err(invalid());
        }
        let mut launch: SHELLEXECUTEINFOW = unsafe { zeroed() };
        launch.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        launch.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
        launch.lpVerb = windows_sys::w!("runas");
        launch.lpFile = path.as_ptr();
        launch.lpParameters = parameters.as_ptr();
        launch.lpDirectory = directory.as_ptr();
        launch.nShow = SW_HIDE;
        checked(unsafe { ShellExecuteExW(&mut launch) })?;
        Ok(Self::Consent(Handle::new(launch.hProcess)?))
    }

    pub(super) fn brokered(token: &str) -> Self {
        Self::Brokered { token: token.into(), deadline: Instant::now() + Duration::from_secs(420) }
    }

    pub(super) fn try_wait(&self) -> Result<Option<u32>> {
        match self {
            Self::Consent(process) => {
                if alive(process)? { return Ok(None); }
                let mut code = 0;
                checked(unsafe { GetExitCodeProcess(process.0, &mut code) })?;
                Ok(Some(code))
            }
            Self::Brokered { token, deadline } => {
                if broker_event(token, "done")? == Some(true) {
                    return Ok(Some(if broker_event(token, "ok")? == Some(true) { 0 } else { 20 }));
                }
                if Instant::now() >= *deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(None)
            }
        }
    }

    pub(super) fn wait(&self) -> Result<u32> {
        loop {
            if let Some(code) = self.try_wait()? {
                return Ok(code);
            }
            sleep(Duration::from_millis(150));
        }
    }
}

fn broker_event(token: &str, suffix: &str) -> Result<Option<bool>> {
    let name: Vec<u16> = format!(r"Local\RCRemote-update-{token}-broker-{suffix}").encode_utf16().chain(Some(0)).collect();
    let handle = unsafe { OpenEventW(SYNCHRONIZE, 0, name.as_ptr()) };
    if handle.is_null() && unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    let event = Handle::new(handle)?;
    match unsafe { WaitForSingleObject(event.0, 0) } {
        WAIT_OBJECT_0 => Ok(Some(true)),
        WAIT_TIMEOUT => Ok(Some(false)),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Machine Setup closes the client after preparation. A rejected request or a
/// worker failure can finish first, while the original client is still running.
pub(super) fn wait_for_broker_or_parent(token: &str, parent: &Handle) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut connected = false;
    while alive(parent)? {
        match broker_event(token, "done")? {
            Some(true) => return Ok(false),
            Some(false) => connected = true,
            None if connected || Instant::now() >= deadline => return Ok(false),
            None => {}
        }
        sleep(Duration::from_millis(100));
    }
    Ok(true)
}

pub(super) struct UpdateEvents {
    ready: Handle,
    accept: Handle,
    reject: Handle,
    rollback: Handle,
}

impl UpdateEvents {
    pub(super) fn open(token: &str) -> Result<Self> {
        let open = |name, access| {
            let path: Vec<u16> = format!("Local\\RCRemote-update-{token}-{name}")
                .encode_utf16()
                .chain(Some(0))
                .collect();
            Handle::new(unsafe { OpenEventW(access, 0, path.as_ptr()) })
        };
        Ok(Self {
            ready: open("ready", SYNCHRONIZE)?,
            accept: open("accept", EVENT_MODIFY_STATE)?,
            reject: open("reject", EVENT_MODIFY_STATE)?,
            rollback: open("rollback", SYNCHRONIZE)?,
        })
    }

    pub(super) fn ready(&self) -> Result<bool> {
        alive(&self.ready).map(|pending| !pending)
    }

    pub(super) fn vote(&self, accepted: bool) -> Result<()> {
        let signal = if accepted { &self.accept } else { &self.reject };
        checked(unsafe { SetEvent(signal.0) })
    }

    pub(super) fn rollback_requested(&self) -> Result<bool> {
        alive(&self.rollback).map(|pending| !pending)
    }
}

pub(super) struct Handle(HANDLE);
impl Handle {
    fn new(raw: HANDLE) -> Result<Self> {
        if raw == INVALID_HANDLE_VALUE || raw.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(raw))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn token(process: HANDLE) -> Result<Handle> {
    let mut raw = null_mut();
    checked(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) })?;
    Handle::new(raw)
}

fn token_user(token: &Handle) -> Result<Vec<usize>> {
    let mut len = 0;
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len);
    }
    if len < size_of::<TOKEN_USER>() as u32 || len > 65536 {
        return Err(invalid());
    }
    let mut buffer = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    checked(unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    })?;
    Ok(buffer)
}

pub(super) fn require_unelevated() -> Result<()> {
    let token = token(unsafe { GetCurrentProcess() })?;
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0;
    checked(unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    })?;
    if elevation.TokenIsElevated == 0 {
        Ok(())
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

fn checked(value: BOOL) -> Result<()> {
    if value == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn parent(pid: u32) -> Result<Handle> {
    let snapshot = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    checked(unsafe { Process32FirstW(snapshot.0, &mut entry) })?;
    loop {
        if entry.th32ProcessID == std::process::id() {
            if entry.th32ParentProcessID != pid || pid == 0 {
                return Err(invalid());
            }
            break;
        }
        checked(unsafe { Process32NextW(snapshot.0, &mut entry) })?;
    }
    let process = Handle::new(unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid)
    })?;
    let current = unsafe { GetCurrentProcess() };
    if creation_time(process.0)? > creation_time(current)? {
        return Err(invalid());
    }
    let ancestor = token_user(&token(process.0)?)?;
    let own = token_user(&token(current)?)?;
    let left = unsafe { &*ancestor.as_ptr().cast::<TOKEN_USER>() };
    let right = unsafe { &*own.as_ptr().cast::<TOKEN_USER>() };
    checked(unsafe { EqualSid(left.User.Sid, right.User.Sid) })?;
    Ok(process)
}

fn creation_time(process: HANDLE) -> Result<u64> {
    let [mut created, mut exited, mut kernel, mut user]: [FILETIME; 4] = unsafe { zeroed() };
    checked(unsafe {
        GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user)
    })?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

pub(super) fn process_image(process: &Handle) -> Result<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    let mut len = buffer.len() as u32;
    checked(unsafe { QueryFullProcessImageNameW(process.0, 0, buffer.as_mut_ptr(), &mut len) })?;
    Ok(std::ffi::OsString::from_wide(&buffer[..len as usize]).into())
}

fn token_session(token: &Handle) -> Result<u32> {
    let (mut session, mut len) = (0u32, 0);
    checked(unsafe {
        GetTokenInformation(
            token.0,
            TokenSessionId,
            (&mut session as *mut u32).cast(),
            size_of::<u32>() as u32,
            &mut len,
        )
    })?;
    Ok(session)
}

struct LegacyWindow {
    pid: u32,
    process: HANDLE,
    found: bool,
}

unsafe extern "system" fn close_legacy_window(window: HWND, parameter: LPARAM) -> BOOL {
    let target = unsafe { &mut *(parameter as *mut LegacyWindow) };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    if pid == target.pid {
        let mut title = [0u16; 32];
        let length = unsafe { GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32) };
        if length == 8
            && String::from_utf16_lossy(&title[..8]) == "RCRemote"
            && unsafe { WaitForSingleObject(target.process, 0) } == WAIT_TIMEOUT
        {
            target.found = true;
            unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
        }
    }
    1
}

pub(super) fn close_legacy_clients(images: &[PathBuf]) -> Result<()> {
    if images.is_empty() {
        return Ok(());
    }
    let own_token = token(unsafe { GetCurrentProcess() })?;
    let own_session = token_session(&own_token)?;
    let own_user = token_user(&own_token)?;
    let own_sid = unsafe { (*own_user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let snapshot = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    checked(unsafe { Process32FirstW(snapshot.0, &mut entry) })?;
    loop {
        let name_len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..name_len]);
        if name.eq_ignore_ascii_case("rcr.exe") {
            close_checked_legacy_client(entry.th32ProcessID, images, own_sid, own_session)?;
        }
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(())
            } else {
                Err(error)
            };
        }
    }
}

fn close_checked_legacy_client(
    pid: u32,
    images: &[PathBuf],
    own_sid: *mut std::ffi::c_void,
    own_session: u32,
) -> Result<()> {
    let query = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
    let Ok(process) = Handle::new(query) else {
        return Ok(());
    };
    let Ok(image) = process_image(&process).and_then(super::local_path) else {
        return Ok(());
    };
    let Ok(candidate) = token(process.0) else {
        return Ok(());
    };
    if token_session(&candidate)? != own_session {
        return Ok(());
    }
    let user = token_user(&candidate)?;
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    if unsafe { EqualSid(own_sid, sid) } == 0 {
        return Ok(());
    }
    // Windows can report the original 8.3 spelling of a running image.
    if !fixed_disk(&image) {
        return Ok(());
    }
    let Ok(image) = std::fs::canonicalize(image).and_then(super::local_path) else {
        return Ok(());
    };
    if !images
        .iter()
        .any(|expected| super::same_path(expected, &image))
    {
        return Ok(());
    }
    let marker = legacy_gui_marker(&image, pid, own_sid);
    let deadline = Instant::now() + Duration::from_secs(1);
    while alive(&process)? {
        let mut window = LegacyWindow {
            pid,
            process: process.0,
            found: false,
        };
        unsafe {
            EnumWindows(
                Some(close_legacy_window),
                (&mut window as *mut LegacyWindow) as LPARAM,
            )
        };
        if window.found {
            return close_legacy_process(pid, &process);
        }
        if Instant::now() >= deadline {
            // The application's per-process GUI marker also covers startup or a
            // hidden root. A headless rcr.exe owns neither a window nor this marker.
            if marker.as_ref().is_some_and(|name| {
                Handle::new(unsafe { OpenEventW(SYNCHRONIZE, 0, name.as_ptr()) }).is_ok()
            }) {
                return close_legacy_process(pid, &process);
            }
            break;
        }
        sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn legacy_gui_marker(image: &Path, pid: u32, sid: *mut std::ffi::c_void) -> Option<Vec<u16>> {
    // The v1.8.52 GUI instance contract hashes the raw SID and canonical install path.
    let canonical = std::fs::canonicalize(image).ok()?;
    let directory = canonical.parent()?.as_os_str().to_ascii_lowercase();
    let sid = unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize) };
    let mut hash = Sha256::new();
    hash.update(sid);
    for unit in directory.encode_wide() {
        hash.update(unit.to_le_bytes());
    }
    Some(
        format!(r"Local\RCRemote.Gui.v1.{:x}.{pid}", hash.finalize())
            .encode_utf16()
            .chain(Some(0))
            .collect(),
    )
}

fn close_legacy_process(pid: u32, process: &Handle) -> Result<()> {
    match unsafe { WaitForSingleObject(process.0, 2_000) } {
        WAIT_OBJECT_0 => return Ok(()),
        WAIT_TIMEOUT => {}
        _ => return Err(io::Error::last_os_error()),
    }
    let close = Handle::new(unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    });
    if !alive(process)? {
        return Ok(());
    }
    let close = close?;
    if creation_time(close.0)? != creation_time(process.0)? {
        return Err(invalid());
    }
    checked(unsafe { TerminateProcess(close.0, 0) })?;
    match unsafe { WaitForSingleObject(process.0, 5_000) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(io::ErrorKind::TimedOut.into()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(super) fn fixed_disk(path: &Path) -> bool {
    path.ancestors()
        .find(|parent| parent.has_root() && parent.parent().is_none())
        .is_some_and(|root| {
            let name: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe { GetDriveTypeW(name.as_ptr()) == 3 }
        })
}

pub(super) fn alive(process: &Handle) -> Result<bool> {
    match unsafe { WaitForSingleObject(process.0, 0) } {
        WAIT_OBJECT_0 => Ok(false),
        WAIT_TIMEOUT => Ok(true),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(super) fn wait_parent(process: &Handle) -> Result<()> {
    if unsafe { WaitForSingleObject(process.0, INFINITE) } == WAIT_OBJECT_0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn info(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = unsafe { zeroed() };
    checked(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    Ok(info)
}

pub(super) fn pin_directory(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let attrs = info(&file)?.dwFileAttributes;
    if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 || attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid());
    }
    Ok(file)
}

pub(super) fn pin_directories(path: &Path) -> Result<Vec<File>> {
    let mut parents: Vec<_> = path
        .ancestors()
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    parents.reverse();
    parents.into_iter().map(pin_directory).collect()
}

pub(super) fn plain_file(path: &Path, mut options: OpenOptions) -> Result<File> {
    let file = options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let info = info(&file)?;
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0
        || info.nNumberOfLinks != 1
    {
        return Err(invalid());
    }
    Ok(file)
}

pub(super) fn read_locked(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).share_mode(FILE_SHARE_READ);
    plain_file(path, options)
}

pub(super) fn pin_setup_log(path: &Path) -> Result<File> {
    // Open with no data access so Inno can create/truncate the log while the
    // name is pinned against replacement. Never truncate an unverified entry.
    let mut options = OpenOptions::new();
    options
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    match plain_file(path, options.clone()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            plain_file(path, options)
        }
        other => other,
    }
}

pub(super) fn create_for_rename(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .share_mode(0);
    plain_file(path, options)
}

pub(super) fn replace(source: &File, destination: &Path) -> Result<()> {
    let destination: Vec<u16> = destination.as_os_str().encode_wide().collect();
    let name_bytes = destination.len() * 2;
    let size = (std::mem::offset_of!(FILE_RENAME_INFO, FileName) + name_bytes)
        .max(size_of::<FILE_RENAME_INFO>());
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    unsafe {
        (*info).Anonymous.ReplaceIfExists = 1;
        (*info).FileNameLength = name_bytes as u32;
        std::ptr::copy_nonoverlapping(
            destination.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName).cast(),
            destination.len(),
        );
        checked(SetFileInformationByHandle(
            source.as_raw_handle(),
            FileRenameInfo,
            info.cast(),
            size as u32,
        ))
    }
}

pub(super) fn remove_owned(path: &Path) {
    let mut options = OpenOptions::new();
    options
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    if let Ok(file) = plain_file(path, options) {
        let disposition = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        };
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfoEx,
                (&disposition as *const FILE_DISPOSITION_INFO_EX).cast(),
                size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
            )
        } == 0
        {
            let legacy = FILE_DISPOSITION_INFO { DeleteFile: 1 };
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&legacy as *const FILE_DISPOSITION_INFO).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                );
            }
        }
    }
}

pub(super) fn has_listener(pid: u32) -> Result<bool> {
    let mut size = 0;
    for _ in 0..5 {
        if size > 16 * 1024 * 1024 {
            return Err(invalid());
        }
        let mut words = vec![0u32; (size as usize).div_ceil(4)];
        let buffer = if words.is_empty() {
            null_mut()
        } else {
            words.as_mut_ptr().cast()
        };
        match unsafe { GetExtendedUdpTable(buffer, &mut size, 0, 2, UDP_TABLE_OWNER_PID, 0) } {
            ERROR_INSUFFICIENT_BUFFER => continue,
            NO_ERROR => return listener_rows(&words, size, pid),
            error => return Err(io::Error::from_raw_os_error(error as i32)),
        }
    }
    Err(io::ErrorKind::WouldBlock.into())
}

fn listener_rows(words: &[u32], size: u32, pid: u32) -> Result<bool> {
    let count = *words.first().ok_or_else(invalid)? as usize;
    let words = words.get(..(size / 4) as usize).ok_or_else(invalid)?;
    let rows = words.get(1..).ok_or_else(invalid)?;
    if count > rows.len() / 3 {
        return Err(invalid());
    }
    Ok(rows.chunks_exact(3).take(count).any(|row| {
        row[0] == 0 && row[2] == pid && (9000..=9010).contains(&u16::from_be(row[1] as u16))
    }))
}

struct WindowProbe {
    pid: u32,
    ready: bool,
}

unsafe extern "system" fn probe(hwnd: HWND, parameter: LPARAM) -> BOOL {
    let probe = unsafe { &mut *(parameter as *mut WindowProbe) };
    let mut owner = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut owner);
    }
    if owner == probe.pid
        && unsafe {
            IsWindowVisible(hwnd) != 0
                && GetWindow(hwnd, GW_OWNER).is_null()
                && SendMessageTimeoutW(
                    hwnd,
                    WM_NULL,
                    0,
                    0,
                    SMTO_ABORTIFHUNG | SMTO_BLOCK,
                    250,
                    null_mut(),
                ) != 0
        }
    {
        probe.ready = true;
        return 0;
    }
    1
}

fn ready(child: &Child, expect_listener: bool) -> Result<bool> {
    let mut probe_data = WindowProbe {
        pid: child.id(),
        ready: false,
    };
    unsafe {
        EnumWindows(Some(probe), (&mut probe_data as *mut WindowProbe) as LPARAM);
    }
    if expect_listener {
        let idle = unsafe { WaitForInputIdle(child.as_raw_handle(), 0) } == 0;
        Ok((probe_data.ready || idle) && has_listener(child.id())?)
    } else {
        Ok(probe_data.ready)
    }
}

pub(super) fn wait_startup(child: &mut Child, expect_listener: bool) -> Result<bool> {
    let start = Instant::now();
    let mut ready_since: Option<Instant> = None;
    while start.elapsed() < Duration::from_secs(60) && child.try_wait()?.is_none() {
        if ready(child, expect_listener)? {
            let since = ready_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(3) {
                return Ok(child.try_wait()?.is_none());
            }
        } else {
            ready_since = None;
        }
        sleep(Duration::from_millis(250));
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_broker_keeps_waiting_and_failure_keeps_the_parent_alive() {
        let salt = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let token = format!("test-{}-{salt}", std::process::id());
        let name: Vec<u16> = format!(r"Local\RCRemote-update-{token}-broker-done")
            .encode_utf16().chain(Some(0)).collect();
        let done = Handle::new(unsafe { CreateEventW(null_mut(), 1, 0, name.as_ptr()) }).unwrap();
        let (sent, result) = std::sync::mpsc::channel();
        let helper = std::thread::spawn(move || {
            let parent = Handle::new(unsafe { OpenProcess(SYNCHRONIZE, 0, std::process::id()) }).unwrap();
            sent.send(wait_for_broker_or_parent(&token, &parent).unwrap()).unwrap();
            assert!(alive(&parent).unwrap());
        });
        assert_eq!(result.recv_timeout(Duration::from_millis(250)), Err(std::sync::mpsc::RecvTimeoutError::Timeout));
        checked(unsafe { SetEvent(done.0) }).unwrap();
        assert!(!result.recv_timeout(Duration::from_secs(2)).unwrap());
        helper.join().unwrap();
    }

    #[test]
    fn a_closed_parent_allows_the_candidate_startup_phase() {
        let closed = Handle::new(unsafe { CreateEventW(null_mut(), 1, 1, std::ptr::null()) }).unwrap();
        assert!(wait_for_broker_or_parent("test-parent-closed", &closed).unwrap());
    }

    #[test]
    fn rehomes_only_named_shortcuts_with_the_exact_legacy_target() {
        let salt = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp =
            super::super::local_path(std::fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let root = temp.join(format!("rcr-shortcut-{}-{salt}", std::process::id()));
        let desktop = root.join("Desktop");
        let programs = root.join("Programs");
        let legacy = root.join("old.exe");
        let machine = root.join("installed.exe");
        let checkout = root.join("checkout.exe");
        std::fs::create_dir_all(&desktop).unwrap();
        std::fs::create_dir_all(programs.join("RCRemote")).unwrap();
        for image in [&legacy, &machine, &checkout] {
            std::fs::write(image, b"fixture").unwrap();
        }
        let shell = |script| {
            Command::new(system_powershell().unwrap())
                .creation_flags(CREATE_NO_WINDOW)
                .env("RCR_TEST_LINK_DESKTOP", &desktop)
                .env("RCR_TEST_LINK_PROGRAMS", &programs)
                .env("RCR_TEST_LINK_LEGACY", &legacy)
                .env("RCR_TEST_LINK_MACHINE", &machine)
                .env("RCR_TEST_LINK_CHECKOUT", &checkout)
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .output()
                .unwrap()
        };
        let setup = shell(
            r"
$ErrorActionPreference = 'Stop'
$shell = New-Object -ComObject WScript.Shell
function Write-Link($base, $name, $target) {
    $link = $shell.CreateShortcut([IO.Path]::Combine($base, $name))
    $link.TargetPath = $target
    $link.Save()
}
Write-Link $env:RCR_TEST_LINK_DESKTOP 'RCRemote.lnk' $env:RCR_TEST_LINK_LEGACY
Write-Link $env:RCR_TEST_LINK_DESKTOP 'Unrelated.lnk' $env:RCR_TEST_LINK_LEGACY
Write-Link $env:RCR_TEST_LINK_PROGRAMS 'RCRemote.lnk' $env:RCR_TEST_LINK_CHECKOUT
Write-Link $env:RCR_TEST_LINK_PROGRAMS 'RCRemote\RCRemote.lnk' $env:RCR_TEST_LINK_LEGACY
",
        );
        assert!(
            setup.status.success(),
            "{}",
            String::from_utf8_lossy(&setup.stderr)
        );
        redirect_shortcuts(std::slice::from_ref(&legacy), &machine, &desktop, &programs).unwrap();
        let verify = shell(
            r"
$ErrorActionPreference = 'Stop'
$shell = New-Object -ComObject WScript.Shell
function Assert-Link($base, $name, $target) {
    $actual = $shell.CreateShortcut([IO.Path]::Combine($base, $name)).TargetPath
    if ($actual -ne $target) { throw ('Wrong target for ' + $name + ': ' + $actual) }
}
Assert-Link $env:RCR_TEST_LINK_DESKTOP 'RCRemote.lnk' $env:RCR_TEST_LINK_MACHINE
Assert-Link $env:RCR_TEST_LINK_DESKTOP 'Unrelated.lnk' $env:RCR_TEST_LINK_LEGACY
Assert-Link $env:RCR_TEST_LINK_PROGRAMS 'RCRemote.lnk' $env:RCR_TEST_LINK_CHECKOUT
Assert-Link $env:RCR_TEST_LINK_PROGRAMS 'RCRemote\RCRemote.lnk' $env:RCR_TEST_LINK_MACHINE
",
        );
        let group = programs.join("RCRemote");
        let scoped = [desktop.as_path(), programs.as_path(), group.as_path()];
        for directory in scoped.into_iter().rev() {
            for entry in std::fs::read_dir(directory).unwrap() {
                std::fs::remove_file(entry.unwrap().path()).unwrap();
            }
            std::fs::remove_dir(directory).unwrap();
        }
        std::fs::remove_file(machine).unwrap();
        std::fs::remove_file(checkout).unwrap();
        std::fs::remove_file(root.join("old.exe")).unwrap();
        std::fs::remove_dir(root).unwrap();
        assert!(
            verify.status.success(),
            "{}",
            String::from_utf8_lossy(&verify.stderr)
        );
    }

    #[test]
    fn closing_exact_legacy_gui_releases_its_log_and_keeps_other_checkout_running() {
        let salt = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("rcr-handoff-{}-{salt}", std::process::id()));
        let legacy = root.join(r"Programs\RCRemote");
        let other = root.join("Other checkout");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let exe = legacy.join("rcr.exe");
        let other_exe = other.join("rcr.exe");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process.rs");
        assert!(Command::new("rustc")
            .arg("--edition=2021")
            .arg(fixture)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap()
            .success());
        std::fs::copy(&exe, &other_exe).unwrap();
        let spawn = |exe: &Path, directory: &Path| {
            Command::new(exe)
                .arg("legacy-log-writer")
                .arg(directory)
                .spawn()
                .unwrap()
        };
        let mut legacy_proc = spawn(&exe, &legacy);
        let mut other_proc = spawn(&other_exe, &other);
        let test = (|| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !legacy.join("ready").is_file() || !other.join("ready").is_file() {
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                sleep(Duration::from_millis(20));
            }
            let sharing = read_locked(&legacy.join("rcr.log")).unwrap_err();
            if sharing.raw_os_error() != Some(ERROR_SHARING_VIOLATION as i32) {
                return Err(sharing);
            }
            close_legacy_clients(&[super::super::local_path(std::fs::canonicalize(&exe)?)?])?;
            if legacy_proc.try_wait()?.is_none() {
                return Err(io::Error::other("the legacy GUI is still running"));
            }
            if other_proc.try_wait()?.is_some() {
                return Err(io::Error::other("the other checkout exited"));
            }
            let mut source = read_locked(&legacy.join("rcr.log"))?;
            let mut destination = File::create_new(root.join("imported.log"))?;
            io::copy(&mut source, &mut destination)?;
            Ok(())
        })();
        let _ = super::super::stop_child(&mut legacy_proc);
        let _ = super::super::stop_child(&mut other_proc);
        test.unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("imported.log"))
                .unwrap()
                .trim(),
            "legacy log"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn listener_requires_wildcard_address_port_range_and_matching_pid() {
        let port = u32::from(9010u16.to_be());
        assert!(listener_rows(&[1, 0, port, 7], 16, 7).unwrap());
        assert!(!listener_rows(&[1, 1, port, 7], 16, 7).unwrap());
        assert!(!listener_rows(&[1, 0, port, 8], 16, 7).unwrap());
        assert!(listener_rows(&[2, 0, port, 7], 16, 7).is_err());
    }
}
