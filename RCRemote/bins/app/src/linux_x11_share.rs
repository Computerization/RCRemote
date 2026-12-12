//! Local-consent X11 desktop capture. Compile this module only on Linux.
//!
//! Start on a worker in the interactive user's X11 session. Forward only
//! complete frames while the share is active, and discard queued frames on stop.

use std::env;
use std::io::{self, Read};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const STOP_POLL: Duration = Duration::from_millis(50);

/// One approved share. Dropping it stops capture and closes the local dialog.
pub(crate) struct X11Share {
    frames: ChildStdout,
    frame_bytes: usize,
    active: Arc<AtomicBool>,
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl X11Share {
    /// Returns None if local consent is declined. Frames are tightly packed RGB24.
    /// Callers must supply a peer label from the authenticated session.
    pub(crate) fn request(
        peer: &str,
        width: u32,
        height: u32,
        fps: u32,
        cancelled: Arc<AtomicBool>,
    ) -> io::Result<Option<Self>> {
        if peer.is_empty()
            || peer.chars().count() > 120
            || peer.chars().any(char::is_control)
            || !(1..=3840).contains(&width)
            || !(1..=2160).contains(&height)
            || !(1..=60).contains(&fps)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid share parameters",
            ));
        }

        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        let display = local_display()?;
        let prompt = format!(
            "Share this entire X11 screen with {peer}?\n\nThe viewer can see windows and notifications. Remote keyboard and mouse control are disabled. You can stop sharing at any time."
        );
        let mut consent = dialog()
            .args([
                "--question",
                "--no-markup",
                "--default-cancel",
                "--timeout=30",
            ])
            .arg("--ok-label=Share screen")
            .arg("--cancel-label=Do not share")
            .arg(format!("--text={prompt}"))
            .spawn()?;
        loop {
            if cancelled.load(Ordering::Acquire) {
                terminate(&mut consent);
                return Ok(None);
            }
            match consent.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return Ok(None),
                Ok(None) => thread::sleep(STOP_POLL),
                Err(error) => {
                    terminate(&mut consent);
                    return Err(error);
                }
            }
        }

        let active = Arc::new(AtomicBool::new(false));
        let worker_active = Arc::clone(&active);
        let (stop, stop_rx) = mpsc::channel();
        let (ready, ready_rx) = mpsc::sync_channel(0);
        let worker = thread::Builder::new()
            .name("x11-share".into())
            .spawn(move || {
                if cancelled.load(Ordering::Acquire) {
                    let _ = ready.send(Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "viewer disconnected",
                    )));
                    return;
                }
                let running = start_children(&display, width, height, fps);
                match running {
                    Ok((mut notice, mut capture, frames)) => {
                        worker_active.store(true, Ordering::Release);
                        if ready.send(Ok(frames)).is_ok() {
                            loop {
                                if cancelled.load(Ordering::Acquire)
                                    || !matches!(
                                        stop_rx.recv_timeout(STOP_POLL),
                                        Err(mpsc::RecvTimeoutError::Timeout)
                                    )
                                    || !matches!(notice.try_wait(), Ok(None))
                                    || !matches!(capture.try_wait(), Ok(None))
                                {
                                    break;
                                }
                            }
                        }
                        worker_active.store(false, Ordering::Release);
                        cancelled.store(true, Ordering::Release);
                        terminate(&mut capture);
                        terminate(&mut notice);
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })?;

        let frames = match ready_rx.recv() {
            Ok(Ok(frames)) => frames,
            Ok(Err(error)) => {
                let _ = worker.join();
                return Err(error);
            }
            Err(_) => {
                let _ = worker.join();
                return Err(io::Error::other("X11 capture worker did not start"));
            }
        };

        Ok(Some(Self {
            frames,
            frame_bytes: (width * height * 3) as usize,
            active,
            stop,
            worker: Some(worker),
        }))
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Returns false when capture ends. Do not forward the buffer in that case.
    pub(crate) fn read_frame(&mut self, buffer: &mut [u8]) -> io::Result<bool> {
        if buffer.len() != self.frame_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "incorrect RGB24 frame buffer size",
            ));
        }
        if !self.is_active() {
            return Ok(false);
        }
        match self.frames.read_exact(buffer) {
            Ok(()) => Ok(self.is_active()),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                self.stop();
                Ok(false)
            }
            Err(error) => {
                self.stop();
                Err(error)
            }
        }
    }

    pub(crate) fn stop(&mut self) {
        self.active.store(false, Ordering::Release);
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for X11Share {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn local_display() -> io::Result<String> {
    if env::var("XDG_SESSION_TYPE").as_deref() != Ok("x11")
        || env::var_os("WAYLAND_DISPLAY").is_some()
        || env::var_os("SSH_CONNECTION").is_some()
        || env::var_os("SSH_CLIENT").is_some()
        || env::var_os("SSH_TTY").is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "an interactive local X11 session is required",
        ));
    }

    let display = env::var("DISPLAY").unwrap_or_default();
    let valid = display.strip_prefix(':').is_some_and(|address| {
        let mut parts = address.split('.');
        let numeric =
            |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        parts.next().is_some_and(numeric)
            && parts.next().is_none_or(numeric)
            && parts.next().is_none()
    });
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a local X11 display is required",
        ));
    }
    Ok(display)
}

fn dialog() -> Command {
    let mut command = Command::new("zenity");
    command
        .env("GDK_BACKEND", "x11")
        .arg("--title=RCRemote screen sharing")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn start_children(
    display: &str,
    width: u32,
    height: u32,
    fps: u32,
) -> io::Result<(Child, Child, ChildStdout)> {
    let mut notice = dialog()
        .args([
            "--info",
            "--no-markup",
            "--ok-label=Stop sharing",
            "--text=RCRemote is sharing this X11 screen. Close this window or choose Stop sharing to end capture.",
        ])
        .spawn()?;

    let capture = (|| {
        if notice.try_wait()?.is_some() {
            return Err(io::Error::other("screen sharing indicator closed"));
        }
        let mut capture = Command::new("ffmpeg")
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "x11grab", "-framerate"])
            .arg(fps.to_string())
            .arg("-i")
            .arg(display)
            .args(["-an", "-sn", "-dn", "-vf"])
            .arg(format!(
                "scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
            ))
            .args(["-pix_fmt", "rgb24", "-c:v", "rawvideo", "-f", "rawvideo", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let Some(frames) = capture.stdout.take() else {
            terminate(&mut capture);
            return Err(io::Error::other("X11 capture output unavailable"));
        };
        Ok((capture, frames))
    })();

    match capture {
        Ok((capture, frames)) => Ok((notice, capture, frames)),
        Err(error) => {
            terminate(&mut notice);
            Err(error)
        }
    }
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}
