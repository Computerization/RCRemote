#![cfg(windows)]

use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::{
    Foundation::*,
    Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
    System::Threading::*,
};

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        let salt = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "RCRemote updater fixture [{}-{salt}]",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::write(self.0.join("client-stop"), "");
        let _ = fs::write(self.0.join("parent-release"), "");
        for _ in 0..20 {
            if fs::remove_dir_all(&self.0).is_ok() {
                break;
            }
            sleep(Duration::from_millis(50));
        }
    }
}

fn wait_file(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            if !text.is_empty() {
                return text;
            }
        }
        assert!(Instant::now() < deadline, "fixture did not create {path:?}");
        sleep(Duration::from_millis(25));
    }
}

fn wait_child(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("fixture parent timed out");
        }
        sleep(Duration::from_millis(25));
    }
}

struct Process(HANDLE);
impl Process {
    fn open(pid: u32) -> Self {
        let handle =
            unsafe { OpenProcess(0x0010_0000 | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        assert!(!handle.is_null());
        Self(handle)
    }

    fn wait(&self) -> u32 {
        assert_eq!(
            unsafe { WaitForSingleObject(self.0, 30_000) },
            WAIT_OBJECT_0
        );
        let mut code = 0;
        assert_ne!(unsafe { GetExitCodeProcess(self.0, &mut code) }, 0);
        code
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn hash(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

fn is_elevated() -> bool {
    let mut token = std::ptr::null_mut();
    assert_ne!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) },
        0
    );
    let token = Process(token);
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned = 0;
    assert_ne!(
        unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
        },
        0
    );
    elevation.TokenIsElevated != 0
}

#[test]
fn real_parent_wait_and_setup_failure_restore_client_and_helper() {
    exercise_handoff(false, None);
}

#[test]
fn real_parent_wait_and_success_confirm_the_new_client() {
    exercise_handoff(true, None);
}

// Set both paths to exercise the root-level manifest's actual legacy Setup with
// a copy of the published updater, independently of the new helper binary.
#[test]
fn published_helper_can_install_the_lowest_privilege_bridge() {
    let Some(compiler) = std::env::var_os("RCR_TEST_ISCC") else {
        return;
    };
    let Some(helper) = std::env::var_os("RCR_TEST_LEGACY_HELPER") else {
        return;
    };
    assert!(
        !is_elevated(),
        "the v1.8.52 helper fixture needs a normal user session"
    );
    exercise_handoff(
        true,
        Some((&PathBuf::from(compiler), &PathBuf::from(helper))),
    );
}

fn exercise_handoff(success: bool, legacy: Option<(&Path, &Path)>) {
    let root = Sandbox::new();
    let app = &root.0;
    let stage = app.join(".rcr-update-ABCD-2345-MNPQ");
    let backup = stage.with_extension("exe");
    let logs = app.join("RCRemote-Data").join("logs");
    let client = app.join("rcr.exe");
    let helper = app.join("rcr-updater.exe");
    let setup = stage.join("rcr-windows-x64-setup.exe");
    fs::create_dir(&stage).unwrap();
    fs::create_dir_all(&logs).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process.rs");
    assert!(Command::new(rustc)
        .arg("--edition=2021")
        .arg(fixture)
        .arg("-o")
        .arg(&client)
        .status()
        .unwrap()
        .success());
    let baseline_helper = legacy
        .map(|(_, helper)| helper)
        .unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_rcr-updater")));
    fs::copy(baseline_helper, &helper).unwrap();
    fs::copy(&helper, stage.join("rcr-updater.exe")).unwrap();
    let original_client = hash(&client);
    let original_helper = hash(&helper);
    let mut next = if success {
        fs::read(&client).unwrap()
    } else {
        Vec::new()
    };
    next.extend_from_slice(b"replacement client");
    let next_hash = format!("{:x}", Sha256::digest(&next));
    if let Some((compiler, _)) = legacy {
        let payload = app.join("new-desktop.exe");
        fs::write(&payload, &next).unwrap();
        let installer = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../installer/windows.iss");
        let result = Command::new(compiler)
            .args([
                "/Q",
                "/DLegacyMigration",
                "/DLegacyFixture",
                "/DAppVersion=1.0.0",
            ])
            .arg(format!("/DAppExe={}", payload.display()))
            .arg(format!("/DUpdaterExe={}", baseline_helper.display()))
            .arg(format!("/O{}", stage.display()))
            .arg(installer)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    } else {
        fs::copy(&client, &setup).unwrap();
    }
    let mut parent = Command::new(&client);
    parent
        .arg("parent")
        .env("RCR_FIXTURE_ROOT", app)
        .env("RCR_UPDATE_CURRENT", &client)
        .env("RCR_UPDATE_DIR", &stage)
        .env("RCR_UPDATE_BACKUP", &backup)
        .env("RCR_SETUP_SHA256", hash(&setup))
        .env("RCR_INSTALLED_SHA256", &next_hash)
        .env("RCR_UPDATE_LOG", logs.join("rcr.log"))
        .env("RCR_SETUP_LOG", logs.join("update-setup.log"))
        .env("RCR_REMOTE_UPDATE_ID", "fixture-request");

    if is_elevated() {
        parent.env("RCR_FIXTURE_EXPECT_ELEVATION_REFUSAL", "1");
        fs::copy(&client, &backup).unwrap();
        wait_child(
            &mut parent
                .env("RCR_FIXTURE_EXPECT_REFUSAL", "1")
                .spawn()
                .unwrap(),
        );
        assert!(!stage.join("armed").exists());
        assert!(!app.join("parent-ready").exists());
        assert!(!app.join("setup-ran").exists());
        assert!(!app.join("client-ready").exists());
        assert!(!logs.join("update-setup.log").exists());
        assert_eq!(hash(&client), original_client);
        assert_eq!(hash(&backup), original_client);
        assert_eq!(hash(&helper), original_helper);
        return;
    }

    if success {
        parent.env("RCR_FIXTURE_SUCCESS", "1");
    } else {
        fs::write(&backup, b"tampered").unwrap();
        wait_child(
            &mut parent
                .env("RCR_FIXTURE_EXPECT_REFUSAL", "1")
                .spawn()
                .unwrap(),
        );
        assert!(!stage.join("armed").exists());
        assert!(!app.join("setup-ran").exists());
        fs::remove_file(&backup).unwrap();
        fs::hard_link(&client, &backup).unwrap();
        wait_child(&mut parent.spawn().unwrap());
        assert!(!stage.join("armed").exists());
        fs::remove_file(&backup).unwrap();
    }
    fs::copy(&client, &backup).unwrap();

    let mut original = parent
        .env_remove("RCR_FIXTURE_EXPECT_REFUSAL")
        .spawn()
        .unwrap();
    let helper_process = Process::open(wait_file(&app.join("parent-ready")).parse().unwrap());
    assert!(stage.join("armed").is_file());
    assert!(!app.join("setup-ran").exists());
    assert!(original.try_wait().unwrap().is_none());
    fs::write(app.join("parent-release"), "").unwrap();
    wait_child(&mut original);
    let ready = wait_file(&app.join("client-ready"));
    let (pid, request) = ready.split_once('\n').unwrap();
    let restored = Process::open(pid.parse().unwrap());
    assert_eq!(request, "fixture-request");
    assert_eq!(helper_process.wait(), if success { 0 } else { 2 });
    assert_eq!(
        hash(&client),
        if success { next_hash } else { original_client }
    );
    assert_eq!(hash(&helper), original_helper);
    assert!(!stage.join("armed").exists());
    assert!(!setup.exists());
    assert!(!backup.exists());
    let log = fs::read_to_string(logs.join("rcr.log")).unwrap();
    if success {
        assert!(log.lines().any(|line| line == "[update] restarted"));
        assert!(!log.contains("install_failed"));
    } else {
        assert!(log.contains("install_failed stage=run_setup exit_code=4"));
        assert!(log.contains("original_restarted emergency=false"));
    }
    let setup_log = fs::read_to_string(logs.join("update-setup.log")).unwrap();
    if legacy.is_some() {
        assert!(app.join("rcr-machine-migration").is_file());
        assert!(setup_log.contains("RCRemote: closed 0 additional desktop instances."));
    } else {
        assert_eq!(setup_log.trim(), "Setup fixture");
    }
    assert!(!log.contains("fixture-request"));
    assert!(!log.contains(app.to_str().unwrap()));
    fs::write(app.join("client-stop"), "").unwrap();
    assert_eq!(restored.wait(), 0);
}
