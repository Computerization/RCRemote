//! Session 0 presence. No desktop or per-user RCRemote state is initialized.

use reqwest::{blocking::Client, Url};
use serde::Deserialize;
use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::sync::{mpsc, OnceLock};
use std::time::Duration;
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::System::Services::*;

const NAME: PCWSTR = w!("RCRemoteBootPresence");
const INTERVAL: Duration = Duration::from_secs(20);
const CONFIG_ERROR: u32 = 13; // ERROR_INVALID_DATA
static STOP: OnceLock<mpsc::Sender<()>> = OnceLock::new();

pub fn dispatch() -> i32 {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(NAME.0.cast_mut()),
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
    let (stop, stopped) = mpsc::channel();
    if STOP.set(stop).is_err() {
        return;
    }
    let Ok(handle) = (unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(control), None) }) else {
        return;
    };
    if report(handle, SERVICE_START_PENDING, 0, 1, 3000).is_err() {
        return;
    }
    let service = Service::load();
    if let Some(service) = service.as_ref() {
        if report(handle, SERVICE_RUNNING, 0, 0, 0).is_ok() {
            service.heartbeat(&stopped);
            let _ = report(handle, SERVICE_STOP_PENDING, 0, 1, 1000);
        }
    }
    let _ = report(
        handle,
        SERVICE_STOPPED,
        if service.is_some() { 0 } else { CONFIG_ERROR },
        0,
        0,
    );
}

unsafe extern "system" fn control(
    code: u32, _: u32, _: *mut c_void, _: *mut c_void,
) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if let Some(stop) = STOP.get() {
                let _ = stop.send(());
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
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
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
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

#[derive(Deserialize)]
struct Config {
    hub_url: String,
    token: String,
}

impl Config {
    fn endpoint(&self) -> Option<Url> {
        let mut url = Url::parse(&self.hub_url).ok()?;
        if url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !self.token.strip_prefix("rcr-boot-").is_some_and(rcremote::relay::valid_secret)
        {
            return None;
        }
        url.set_path(&format!("{}/device/boot-heartbeat", rcremote::hub::API));
        Some(url)
    }
}

struct Service {
    http: Client,
    endpoint: Url,
    config: Config,
}

impl Service {
    fn load() -> Option<Self> {
        let path = std::env::current_exe().ok()?.with_file_name("boot-presence.json");
        let mut bytes = Vec::new();
        File::open(path).ok()?.take(4097).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 4096 {
            return None;
        }
        let config: Config = serde_json::from_slice(&bytes).ok()?;
        let endpoint = config.endpoint()?;
        let http = Client::builder()
            .user_agent("RCRemote-BootPresence")
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(5))
            .build()
            .ok()?;
        Some(Self { http, endpoint, config })
    }

    fn heartbeat(&self, stopped: &mpsc::Receiver<()>) {
        while matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            let _ = self.http.post(self.endpoint.clone()).bearer_auth(&self.config.token).send();
            if stopped.recv_timeout(INTERVAL) != Err(mpsc::RecvTimeoutError::Timeout) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_credentials_require_a_canonical_https_origin_and_presence_scope() {
        let mut config = Config {
            hub_url: "https://hub.example:8443".into(),
            token: format!("rcr-boot-{}", "b".repeat(32)),
        };
        assert_eq!(
            config.endpoint().unwrap().as_str(),
            "https://hub.example:8443/api/v1/device/boot-heartbeat"
        );
        for origin in [
            "http://hub.example",
            "https://hub.example/redirect",
            "https://hub.example/?redirect",
            "https://hub.example/#fragment",
            "https://foo@hub.example/",
        ] {
            config.hub_url = origin.into();
            assert!(config.endpoint().is_none());
        }
        config.hub_url = "https://hub.example".into();
        config.token = "b".repeat(32);
        assert!(config.endpoint().is_none());
    }
}
