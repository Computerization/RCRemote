use super::Cancellation;
use std::{
    collections::VecDeque,
    io::{BufReader, Read, Write},
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(10);
const REAP_BUDGET: Duration = Duration::from_millis(30);
const STDERR_LIMIT: usize = 1024;

pub(super) struct Process<T> {
    child: Option<Child>,
    input: Option<SyncSender<Vec<Vec<u8>>>>,
    output: Option<Receiver<Result<T, String>>>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
}

impl<T: Send + 'static> Process<T> {
    pub fn spawn(
        program: &Path,
        args: &[String],
        mut read_frame: impl FnMut(&mut BufReader<ChildStdout>) -> Result<T, String> + Send + 'static,
    ) -> Result<Self, String> {
        super::privilege::check()?;
        let mut command = Command::new(program);
        command
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-filter_threads",
                "1",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command
            .spawn()
            .map_err(|err| format!("starting FFmpeg: {err}"))?;
        let mut stdin = child.stdin.take().expect("piped FFmpeg stdin");
        let stdout = child.stdout.take().expect("piped FFmpeg stdout");
        let mut child_stderr = child.stderr.take().expect("piped FFmpeg stderr");
        let (input, jobs) = mpsc::sync_channel::<Vec<Vec<u8>>>(1);
        let (frames, output) = mpsc::sync_channel(1);
        let process = Self {
            child: Some(child),
            input: Some(input),
            output: Some(output),
            stderr: Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_LIMIT))),
        };
        let stderr = Arc::clone(&process.stderr);
        worker("rcr-ffmpeg-errors", move || {
            let mut buf = [0; STDERR_LIMIT];
            while let Ok(n @ 1..) = child_stderr.read(&mut buf) {
                if let Ok(mut tail) = stderr.lock() {
                    let excess = (tail.len() + n).saturating_sub(STDERR_LIMIT);
                    tail.drain(..excess);
                    tail.extend(&buf[..n]);
                }
            }
        })?;
        worker("rcr-ffmpeg-input", move || {
            while let Ok(buffers) = jobs.recv() {
                for chunk in buffers {
                    if stdin.write_all(&chunk).is_err() {
                        return;
                    }
                }
            }
        })?;
        worker("rcr-ffmpeg-output", move || {
            let mut source = BufReader::new(stdout);
            loop {
                let frame = read_frame(&mut source);
                let failed = frame.is_err();
                if frames.send(frame).is_err() || failed {
                    return;
                }
            }
        })?;
        Ok(process)
    }

    pub fn submit(&self, data: Vec<Vec<u8>>, cancel: &Cancellation) -> Result<(), String> {
        cancel.check()?;
        self.input
            .as_ref()
            .expect("live FFmpeg input")
            .try_send(data)
            .map_err(|_| self.failure("FFmpeg input pipe closed or busy"))
    }

    pub fn receive(&self, deadline: Instant, cancel: &Cancellation) -> Result<T, String> {
        loop {
            cancel.check()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self
                .output
                .as_ref()
                .expect("live FFmpeg output")
                .recv_timeout(remaining.min(POLL))
            {
                Ok(result) => return result.map_err(|reason| self.failure(&reason)),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.failure("FFmpeg output pipe closed"))
                }
                Err(RecvTimeoutError::Timeout) if remaining.is_zero() => {
                    return Err(self.failure("FFmpeg frame deadline elapsed"));
                }
                Err(RecvTimeoutError::Timeout) => (),
            }
        }
    }

    fn failure(&self, reason: &str) -> String {
        let bytes: Vec<_> = self
            .stderr
            .lock()
            .map(|tail| tail.iter().copied().collect())
            .unwrap_or_default();
        let tail = String::from_utf8_lossy(&bytes);
        let tail = tail.trim();
        if tail.is_empty() {
            reason.into()
        } else {
            format!("{reason} ({tail})")
        }
    }
}

impl<T> Drop for Process<T> {
    fn drop(&mut self) {
        self.input.take();
        self.output.take();
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = child.kill();
        let deadline = Instant::now() + REAP_BUDGET;
        while let Ok(None) = child.try_wait() {
            if Instant::now() >= deadline {
                // Handle delayed OS teardown without blocking capture or UI.
                let _ = worker("rcr-ffmpeg-reap", move || {
                    let _ = child.wait();
                });
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn worker(name: &str, f: impl FnOnce() + Send + 'static) -> Result<(), String> {
    thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .map(|_| ())
        .map_err(|err| format!("starting FFmpeg pipe worker: {err}"))
}
