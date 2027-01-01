mod inventory;
use super::State;
use rcremote::hub::{
    decode_hd_preview, DesktopPreview, DeviceCardRequest, DeviceCards, SyncRequest, HD_PREVIEW_EDGE,
};
use std::sync::Arc;

pub(crate) struct Preview {
    pub revision: String,
    pub image: eframe::egui::ColorImage,
    pub texture: [std::sync::OnceLock<(eframe::egui::TextureHandle, eframe::egui::TextureHandle)>; 2],
}

impl Preview {
    fn decode(preview: DesktopPreview) -> Option<Self> {
        if !preview.wallpaper {
            return None;
        }
        let bytes = decode_hd_preview(&preview.jpeg)?;
        let mut reader =
            image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(HD_PREVIEW_EDGE);
        limits.max_image_height = Some(HD_PREVIEW_EDGE);
        limits.max_alloc = Some(12 * 1024 * 1024);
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
    inventory: Option<std::sync::mpsc::Receiver<rcremote::hub::DeviceHardware>>,
    hardware: Option<rcremote::hub::DeviceHardware>,
    collected_at: Option<std::time::Instant>,
    #[cfg(windows)]
    publisher: publisher::Publisher,
}

impl Sync {
    pub(super) fn prepare(&mut self, request: &mut SyncRequest, state: &State) {
        if self.collected_at.is_none_or(|at| at.elapsed().as_secs() >= 1800) && self.inventory.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.inventory = Some(rx);
            self.collected_at = Some(std::time::Instant::now());
            std::thread::spawn(move || {
                let _ = tx.send(inventory::collect());
            });
        }
        if let Some(rx) = &self.inventory {
            match rx.try_recv() {
                Ok(hardware) => {
                    self.hardware = Some(hardware);
                    self.inventory = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.inventory = None,
                Err(_) => {}
            }
        }
        #[cfg(windows)]
        let (wallpaper, hd_wallpaper) = self.publisher.report(request.can_host);
        #[cfg(not(windows))]
        let (wallpaper, hd_wallpaper) = (None, None);
        let limit = if hd_wallpaper.is_some() {
            rcremote::hub::HD_SYNC_BYTES
        } else {
            16 * 1024
        };
        let cards = DeviceCardRequest {
            wants_hd: true,
            hd_wallpaper,
            hardware: self.hardware.clone(),
            known_previews: state
                .desktop_previews
                .iter()
                .take(96)
                .map(|(id, preview)| (id.clone(), preview.revision.clone()))
                .collect(),
            wallpaper,
        };
        request.device_cards = Some(cards);
        // Directory extras must fit beside the control heartbeat.
        if serde_json::to_vec(request).map_or(true, |body| body.len() > limit) {
            if let Some(cards) = request.device_cards.as_mut() {
                cards.hardware = None;
                cards.known_previews.clear();
            }
            if serde_json::to_vec(request).map_or(true, |body| body.len() > limit) {
                request.device_cards = None;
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
            reply.as_ref().is_some_and(|cards| cards.supports_wallpaper),
            reply.as_ref().is_some_and(|cards| cards.supports_hd),
            request,
        );
        #[cfg(not(windows))]
        let _ = request;
        let cards = reply.unwrap_or_default();
        state.offline_devices = cards.offline_devices;
        state.desktop_previews.retain(|id, _| {
            cards.supports_wallpaper
                && (cards.preview_devices.contains(id)
                    || state.offline_devices.iter().any(|device| device.id == *id))
        });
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
    use rcremote::hub::{encode_desktop_preview, DesktopPreviewReport, MAX_DESKTOP_PREVIEW_EDGE};
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };

    const INTERVAL: Duration = Duration::from_secs(12);

    #[derive(Default)]
    pub(super) struct Publisher {
        supported: bool,
        hd: bool,
        previous: Option<(String, Instant)>,
        next_read: Option<Instant>,
        reading: Option<Receiver<(DesktopPreviewReport, Option<String>)>>,
        pending: Option<((DesktopPreviewReport, Option<String>), Instant)>,
    }

    impl Publisher {
        pub(super) fn report(&mut self, enabled: bool) -> (Option<DesktopPreviewReport>, Option<String>) {
            if !self.supported {
                return (None, None);
            }
            if !enabled {
                self.reading = None;
                self.pending = None;
                self.next_read = None;
                self.previous = None;
                return (Some(DesktopPreviewReport::Clear), None);
            }
            let now = Instant::now();
            if let Some(receiver) = &self.reading {
                match receiver.try_recv() {
                    Ok(report) => {
                        self.reading = None;
                        self.pending = Some((report, now));
                    }
                    Err(TryRecvError::Disconnected) => self.reading = None,
                    Err(TryRecvError::Empty) => {}
                }
            }
            if self.reading.is_none() && self.next_read.is_none_or(|at| now >= at) {
                self.next_read = Some(now + INTERVAL);
                let (tx, rx) = mpsc::channel();
                self.reading = Some(rx);
                std::thread::spawn(move || {
                    let report = wallpaper_jpeg().unwrap_or((DesktopPreviewReport::Clear, None));
                    let _ = tx.send(report);
                });
            }
            self.pending
                .as_ref()
                .filter(|(_, at)| now.duration_since(*at) < INTERVAL)
                .map(|((report, hd), _)| {
                    let hd = hd.as_ref().filter(|data| {
                        self.hd
                            && self
                                .previous
                                .as_ref()
                                .is_none_or(|(old, at)| old != *data || at.elapsed().as_secs() >= 120)
                    });
                    (Some(report.clone()), hd.cloned())
                })
                .unwrap_or_default()
        }

        pub(super) fn acknowledge(
            &mut self,
            supported: bool,
            hd: bool,
            sent: Option<&rcremote::hub::DeviceCardRequest>,
        ) {
            self.supported = supported;
            self.hd = hd;
            if !hd {
                self.previous = None;
            }
            if let Some(sent) = sent.filter(|r| r.wallpaper.is_some()) {
                self.pending = None;
                if let Some(data) = &sent.hd_wallpaper {
                    self.previous = Some((data.clone(), Instant::now()));
                } else if matches!(sent.wallpaper, Some(DesktopPreviewReport::Clear)) {
                    self.previous = None;
                }
            }
        }
    }

    fn wallpaper_jpeg() -> Option<(DesktopPreviewReport, Option<String>)> {
        use std::os::windows::ffi::OsStringExt;

        let mut path = [0u16; 260];
        unsafe {
            SystemParametersInfoW(
                SPI_GETDESKWALLPAPER,
                path.len() as u32,
                Some(path.as_mut_ptr().cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        }
        .ok()?;
        let end = path.iter().position(|&unit| unit == 0)?;
        if end == 0 {
            return None;
        }
        let path = std::ffi::OsString::from_wide(&path[..end]);
        let mut reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        compress(&reader.decode().ok()?)
    }

    pub(super) fn compress(image: &image::DynamicImage) -> Option<(DesktopPreviewReport, Option<String>)> {
        use rcremote::hub::{encode_hd_preview, HD_PREVIEW_EDGE};
        let edge = HD_PREVIEW_EDGE.min(image.width().max(image.height()));
        let scaled = image.resize(edge, edge, image::imageops::FilterType::Triangle);
        let encode = |sizes: &[(u32, u8)], pack: fn(&[u8]) -> Option<String>| {
            for &(size, quality) in sizes {
                let size = size.min(edge);
                let rgb = scaled.thumbnail(size, size).into_rgb8();
                let mut jpeg = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
                    .encode_image(&rgb)
                    .ok()?;
                if let Some(encoded) = pack(&jpeg) {
                    return Some(encoded);
                }
            }
            None
        };
        let small = encode(
            &[
                (MAX_DESKTOP_PREVIEW_EDGE, 65),
                (320, 50),
                (240, 40),
                (160, 28),
                (96, 25),
            ],
            encode_desktop_preview,
        )?;
        let hd = encode(
            &[(960, 88), (848, 80), (720, 74), (576, 68), (448, 60), (320, 48)],
            encode_hd_preview,
        );
        Some((DesktopPreviewReport::Image(small), hd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn hd_preview_preserves_widescreen_and_legacy_budget() {
        let rgb = image::RgbImage::from_fn(1920, 1080, |x, y| {
            image::Rgb([(x / 8) as u8, (y / 5) as u8, ((x + y) / 12) as u8])
        });
        let (rcremote::hub::DesktopPreviewReport::Image(legacy), Some(hd)) =
            publisher::compress(&image::DynamicImage::ImageRgb8(rgb)).unwrap()
        else {
            panic!()
        };
        assert!(rcremote::hub::decode_desktop_preview(&legacy).is_some());
        let decoded = Preview::decode(DesktopPreview {
            revision: "hd".into(),
            jpeg: hd,
            wallpaper: true,
        })
        .unwrap();
        assert_eq!(decoded.image.size, [960, 540]);
    }

    #[test]
    fn card_only_decodes_wallpaper_from_the_hub() {
        let image = image::RgbImage::from_pixel(8, 4, image::Rgb([45, 97, 177]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode_image(&image)
            .unwrap();
        let jpeg = rcremote::hub::encode_desktop_preview(&jpeg).unwrap();
        let desktop: DesktopPreview = serde_json::from_value(serde_json::json!({
            "revision": "sample",
            "jpeg": jpeg,
        }))
        .unwrap();
        assert!(Preview::decode(desktop.clone()).is_none());
        let wallpaper = Preview::decode(DesktopPreview {
            wallpaper: true,
            ..desktop
        })
        .unwrap();
        assert_eq!(wallpaper.image.size, [8, 4]);
    }
}
