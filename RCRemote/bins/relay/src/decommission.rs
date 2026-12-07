use rcremote::{hub::API, relay::valid_secret};
use reqwest::blocking::{Client, Response};
use reqwest::{StatusCode, Url};
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const HOOK_TIMEOUT: Duration = Duration::from_secs(10);
const CLAIM_TIMEOUT: Duration = Duration::from_secs(30);
const ERROR_BACKOFF: Duration = Duration::from_secs(30);
const UNSUPPORTED_BACKOFF: Duration = Duration::from_secs(60);
const MAX_REPLY_BYTES: u64 = 1024;

pub enum Poll {
    Clear,
    Wait,
    Job(String),
}

pub enum HookError {
    NotStarted(String),
    Uncertain(String),
}

pub struct Decommission {
    endpoint: Url,
    hook: PathBuf,
    backoff: Option<(Instant, bool)>,
    last_error: Option<String>,
    failure: Option<Failure>,
}

struct Failure {
    job: String,
    detail: String,
    reported: bool,
}

enum FailureReply {
    Recorded,
    Conflict,
}

impl Decommission {
    pub fn new(hub_endpoint: &Url, node_id: &str, hook: PathBuf) -> Result<Self, String> {
        if !hook.is_absolute() {
            return Err("--decommission-hook 需要绝对路径".into());
        }
        #[cfg(windows)]
        {
            use std::path::{Component, Prefix};
            let local_drive = matches!(
                hook.components().next(),
                Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            );
            if !local_drive
                || !hook
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
            {
                return Err("--decommission-hook 在 Windows 上需要本地 .exe 文件".into());
            }
        }
        let metadata = fs::metadata(&hook)
            .map_err(|error| format!("无法访问 --decommission-hook / {error}"))?;
        if !metadata.is_file() {
            return Err("--decommission-hook 需要可执行文件".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                return Err("--decommission-hook 没有执行权限".into());
            }
        }
        let mut endpoint = hub_endpoint.clone();
        endpoint.set_path(&format!("{API}/relay/removal/{node_id}"));
        Ok(Self {
            endpoint,
            hook,
            backoff: None,
            last_error: None,
            failure: None,
        })
    }

