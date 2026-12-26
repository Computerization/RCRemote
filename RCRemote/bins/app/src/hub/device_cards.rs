use super::State;
use rcremote::hub::{
    decode_desktop_preview, DesktopPreview, DeviceCardRequest, DeviceCards, SyncRequest,
    MAX_DESKTOP_PREVIEW_EDGE,
};
use std::sync::Arc;

pub(crate) struct Preview {
    pub revision: String,
    pub image: eframe::egui::ColorImage,
    pub texture: std::sync::OnceLock<eframe::egui::TextureHandle>,
}

impl Preview {
    fn decode(preview: DesktopPreview) -> Option<Self> {
        let bytes = decode_desktop_preview(&preview.jpeg)?;
        let mut reader =
            image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_DESKTOP_PREVIEW_EDGE);
        limits.max_image_height = Some(MAX_DESKTOP_PREVIEW_EDGE);
        limits.max_alloc = Some(4 * 1024 * 1024);
        reader.limits(limits);
        let rgb = reader.decode().ok()?.into_rgb8();
        let size = [rgb.width() as usize, rgb.height() as usize];
        Some(Self {
            revision: preview.revision,
            image: eframe::egui::ColorImage::from_rgb(size, rgb.as_raw()),
            texture: Default::default(),
        })
    }
}

#[derive(Default)]
pub(super) struct Sync {
    #[cfg(windows)]
    publisher: publisher::Publisher,
}

impl Sync {
    pub(super) fn prepare(&mut self, request: &mut SyncRequest, state: &State, share: bool) {
        let cards = DeviceCardRequest {
            known_previews: state
                .desktop_previews
                .iter()
                .take(96)
                .map(|(id, preview)| (id.clone(), preview.revision.clone()))
                .collect(),
            preview: {
                #[cfg(windows)]
                {
                    self.publisher.report(request.can_host && share)
                }
                #[cfg(not(windows))]
                {
                    let _ = share;
                    None
                }
            },
        };
        request.device_cards = Some(cards);
        // Directory extras must fit beside the control heartbeat.
        if serde_json::to_vec(request).map_or(true, |body| body.len() > 16 * 1024) {
            if let Some(cards) = request.device_cards.as_mut() {
                cards.known_previews.clear();
            }
            if serde_json::to_vec(request).map_or(true, |body| body.len() > 16 * 1024) {
                request.device_cards.as_mut().unwrap().preview = None;
            }
        }
    }

    pub(super) fn receive(
        &mut self,
        request: Option<&DeviceCardRequest>,
        reply: Option<DeviceCards>,
        state: &mut State,
    ) {
        #[cfg(windows)]
        self.publisher.acknowledge(
            reply.is_some(),
            request.is_some_and(|r| r.preview.is_some()),
        );
        #[cfg(not(windows))]
        let _ = request;
        let cards = reply.unwrap_or_default();
        state.offline_devices = cards.offline_devices;
        state
            .desktop_previews
            .retain(|id, _| cards.preview_devices.contains(id));
        for (id, preview) in cards.previews {
            if cards.preview_devices.contains(&id) {
                if let Some(preview) = Preview::decode(preview) {
                    state.desktop_previews.insert(id, Arc::new(preview));
                }
            }
        }
    }
}

#[cfg(windows)]
mod publisher {
    use crate::capture::{enumerate_monitor_infos, is_input_desktop, GdiCapturer};
    use rcremote::hub::{encode_desktop_preview, DesktopPreviewReport, MAX_DESKTOP_PREVIEW_EDGE};
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    use std::time::{Duration, Instant};

    const INTERVAL: Duration = Duration::from_secs(12);

    #[derive(Default)]
    pub(super) struct Publisher {
        supported: bool,
        next_capture: Option<Instant>,
        capture: Option<Receiver<DesktopPreviewReport>>,
        pending: Option<(DesktopPreviewReport, Instant)>,
    }

    impl Publisher {
        pub(super) fn report(&mut self, enabled: bool) -> Option<DesktopPreviewReport> {
            if !self.supported {
                return Some(DesktopPreviewReport::Clear);
            }
            if !enabled || !is_input_desktop().unwrap_or(false) {
                self.capture = None;
                self.pending = None;
                self.next_capture = None;
                return Some(DesktopPreviewReport::Clear);
            }
            let now = Instant::now();
            if let Some(receiver) = &self.capture {
                match receiver.try_recv() {
                    Ok(report) => {
                        self.capture = None;
                        self.pending = Some((report, now));
                    }
                    Err(TryRecvError::Disconnected) => self.capture = None,
                    Err(TryRecvError::Empty) => {}
                }
            }
            if self.capture.is_none() && self.next_capture.is_none_or(|at| now >= at) {
                self.next_capture = Some(now + INTERVAL);
                let (tx, rx) = mpsc::channel();
                self.capture = Some(rx);
                std::thread::spawn(move || {
                    let report = desktop_jpeg()
                        .map_or(DesktopPreviewReport::Clear, DesktopPreviewReport::Image);
                    let _ = tx.send(report);
                });
            }
            self.pending
                .as_ref()
                .filter(|(_, at)| now.duration_since(*at) < INTERVAL)
                .map(|(report, _)| report.clone())
        }

        pub(super) fn acknowledge(&mut self, supported: bool, sent: bool) {
            self.supported = supported;
            if sent {
                self.pending = None;
            }
        }
    }

    fn desktop_jpeg() -> Option<String> {
        if !is_input_desktop().ok()? {
            return None;
        }
        let index = enumerate_monitor_infos()
            .iter()
            .position(|monitor| monitor.primary)?;
        let mut capture = GdiCapturer::new(index).ok()?;
        let (width, height) = (capture.width as u32, capture.height as u32);
        let stride = capture.stride;
        let pixels = capture.grab().ok()?;
        if !is_input_desktop().ok()? {
            return None;
        }
        let scale = width.max(height).max(MAX_DESKTOP_PREVIEW_EDGE);
        let small_width = (width * MAX_DESKTOP_PREVIEW_EDGE / scale).max(1);
        let small_height = (height * MAX_DESKTOP_PREVIEW_EDGE / scale).max(1);
        let rgb = image::RgbImage::from_fn(small_width, small_height, |x, y| {
            let offset = (y * height / small_height) as usize * stride
                + (x * width / small_width) as usize * 4;
            image::Rgb([pixels[offset + 2], pixels[offset + 1], pixels[offset]])
        });
        for quality in [55, 35] {
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
                .encode_image(&rgb)
                .ok()?;
            if let Some(encoded) = encode_desktop_preview(&jpeg) {
                return Some(encoded);
            }
        }
        let reduced = image::imageops::thumbnail(&rgb, 192, 192);
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 24)
            .encode_image(&reduced)
            .ok()?;
        encode_desktop_preview(&jpeg)
    }
}
