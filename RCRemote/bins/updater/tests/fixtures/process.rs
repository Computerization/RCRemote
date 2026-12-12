#![windows_subsystem = "windows"]

use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::{
    env, fs,
    path::Path,
    process::{self, Command},
    thread,
    time::{Duration, Instant},
};

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateWindowExW(
        extended: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: isize,
        menu: isize,
        instance: isize,
        param: isize,
    ) -> isize;
    fn PeekMessageW(message: *mut usize, window: isize, min: u32, max: u32, remove: u32) -> i32;
    fn DispatchMessageW(message: *const usize) -> isize;
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(35);
    while !path.is_file() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
}

fn main() {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("legacy-log-writer")) {
        let directory = std::path::PathBuf::from(args.next().unwrap());
        let mut writer = fs::OpenOptions::new()
            .append(true)
            .create_new(true)
            .share_mode(3)
            .open(directory.join("rcr.log"))
            .unwrap();
        writeln!(writer, "legacy log").unwrap();
        writer.flush().unwrap();
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let title: Vec<u16> = "RCRemote\0".encode_utf16().collect();
        let window = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                0x00cf0000,
                -2000,
                -2000,
                100,
                80,
                0,
                0,
                0,
                0,
            )
        };
        assert_ne!(window, 0);
        fs::write(directory.join("ready"), b"ready").unwrap();
        // Keep the write handle alive even after WM_CLOSE so the launcher also
        // exercises its bounded fallback for a desktop that does not exit.
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let mut message = [0usize; 8];
            while unsafe { PeekMessageW(message.as_mut_ptr(), 0, 0, 0, 1) } != 0 {
                unsafe { DispatchMessageW(message.as_ptr()) };
            }
            thread::sleep(Duration::from_millis(20));
        }
        return;
    }
    let root = std::path::PathBuf::from(env::var_os("RCR_FIXTURE_ROOT").unwrap());
    let stage = root.join(".rcr-update-ABCD-2345-MNPQ");
    let executable = env::current_exe().unwrap();
    if env::args().nth(1).as_deref() == Some("parent") {
        let mut helper = Command::new(stage.join("rcr-updater.exe"))
            .env("RCR_UPDATE_PID", process::id().to_string())
            .spawn()
            .unwrap();
        if env::var_os("RCR_FIXTURE_EXPECT_REFUSAL").is_some() {
            let deadline = Instant::now() + Duration::from_secs(10);
            let status = loop {
                if stage.join("armed").exists() || Instant::now() >= deadline {
                    let _ = helper.kill();
                    let _ = helper.wait();
                    panic!("helper must refuse before arming");
                }
                if let Some(status) = helper.try_wait().unwrap() {
                    break status;
                }
                thread::sleep(Duration::from_millis(20));
            };
            let elevated = env::var_os("RCR_FIXTURE_EXPECT_ELEVATION_REFUSAL").is_some();
            assert_eq!(status.code(), Some(if elevated { 10 } else { 1 }));
            assert!(!stage.join("armed").exists());
        } else {
            wait_for(&stage.join("armed"));
            assert!(helper.try_wait().unwrap().is_none());
            fs::write(root.join("parent-ready"), helper.id().to_string()).unwrap();
            wait_for(&root.join("parent-release"));
            assert!(!root.join("setup-ran").exists());
        }
        return;
    }
    if executable.file_name().unwrap() == "rcr-windows-x64-setup.exe" {
        let args: Vec<_> = env::args().collect();
        assert!(args.contains(&"/CURRENTUSER".to_string()));
        assert!(args.contains(&format!("/DIR={}", root.display())));
        assert!(args.contains(&format!(
            "/LOG={}",
            root.join("RCRemote-Data")
                .join("logs")
                .join("update-setup.log")
                .display()
        )));
        for key in [
            "RCR_REMOTE_UPDATE_ID",
            "RCR_RECOVERY_INSTALL_PATH",
            "RCR_UPDATE_PID",
            "RCR_SETUP_SHA256",
            "RCR_INSTALLED_SHA256",
            "RCR_UPDATE_LOG",
            "RCR_SETUP_LOG",
        ] {
            assert!(env::var_os(key).is_none());
        }
        for (key, expected) in [
            ("RCR_UPDATE_CURRENT", root.join("rcr.exe")),
            ("RCR_UPDATE_DIR", stage.clone()),
            ("RCR_UPDATE_BACKUP", stage.with_extension("exe")),
        ] {
            assert_eq!(env::var_os(key).as_deref(), Some(expected.as_os_str()));
        }
        let mut log = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .share_mode(0)
            .open(
                root.join("RCRemote-Data")
                    .join("logs")
                    .join("update-setup.log"),
            )
            .unwrap();
        writeln!(log, "Setup fixture").unwrap();
        fs::write(root.join("setup-ran"), "").unwrap();
        if env::var_os("RCR_FIXTURE_SUCCESS").is_some() {
            let mut next = fs::read(&executable).unwrap();
            next.extend_from_slice(b"replacement client");
            fs::write(root.join("rcr.exe"), next).unwrap();
            return;
        }
        fs::write(root.join("rcr.exe"), b"replacement client").unwrap();
        fs::write(root.join("rcr-updater.exe"), b"replacement helper").unwrap();
        process::exit(4);
    }
    let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
    let window = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0x10cf0000,
            -2000,
            -2000,
            100,
            80,
            0,
            0,
            0,
            0,
        )
    };
    assert_ne!(window, 0);
    let id = env::var("RCR_REMOTE_UPDATE_ID").unwrap();
    assert!(env::var_os("RCR_UPDATE_PID").is_none());
    assert!(env::var_os("RCR_RECOVERY_INSTALL_PATH").is_none());
    for key in ["RCR_UPDATE_CURRENT", "RCR_UPDATE_DIR", "RCR_UPDATE_BACKUP"] {
        assert!(env::var_os(key).is_none());
    }
    fs::write(
        root.join("client-ready"),
        format!("{}\n{id}", process::id()),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(35);
    while Instant::now() < deadline && !root.join("client-stop").exists() {
        let mut message = [0usize; 8];
        while unsafe { PeekMessageW(message.as_mut_ptr(), 0, 0, 0, 1) } != 0 {
            unsafe {
                DispatchMessageW(message.as_ptr());
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}
