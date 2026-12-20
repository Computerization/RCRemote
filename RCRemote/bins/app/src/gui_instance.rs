use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::time::{Duration, Instant};
use windows::core::{w, Error, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Security::{
    GetLengthSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub(crate) struct Instance {
    _marker: Handle,
    _mutex: OwnedMutex,
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct OwnedMutex(Handle);

impl Drop for OwnedMutex {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0 .0);
        }
    }
}

/// Returns a guard for the lifetime of the GUI, or None after restoring its peer.
pub(crate) fn acquire(wait_for_exit: bool) -> Result<Option<Instance>, Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let install = exe.parent().ok_or("missing installation directory")?;
    let name = scope_name(install.as_os_str(), &user_sid()?);
    let mutex = open_mutex(&name)?;
    let activate = unsafe { RegisterWindowMessageW(w!("RCRemote.ActivateGui.v1")) };
    if activate == 0 {
        return Err(Error::from_win32().into());
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut wait_ms = if wait_for_exit { 10_000 } else { 0 };
    loop {
        match unsafe { WaitForSingleObject(mutex.0, wait_ms) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => {
                let mutex = OwnedMutex(mutex);
                let marker = Handle(unsafe {
                    CreateEventW(None, false, false, &marker_name(&name, std::process::id()))?
                });
                return Ok(Some(Instance {
                    _marker: marker,
                    _mutex: mutex,
                }));
            }
            WAIT_TIMEOUT => {}
            _ => return Err(Error::from_win32().into()),
        }
        if Instant::now() >= deadline {
            return Err("could not restore the existing RCRemote window".into());
        }

        let mut candidate = Candidate {
            name: &name,
            hwnd: HWND::default(),
            pid: 0,
        };
        // EnumWindows runs the callback synchronously on this thread.
        let _ =
            unsafe { EnumWindows(Some(find_window), LPARAM(&mut candidate as *mut _ as isize)) };
        if candidate.pid != 0 {
            let mut acknowledged = 0;
            unsafe {
                let _ = AllowSetForegroundWindow(candidate.pid);
                SetLastError(ERROR_SUCCESS);
                let delivered = SendMessageTimeoutW(
                    candidate.hwnd,
                    activate,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG | SMTO_BLOCK,
                    250,
                    Some(&mut acknowledged),
                );
                if delivered.0 != 0 && acknowledged == 1 {
                    return Ok(None);
                }
                // A visible root can still be activated if Tray::attach failed.
                // A hidden root needs the tray handler to clear its hidden state.
                if (delivered.0 != 0 || GetLastError() == ERROR_ACCESS_DENIED)
                    && candidate.is_visible_root()
                    && (!IsIconic(candidate.hwnd).as_bool()
                        || ShowWindowAsync(candidate.hwnd, SW_RESTORE).as_bool())
                {
                    if !SetForegroundWindow(candidate.hwnd).as_bool() {
                        let _ = FlashWindowEx(&FLASHWINFO {
                            cbSize: size_of::<FLASHWINFO>() as u32,
                            hwnd: candidate.hwnd,
                            dwFlags: FLASHW_TRAY,
                            uCount: 3,
                            dwTimeout: 0,
                        });
                    }
                    return Ok(None);
                }
            }
        }

        // Wait on the mutex so a closing or crashed owner can be replaced
        // immediately, including during the final retry interval.
        wait_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(50) as u32;
    }
}

fn open_mutex(name: &str) -> windows::core::Result<Handle> {
    let access = SYNCHRONIZATION_SYNCHRONIZE.0 | MUTEX_MODIFY_STATE.0;
    unsafe { CreateMutexExW(None, &HSTRING::from(name), 0, access).map(Handle) }
}

fn scope_name(install: &OsStr, sid: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(sid);
    // A SID has a length encoded in its header. The remaining bytes are the
    // canonical Windows path, including any unpaired UTF-16 code units.
    let path = install.to_ascii_lowercase();
    for unit in path.encode_wide() {
        hash.update(unit.to_le_bytes());
    }
    format!("Local\\RCRemote.Gui.v1.{:x}", hash.finalize())
}

fn user_sid() -> windows::core::Result<Vec<u8>> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let token = Handle(token);
        let mut size = 0;
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut size);
        if size == 0 {
            return Err(Error::from_win32());
        }
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        Ok(std::slice::from_raw_parts(sid.0.cast::<u8>(), GetLengthSid(sid) as usize).to_vec())
    }
}

fn marker_name(scope: &str, pid: u32) -> HSTRING {
    HSTRING::from(format!("{scope}.{pid}"))
}

struct Candidate<'a> {
    name: &'a str,
    hwnd: HWND,
    pid: u32,
}

impl Candidate<'_> {
    unsafe fn is_visible_root(&self) -> bool {
        let mut pid = 0;
        GetWindowThreadProcessId(self.hwnd, Some(&mut pid));
        pid != 0 && pid == self.pid && IsWindowVisible(self.hwnd).as_bool()
    }
}

unsafe extern "system" fn find_window(hwnd: HWND, param: LPARAM) -> BOOL {
    let candidate = &mut *(param.0 as *mut Candidate<'_>);
    let mut title = [0; 16];
    let len = GetWindowTextW(hwnd, &mut title) as usize;
    if title.get(..len) != Some(w!("RCRemote").as_wide()) {
        return true.into();
    }
    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != 0 {
        if let Ok(marker) = OpenEventW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            &marker_name(candidate.name, pid),
        ) {
            let _marker = Handle(marker);
            candidate.hwnd = hwnd;
            candidate.pid = pid;
            return false.into();
        }
    }
    true.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutex_excludes_a_second_thread_until_guard_drops() {
        let name = format!(r"Local\RCRemote.Gui.Test.{}", std::process::id());
        let owner = open_mutex(&name).unwrap();
        assert_eq!(unsafe { WaitForSingleObject(owner.0, 0) }, WAIT_OBJECT_0);
        let guard = OwnedMutex(owner);
        std::thread::scope(|scope| {
            let (ready, waiting) = std::sync::mpsc::channel();
            let name = &name;
            let waiter = scope.spawn(move || {
                let peer = open_mutex(name).unwrap();
                assert_eq!(unsafe { WaitForSingleObject(peer.0, 0) }, WAIT_TIMEOUT);
                ready.send(()).unwrap();
                assert_eq!(unsafe { WaitForSingleObject(peer.0, 5_000) }, WAIT_OBJECT_0);
                drop(OwnedMutex(peer));
            });
            waiting.recv().unwrap();
            drop(guard);
            waiter.join().unwrap();
        });
    }

    #[test]
    fn fallback_requires_a_visible_window_belonging_to_the_candidate() {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("RCRemote"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let mut candidate = Candidate {
                name: "",
                hwnd,
                pid: std::process::id(),
            };
            assert!(!candidate.is_visible_root());
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            assert!(candidate.is_visible_root());
            candidate.pid = 0;
            assert!(!candidate.is_visible_root());
            DestroyWindow(hwnd).unwrap();
        }
    }

    #[test]
    fn scope_separates_installations_and_users() {
        let base = scope_name(OsStr::new(r"C:\Apps\RCRemote"), &[1]);
        assert!(base.starts_with(r"Local\"));
        assert_eq!(base, scope_name(OsStr::new(r"c:\apps\rcremote"), &[1]));
        assert_ne!(base, scope_name(OsStr::new(r"C:\Other\RCRemote"), &[1]));
        assert_ne!(base, scope_name(OsStr::new(r"C:\Apps\RCRemote"), &[2]));
        assert_ne!(marker_name(&base, 10), marker_name(&base, 11));
    }
}
