use rcremote::proto::{Frame, MsgType, Reader};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub(crate) const MAX_EXTRA_WINDOWS: usize = 3;
pub(crate) const EXTRA_EPOCH_START: u32 = 1 << 31;
const MAX_IMAGE_SIDE: u32 = 2048;
const MAX_ENCODED: usize = 768 * 1024;

pub struct Picture {
    pub(crate) epoch: u32,
    pub(crate) surface_size: [u32; 2],
    pub(crate) image_size: [u32; 2],
    pub(crate) bgra: Vec<u8>,
}

pub enum Update {
    Picture(Picture),
    Paused,
    Closed,
}

pub(crate) type Latest = Arc<Mutex<BTreeMap<u32, Update>>>;

#[cfg(windows)]
pub(crate) fn encode(id: u32, epoch: u32, size: [u32; 2], bgra: &[u8]) -> Option<Frame> {
    use rcremote::proto::Writer;
    let [width, height] = size;
    let factor = f64::from(MAX_IMAGE_SIDE) / f64::from(width.max(height));
    let image_size = if factor < 1.0 {
        size.map(|side| (f64::from(side) * factor).round().max(1.0) as u32)
    } else {
        size
    };
    let [image_width, image_height] = image_size;
    let mut samples = Vec::new();
    let image = if size == image_size {
        bgra
    } else {
        samples.reserve(image_width as usize * image_height as usize * 4);
        for y in 0..image_height {
            for x in 0..image_width {
                let pixel = ((y * height / image_height) as usize * width as usize
                    + (x * width / image_width) as usize)
                    * 4;
                samples.extend_from_slice(&bgra[pixel..pixel + 4]);
            }
        }
        &samples
    };
    let mut wire = Writer::new();
    wire.u32(epoch)
        .u32(width)
        .u32(height)
        .u32(image_width)
        .u32(image_height);
    let (format, encoded) =
        if let Some(encoded) = rcremote::codec::compress_frame_bounded(image, 1, 192 * 1024) {
            (0, encoded)
        } else {
            let rgb: Vec<u8> = image
                .chunks_exact(4)
                .flat_map(|p| [p[2], p[1], p[0]])
                .collect();
            let mut encoded = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 83)
                .encode(
                    &rgb,
                    image_width,
                    image_height,
                    image::ExtendedColorType::Rgb8,
                )
                .ok()?;
            (1, encoded)
        };
    if encoded.len() > MAX_ENCODED {
        return None;
    }
    wire.u8(format);
    let mut payload = wire.finish();
    payload.extend(encoded);
    Some(Frame::new(MsgType::WindowPicture, id, payload))
}

fn decode(bytes: &[u8]) -> Option<Picture> {
    let mut wire = Reader::new(bytes);
    let epoch = wire.u32().ok()?;
    let surface_size = [wire.u32().ok()?, wire.u32().ok()?];
    let image_size = [wire.u32().ok()?, wire.u32().ok()?];
    let format = wire.u8().ok()?;
    let encoded = wire.take(wire.remaining()).ok()?;
    if !(EXTRA_EPOCH_START..u32::MAX).contains(&epoch)
        || surface_size
            .iter()
            .any(|&side| !(1..=16384).contains(&side))
        || image_size
            .iter()
            .any(|&side| !(1..=MAX_IMAGE_SIDE).contains(&side))
        || encoded.is_empty()
        || encoded.len() > MAX_ENCODED
    {
        return None;
    }
    let expect = image_size[0] as usize * image_size[1] as usize * 4;
    let bgra = match format {
        0 => rcremote::codec::decompress(encoded, expect).ok()?,
        1 => {
            let mut reader = image::ImageReader::with_format(
                std::io::Cursor::new(encoded),
                image::ImageFormat::Jpeg,
            );
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(image_size[0]);
            limits.max_image_height = Some(image_size[1]);
            limits.max_alloc = Some(32 * 1024 * 1024);
            reader.limits(limits);
            let image = reader.decode().ok()?.into_rgba8();
            if [image.width(), image.height()] != image_size {
                return None;
            }
            let mut data = image.into_raw();
            for pixel in data.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            data
        }
        _ => return None,
    };
    if bgra.len() != expect {
        return None;
    }
    Some(Picture {
        epoch,
        surface_size,
        image_size,
        bgra,
    })
}

pub(crate) fn receive(
    mut reader: rcremote::net::ConnReader,
    _stream: rcremote::net::ConnWriter,
    wake: impl Fn(Latest),
) {
    let latest = Latest::default();
    while let Ok(frame) = reader.recv() {
        let Some(frame) = frame else { continue };
        if frame.msg_type != MsgType::WindowPicture as u16 || frame.seq == 0 {
            continue;
        }
        let update = match frame.payload.as_slice() {
            [] => Update::Closed,
            [0] => Update::Paused,
            payload => {
                let Some(picture) = decode(payload) else {
                    continue;
                };
                Update::Picture(picture)
            }
        };
        let mut ready = latest.lock().unwrap();
        if ready.len() >= 2 * MAX_EXTRA_WINDOWS && !ready.contains_key(&frame.seq) {
            if let Some(id) = ready.keys().next().copied() {
                ready.remove(&id);
            }
        }
        let notify = ready.is_empty();
        ready.insert(frame.seq, update);
        drop(ready);
        if notify {
            wake(latest.clone());
        }
    }
}
