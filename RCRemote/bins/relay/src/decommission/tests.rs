use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

const JOB: &str = "a123456789abcdef0123456789abcdef";
const KEY: &str = "b123456789abcdef0123456789abcdef";

fn hub(steps: Vec<(Value, &'static str, &'static str)>) -> (Url, thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = thread::spawn(move || {
        for (expected, status, response) in steps {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut input = BufReader::new(&mut stream);
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "POST /api/v1/relay/removal/test-1 HTTP/1.1");
            let mut authorized = false;
            let mut content_length = None;
            loop {
                line.clear();
                assert_ne!(input.read_line(&mut line).unwrap(), 0);
                let line = line.trim();
                if line.is_empty() {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                if name.eq_ignore_ascii_case("authorization") {
                    authorized = value.trim() == format!("Bearer {KEY}");
                }
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = Some(value.trim().parse().unwrap());
                }
            }
            assert!(authorized);
            let mut body = vec![0; content_length.unwrap()];
            input.read_exact(&mut body).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
        }
    });
    (url, server)
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap()
}

#[test]
fn missing_route_allows_updates_but_auth_and_invalid_jobs_defer() {
    let poll = json!({"action":"poll"});
    let (url, server) = hub(vec![
        (poll.clone(), "404 Not Found", ""),
        (poll.clone(), "401 Unauthorized", ""),
        (poll.clone(), "200 OK", r#"{"job":"../../exec"}"#),
        (poll.clone(), "200 OK", "{}"),
        (poll, "200 OK", r#"{"job":null}"#),
    ]);
    let client = client();
    let mut removal = Decommission::new(&url, "test-1", std::env::current_exe().unwrap()).unwrap();
    assert!(matches!(removal.check(&client, KEY), Poll::Clear));
    assert!(matches!(removal.check(&client, KEY), Poll::Clear));
    removal.backoff = None;
    assert!(matches!(removal.check(&client, KEY), Poll::Wait));
    assert!(matches!(removal.check(&client, KEY), Poll::Wait));
    removal.backoff = None;
    assert!(matches!(removal.check(&client, KEY), Poll::Wait));
    removal.backoff = None;
    assert!(matches!(removal.check(&client, KEY), Poll::Wait));
    removal.backoff = None;
    assert!(matches!(removal.check(&client, KEY), Poll::Clear));
    server.join().unwrap();
}

#[test]
fn failed_hook_report_retries_without_dispatching_the_same_job_again() {
    let poll = json!({"action":"poll"});
    let failed = json!({"action":"failed","job": JOB,"detail":"hook failed"});
    const QUEUED: &str = r#"{"job":"a123456789abcdef0123456789abcdef"}"#;
    let (url, server) = hub(vec![
        (poll.clone(), "200 OK", QUEUED),
        (failed.clone(), "503 Service Unavailable", ""),
        (poll.clone(), "200 OK", QUEUED),
        (failed, "204 No Content", ""),
        (poll.clone(), "200 OK", QUEUED),
        (poll, "200 OK", r#"{"job":null}"#),
    ]);
    let client = client();
    let mut removal = Decommission::new(&url, "test-1", std::env::current_exe().unwrap()).unwrap();
    assert!(matches!(removal.check(&client, KEY), Poll::Job(job) if job == JOB));
    removal.failed(&client, KEY, JOB.into(), "hook failed".into());
    assert!(matches!(removal.check(&client, KEY), Poll::Wait));
    removal.backoff = None;
    assert!(matches!(removal.check(&client, KEY), Poll::Wait));
    assert!(matches!(removal.check(&client, KEY), Poll::Wait));
    assert!(matches!(removal.check(&client, KEY), Poll::Clear));
    server.join().unwrap();
}

#[test]
fn uncertain_handoff_requires_failed_ack_or_keeps_waiting_for_stop() {
    for (status, failure_recorded) in [("200 OK", true), ("409 Conflict", false)] {
        let failed = json!({"action":"failed","job":JOB,"detail":"hook timed out"});
        let (url, server) = hub(vec![(failed, status, "")]);
        let mut removal =
            Decommission::new(&url, "test-1", std::env::current_exe().unwrap()).unwrap();
        let stop_checks = std::cell::Cell::new(0);
        removal.wait_for_stop_or_failure(
            &client(),
            KEY,
            JOB.into(),
            Some("hook timed out".into()),
            || {
                stop_checks.set(stop_checks.get() + 1);
                stop_checks.get() > 2
            },
        );
        assert_eq!(removal.failure.is_some(), failure_recorded);
        assert_eq!(stop_checks.get(), if failure_recorded { 1 } else { 3 });
        server.join().unwrap();
    }
}

#[test]
fn native_hook_is_local_and_receives_only_the_validated_job() {
    let directory = std::env::temp_dir().join(format!(
        "rcrrelay-hook-{}",
        rcremote::relay::random_secret()
    ));
    fs::create_dir(&directory).unwrap();
    let url = Url::parse("http://127.0.0.1").unwrap();
    assert!(Decommission::new(&url, "test-1", PathBuf::from("hook.exe")).is_err());
    assert!(Decommission::new(&url, "test-1", directory.clone()).is_err());
    for fixture in ["hook-fixture-success.exe", "hook-fixture-failure.exe"] {
        let hook = directory.join(fixture);
        fs::copy(std::env::current_exe().unwrap(), &hook).unwrap();
        let removal = Decommission::new(&url, "test-1", hook.clone()).unwrap();
        let marker = directory.join("called");
        assert!(matches!(
            removal.hand_off("../bad"),
            Err(HookError::NotStarted(_))
        ));
        assert!(!marker.exists());
        let result = removal.hand_off(JOB);
        if fixture.contains("failure") {
            assert!(matches!(result, Err(HookError::NotStarted(detail)) if detail.contains('7')));
        } else {
            if let Err(HookError::NotStarted(detail) | HookError::Uncertain(detail)) = result {
                panic!("local hook fixture failed: {detail}");
            }
        }
        assert_eq!(fs::read_to_string(&marker).unwrap(), JOB);
        fs::remove_file(marker).unwrap();
        fs::remove_file(hook).unwrap();
    }
    fs::remove_dir(directory).unwrap();
}

// A copy of the test executable runs this fixture when its only argument is JOB.
#[test]
fn a123456789abcdef0123456789abcdef() {
    let executable = std::env::current_exe().unwrap();
    let name = executable.file_name().unwrap().to_string_lossy();
    if !name.starts_with("hook-fixture-") {
        return;
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert_eq!(args, [JOB]);
    fs::write(executable.with_file_name("called"), JOB).unwrap();
    if name.contains("failure") {
        std::process::exit(7);
    }
}
