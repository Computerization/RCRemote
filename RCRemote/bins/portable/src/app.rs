mod home;
mod session;

use crate::input;
use eframe::egui::{self, Color32, Context, TextureHandle};
use rcr::client::{self, ClientHandle, FrameInfo, NetEvent};
use rcr::connection::{Preview, POLL_INTERVAL};
use rcr::display::DisplayModes;
use rcremote::peer::PeerInfo;
use rcremote::transport::TransportKind;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

pub struct Controller {
    code: String,
    status: String,
    handle: Option<ClientHandle>,
    events: Option<Receiver<NetEvent>>,
    route: Option<TransportKind>,
    peer: Option<PeerInfo>,
    preview: Preview,
    overlay: bool,
    texture: Option<TextureHandle>,
    input: input::RemoteInput,
    size: [u32; 2],
    monitor: u8,
    monitors: usize,
    modes: Option<DisplayModes>,
    files: Option<Vec<(String, u64)>>,
    fps: u32,
    kbps: u32,
    rtt: Option<u32>,
    limited: bool,
    goal: u32,
    bitrate: u32,
    true_color: bool,
    actual_true_color: bool,
    clipboard: bool,
    view_only: bool,
}

impl Controller {
    pub fn new(code: Option<String>) -> Self {
        let start = code.is_some();
        let mut controller = Self {
            code: code.unwrap_or_default(),
            status: String::new(),
            handle: None,
            events: None,
            route: None,
            peer: None,
            preview: Preview::default(),
            overlay: false,
            texture: None,
            input: input::RemoteInput::default(),
            size: [0, 0],
            monitor: 0,
            monitors: 0,
            modes: None,
            files: None,
            fps: 0,
            kbps: 0,
            rtt: None,
            limited: false,
            goal: 30,
            bitrate: 20_000,
            true_color: false,
            actual_true_color: false,
            clipboard: true,
            view_only: false,
        };
        if start {
            controller.connect();
        }
        controller
    }

    fn connect(&mut self) {
        if rcremote::relay::parse_invitation(&self.code).is_ok() {
            self.status = "请在被控端使用节点接入信息，再粘贴它生成的连接码".into();
            return;
        }
        let (address, token) = match client::parse_target(&self.code) {
            Ok(destination) => destination,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        let (tx, rx) = mpsc::channel();
        self.events = Some(rx);
        self.status = "正在连接".into();
        self.handle = Some(client::start(address, token, true, tx));
    }

    fn tune(&self) {
        if let Some(handle) = &self.handle {
            handle.set_quality(78, self.goal, self.bitrate, self.true_color, false);
        }
    }

    fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.input.release(&handle);
            if self.route.is_some() {
                handle.disconnect();
            } else {
                handle.cancel_connection();
            }
        }
        self.clear_session();
    }

    fn clear_session(&mut self) {
        self.handle = None;
        self.events = None;
        self.route = None;
        self.peer = None;
        self.texture = None;
        self.input = input::RemoteInput::default();
        self.size = [0, 0];
        self.monitor = 0;
        self.monitors = 0;
        self.modes = None;
        self.files = None;
        self.fps = 0;
        self.kbps = 0;
        self.rtt = None;
        self.limited = false;
        self.actual_true_color = false;
    }

    fn update_session(&mut self, ctx: &Context) {
        let mut frame = None;
        while let Some(event) = self.events.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                NetEvent::Connected(route, peer) => {
                    self.route = Some(route);
                    self.peer = Some(peer);
                    self.preview.set_target(None);
                    self.status.clear();
                    self.tune();
                    if let Some(handle) = &self.handle {
                        handle.set_clipboard_sync(self.clipboard);
                    }
                }
                NetEvent::Connecting(message) | NetEvent::Error(message) => self.status = message,
                NetEvent::ConnectionFailed(message) => {
                    self.clear_session();
                    self.status = message;
                }
                NetEvent::Disconnected(_) => {
                    self.clear_session();
                    self.status = "已断开连接".into();
                }
                NetEvent::DisplayModes(modes) => self.modes = Some(modes),
                NetEvent::ScreenInfo {
                    w,
                    h,
                    monitor,
                    monitors,
                } => {
                    self.size = [w, h];
                    self.monitor = monitor;
                    self.monitors = monitors;
                    self.texture = None;
                    frame = None;
                    if let Some(handle) = &self.handle {
                        self.input.release(handle);
                    }
                }
                NetEvent::Frame(latest) => {
                    if let Some(latest) = latest.lock().unwrap().take() {
                        frame = Some(latest);
                    }
                }
                NetEvent::Stat { fps, kbps, rtt } => {
                    self.fps = fps;
                    self.kbps = kbps;
                    self.rtt = rtt;
                }
                NetEvent::ServerStat { limited, .. } => self.limited = limited,
                NetEvent::FileStatus { message, .. } => self.status = message,
                NetEvent::SharedFiles { files, .. } => self.files = Some(files),
                NetEvent::AudioFailed { .. } => {}
            }
        }
        if self.route.is_some() {
            if let Some(frame) = frame {
                self.present(ctx, &frame);
            }
        }
    }

    fn present(&mut self, ctx: &Context, frame: &FrameInfo) {
        self.actual_true_color = frame.true_color;
        let width = frame.width as usize;
        let height = frame.height as usize;
        let mut pixels = Vec::with_capacity(width * height);
        for row in frame.data.chunks_exact(frame.stride).take(height) {
            pixels.extend(
                row[..width * 4]
                    .chunks_exact(4)
                    .map(|p| Color32::from_rgb(p[2], p[1], p[0])),
            );
        }
        let image = egui::ColorImage {
            size: [width, height],
            pixels,
        };
        let options = egui::TextureOptions::LINEAR;
        if let Some(texture) = &mut self.texture {
            texture.set(image, options);
        } else {
            self.texture = Some(ctx.load_texture("remote-screen", image, options));
        }
    }
}

impl eframe::App for Controller {
    fn update(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        let was_connected = self.route.is_some();
        self.update_session(ctx);
        if self.route.is_some() {
            self.session(ctx);
        } else {
            if was_connected {
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            self.home(ctx);
        }
        if self.handle.is_some() {
            ctx.request_repaint_after(Duration::from_millis(8));
        } else if self.preview.pending() {
            ctx.request_repaint_after(POLL_INTERVAL);
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop();
    }
}