    pub fn check(&mut self, client: &Client, key: &str) -> Poll {
        if let Some((until, allow_update)) = self.backoff {
            if Instant::now() < until {
                return if allow_update {
                    Poll::Clear
                } else {
                    Poll::Wait
                };
            }
            self.backoff = None;
        }

        let reply = match self.post(client, key, json!({ "action": "poll" })) {
            Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                // Older Hubs do not expose the removal endpoint.
                self.backoff = Some((Instant::now() + UNSUPPORTED_BACKOFF, true));
                self.last_error = None;
                return Poll::Clear;
            }
            Ok(response) => successful(response).and_then(read_job),
            Err(error) => Err(error),
        };
        let job = match reply {
            Ok(job) => {
                self.last_error = None;
                job
            }
            Err(error) => {
                self.defer("无法查询托管中继卸载", error);
                return Poll::Wait;
            }
        };
        if let Some(failure) = &self.failure {
            if job.as_deref() == Some(failure.job.as_str()) {
                self.report_failure(client, key);
                return Poll::Wait;
            }
            self.failure = None;
        }
        job.map_or(Poll::Clear, Poll::Job)
    }

    pub fn hand_off(&self, job: &str) -> Result<(), HookError> {
        if !valid_secret(job) {
            return Err(HookError::NotStarted("卸载工单 ID 无效".into()));
        }
        let mut command = Command::new(&self.hook);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command
            .arg(job)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                HookError::NotStarted(format!("无法启动本机卸载 hook / {}", error.kind()))
            })?;
        let result = wait_for_hook(&mut child, HOOK_TIMEOUT);
        if matches!(result, Err(HookError::Uncertain(_))) {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    pub fn failed(&mut self, client: &Client, key: &str, job: String, detail: String) {
        self.remember_failure(job, detail, false);
        self.report_failure(client, key);
    }

    pub fn wait_for_stop_or_failure(
        &mut self,
        client: &Client,
        key: &str,
        job: String,
        uncertain: Option<String>,
        stopped: impl Fn() -> bool,
    ) {
        let (detail, delay) = match uncertain {
            Some(detail) => (detail, Duration::ZERO),
            None => ("本机卸载服务未在限时内认领工单".into(), CLAIM_TIMEOUT),
        };
        let mut next_report = Some(Instant::now() + delay);
        while !stopped() {
            if next_report.is_some_and(|deadline| Instant::now() >= deadline) {
                match self.send_failure(client, key, &job, &detail) {
                    Ok(FailureReply::Recorded) => {
                        self.remember_failure(job, detail, true);
                        self.last_error = None;
                        return;
                    }
                    Ok(FailureReply::Conflict) => {
                        // The worker may already own the job. Keep admission closed.
                        next_report = None;
                    }
                    Err(error) => {
                        self.defer("无法报告托管中继卸载失败", error);
                        next_report = Some(Instant::now() + ERROR_BACKOFF);
                    }
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn remember_failure(&mut self, job: String, detail: String, reported: bool) {
        eprintln!("托管中继卸载交接失败 / {detail}");
        self.failure = Some(Failure {
            job,
            detail,
            reported,
        });
    }

    fn report_failure(&mut self, client: &Client, key: &str) {
        let Some(failure) = self.failure.as_ref().filter(|failure| !failure.reported) else {
            return;
        };
        match self.send_failure(client, key, &failure.job, &failure.detail) {
            Ok(FailureReply::Recorded | FailureReply::Conflict) => {
                self.failure.as_mut().unwrap().reported = true;
                self.last_error = None;
            }
            Err(error) => self.defer("无法报告托管中继卸载失败", error),
        }
    }

    fn send_failure(
        &self,
        client: &Client,
        key: &str,
        job: &str,
        detail: &str,
    ) -> Result<FailureReply, String> {
        let request = json!({ "action": "failed", "job": job, "detail": detail });
        let response = self.post(client, key, request)?;
        if response.status() == StatusCode::CONFLICT {
            return Ok(FailureReply::Conflict);
        }
        successful(response).map(|_| FailureReply::Recorded)
    }

    fn post(&self, client: &Client, key: &str, body: Value) -> Result<Response, String> {
        client
            .post(self.endpoint.clone())
            .bearer_auth(key)
            .json(&body)
            .send()
            .map_err(|error| error.without_url().to_string())
    }

    fn defer(&mut self, message: &str, error: String) {
        let error = format!("{message} / {error}");
        if self.last_error.as_ref() != Some(&error) {
            eprintln!("{error}");
        }
        self.last_error = Some(error);
        self.backoff = Some((Instant::now() + ERROR_BACKOFF, false));
    }
}

fn successful(response: Response) -> Result<Response, String> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(format!("组织服务拒绝中继身份（HTTP {status}）"));
    }
    Err(format!("HTTP {status}"))
}

fn read_job(response: Response) -> Result<Option<String>, String> {
    let mut body = Vec::new();
    response
        .take(MAX_REPLY_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|error| error.to_string())?;
    if body.len() as u64 > MAX_REPLY_BYTES {
        return Err("组织服务卸载响应过大".into());
    }
    let reply: Value = serde_json::from_slice(&body).map_err(|_| "组织服务卸载响应无效")?;
    match reply.get("job") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(job)) if valid_secret(job) => Ok(Some(job.clone())),
        _ => Err("组织服务卸载工单 ID 无效或缺失".into()),
    }
}

fn wait_for_hook(child: &mut Child, timeout: Duration) -> Result<(), HookError> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().map_err(|error| {
            HookError::Uncertain(format!("无法读取本机卸载 hook 状态 / {}", error.kind()))
        })? {
            return if status.success() {
                Ok(())
            } else if status.code().is_some_and(|code| code > 0) {
                Err(HookError::NotStarted(format!(
                    "本机卸载 hook 未接管工单 / {status}"
                )))
            } else {
                Err(HookError::Uncertain(format!(
                    "本机卸载 hook 异常终止 / {status}"
                )))
            };
        }
        if Instant::now() >= deadline {
            return Err(HookError::Uncertain("本机卸载 hook 等待接管超时".into()));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests;
