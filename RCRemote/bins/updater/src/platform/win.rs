use super::{invalid, Result};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::OpenOptionsExt,
    io::AsRawHandle,
};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::ptr::null_mut;
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::*,
    NetworkManagement::IpHelper::{GetExtendedUdpTable, UDP_TABLE_OWNER_PID},
    Security::{
        EqualSid, GetTokenInformation, TokenElevation, TokenUser, TOKEN_ELEVATION, TOKEN_QUERY,
        TOKEN_USER,
    },
    Storage::FileSystem::*,
    System::Com::CoTaskMemFree,
    System::Registry::{RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ},
    System::SystemInformation::GetSystemDirectoryW,
    System::{Diagnostics::ToolHelp::*, Threading::*},
    UI::Shell::{
        FOLDERID_LocalAppData, FOLDERID_ProgramFilesX64, SHGetKnownFolderPath, ShellExecuteExW,
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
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

pub(super) fn machine_exe() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramFilesX64)?
        .join("RCRemote")
        .join("rcr.exe"))
}

pub(super) fn retarget_legacy_startup(legacy: &Path) -> Result<()> {
    let key = windows_sys::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = windows_sys::w!("RCRemote");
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
        return Ok(());
    }
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let old_value = String::from_utf16_lossy(&value[..(bytes as usize / 2).saturating_sub(1)]);
    let old_path = old_value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'));
    let matches = old_path
        .and_then(|s| super::local_path(PathBuf::from(s)).ok())
        .is_some_and(|path| super::same_path(&path, legacy));
    if !matches {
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
            key,
            name,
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

pub(super) struct ElevatedSetup(Handle);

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
        Ok(Self(Handle::new(launch.hProcess)?))
    }

    pub(super) fn try_wait(&self) -> Result<Option<u32>> {
        if alive(&self.0)? {
            return Ok(None);
        }
        self.exit_code().map(Some)
    }

    pub(super) fn wait(&self) -> Result<u32> {
        wait_parent(&self.0)?;
        self.exit_code()
    }

    fn exit_code(&self) -> Result<u32> {
        let mut code = 0;
        checked(unsafe { GetExitCodeProcess(self.0 .0, &mut code) })?;
        Ok(code)
    }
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
    fn listener_requires_wildcard_address_port_range_and_matching_pid() {
        let port = u32::from(9010u16.to_be());
        assert!(listener_rows(&[1, 0, port, 7], 16, 7).unwrap());
        assert!(!listener_rows(&[1, 1, port, 7], 16, 7).unwrap());
        assert!(!listener_rows(&[1, 0, port, 8], 16, 7).unwrap());
        assert!(listener_rows(&[2, 0, port, 7], 16, 7).is_err());
    }
}
