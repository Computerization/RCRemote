use super::{
    flv, h264, process::Process, AccessUnit, Cancellation, MAX_HEIGHT, MAX_PIXELS, MAX_WIDTH,
};
use h264::Format;
use rcremote::avc444::Yuv420;
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const STARTUP_BUDGET: Duration = Duration::from_millis(1200);
const FRAME_BUDGET: Duration = Duration::from_millis(250);

pub(super) fn supports_size([w, h]: [u32; 2], format: Format) -> bool {
    (16..=MAX_WIDTH).contains(&w)
        && (16..=MAX_HEIGHT).contains(&h)
        && w * h <= MAX_PIXELS
        && (format == Format::High444 || (w % 2 == 0 && h % 2 == 0))
}

pub(super) fn size_error([w, h]: [u32; 2]) -> String {
    format!("unsupported full-chroma frame size {w}x{h}")
}

fn check_size(size: [u32; 2], format: Format) -> Result<(), String> {
    if supports_size(size, format) {
        Ok(())
    } else {
        Err(size_error(size))
    }
}

pub(super) fn deadline(cold: bool) -> Instant {
    Instant::now() + if cold { STARTUP_BUDGET } else { FRAME_BUDGET }
}

pub(super) struct StreamEncoder {
    program: PathBuf,
    format: Format,
    size: [u32; 2],
    fps: u32,
    kbps: u32,
    process: Option<Process<AccessUnit>>,
    needs_idr: bool,
}

impl StreamEncoder {
    pub fn new(
        program: &Path,
        format: Format,
        size: [u32; 2],
        fps: u32,
        kbps: u32,
    ) -> Result<Self, String> {
        check_size(size, format)?;
        if !(1..=240).contains(&fps) || !(1..=500_000).contains(&kbps) {
            return Err("full-chroma frame rate or bitrate outside supported range".into());
        }
        Ok(Self {
            program: program.to_owned(),
            format,
            size,
            fps,
            kbps,
            process: None,
            needs_idr: true,
        })
    }

    pub fn active(&self) -> bool {
        self.process.is_some()
    }

    pub fn queue(
        &mut self,
        planes: Vec<Vec<u8>>,
        keyframe: bool,
        cancel: &Cancellation,
    ) -> Result<(), String> {
        cancel.check()?;
        if keyframe || !self.active() {
            self.reset();
            let args = encoder_args(self.format, self.size, self.fps, self.kbps);
            let mut flv = flv::Reader::default();
            self.process = Some(Process::spawn(&self.program, &args, move |reader| {
                flv.picture(reader)
            })?);
        }
        self.process
            .as_ref()
            .ok_or("FFmpeg encoder has stopped")?
            .submit(planes, cancel)
    }

    pub fn finish(
        &mut self,
        deadline: Instant,
        cancel: &Cancellation,
    ) -> Result<AccessUnit, String> {
        let packet = self
            .process
            .as_ref()
            .ok_or("FFmpeg encoder has stopped")?
            .receive(deadline, cancel)?;
        if self.needs_idr && !packet.keyframe {
            return Err("FFmpeg encoder did not start with an IDR picture".into());
        }
        h264::inspect(&packet.data, self.format, self.size, packet.keyframe)?;
        self.needs_idr = false;
        Ok(packet)
    }

    pub fn reset(&mut self) {
        self.process = None;
        self.needs_idr = true;
    }

    pub fn size(&self) -> [u32; 2] {
        self.size
    }
}

pub(super) enum DecodedFrame {
    Bgra(Vec<u8>),
    I420(Yuv420),
}

pub(super) struct StreamDecoder {
    program: PathBuf,
    format: Format,
    size: [u32; 2],
    process: Option<Process<DecodedFrame>>,
    config: Option<(flv::Configuration, u32)>,
    timestamp: u32,
}

impl StreamDecoder {
    pub fn new(program: &Path, format: Format, size: [u32; 2]) -> Result<Self, String> {
        check_size(size, format)?;
        Ok(Self {
            program: program.to_owned(),
            format,
            size,
            process: None,
            config: None,
            timestamp: 0,
        })
    }

    pub fn active(&self) -> bool {
        self.process.is_some()
    }

    pub fn queue(
        &mut self,
        packet: &[u8],
        keyframe: bool,
        cancel: &Cancellation,
    ) -> Result<bool, String> {
        cancel.check()?;
        if !self.active() && !keyframe {
            return Ok(false);
        }
        if packet.len() > flv::MAX_PACKET {
            return Err("H.264 access unit exceeds FFmpeg packet limit".into());
        }
        let picture = h264::inspect(packet, self.format, self.size, keyframe)?;
        let mut buffers = Vec::with_capacity(3);
        if !self.active() {
            let format = self.format;
            let size = self.size;
            self.process = Some(Process::spawn(
                &self.program,
                &decoder_args(format, size),
                move |source| read_frame(source, size, format),
            )?);
            buffers.push(flv::startup());
        }
        if let Some(params) = picture.parameters {
            let config = flv::Configuration::from(params);
            if self.config.as_ref() != Some(&(config.clone(), picture.pps_id)) {
                buffers.push(flv::configuration(&config, self.timestamp));
                self.config = Some((config, picture.pps_id));
            }
        } else if !self
            .config
            .as_ref()
            .is_some_and(|(_, id)| *id == picture.pps_id)
        {
            return Err("H.264 delta references unknown picture parameters".into());
        }
        buffers.push(flv::picture(packet, keyframe, self.timestamp)?);
        self.process
            .as_ref()
            .ok_or("FFmpeg decoder has stopped")?
            .submit(buffers, cancel)?;
        self.timestamp = self
            .timestamp
            .checked_add(17)
            .ok_or("FFmpeg stream clock expired")?;
        Ok(true)
    }

    pub fn finish(&self, deadline: Instant, cancel: &Cancellation) -> Result<DecodedFrame, String> {
        self.process
            .as_ref()
            .ok_or("FFmpeg decoder has stopped")?
            .receive(deadline, cancel)
    }

    pub fn reset(&mut self) {
        self.process = None;
        self.config = None;
        self.timestamp = 0;
    }
}

fn read_frame(
    source: &mut impl Read,
    [w, h]: [u32; 2],
    format: Format,
) -> Result<DecodedFrame, String> {
    let (width, height) = (w as usize, h as usize);
    let pixels = width * height;
    let mut read_plane = |count| {
        let mut plane = vec![0u8; count];
        source
            .read_exact(&mut plane)
            .map_err(|err| format!("reading FFmpeg pixel output: {err}"))?;
        Ok::<_, String>(plane)
    };
    match format {
        Format::High444 => Ok(DecodedFrame::Bgra(read_plane(pixels * 4)?)),
        Format::I420 => Ok(DecodedFrame::I420(Yuv420 {
            width,
            height,
            y: read_plane(pixels)?,
            u: read_plane(pixels / 4)?,
            v: read_plane(pixels / 4)?,
        })),
    }
}

fn encoder_args(format: Format, [w, h]: [u32; 2], fps: u32, kbps: u32) -> Vec<String> {
    let rate = format!("{kbps}k");
    let buffer = format!("{}k", (kbps / 2).max(1));
    let dims = format!("{w}x{h}");
    let gop = (fps * 2).to_string();
    let fps = fps.to_string();
    let (source, target, profile) = match format {
        Format::High444 => ("bgra", "yuv444p", "high444"),
        Format::I420 => ("yuv420p", "+yuv420p", "main"),
    };
    let mut args = vec![
        "-protocol_whitelist",
        "pipe",
        "-f",
        "rawvideo",
        "-pixel_format",
        source,
        "-video_size",
        &dims,
        "-framerate",
        &fps,
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
        "-c:v",
        "libx264",
        "-threads",
        "2",
        "-preset",
        "ultrafast",
        "-tune",
        "zerolatency",
        "-profile:v",
        profile,
        "-pix_fmt",
        target,
        "-color_range",
        "pc",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-g",
        &gop,
        "-bf",
        "0",
        "-b:v",
        &rate,
        "-maxrate",
        &rate,
        "-bufsize",
        &buffer,
        "-x264-params",
        "sliced-threads=1:scenecut=0:repeat-headers=0",
    ];
    if format == Format::High444 {
        args.extend([
            "-vf",
            concat!(
                "scale=out_color_matrix=bt709:in_range=pc:out_range=pc,",
                "setparams=range=full:colorspace=bt709:color_primaries=bt709:color_trc=bt709"
            ),
        ]);
    } else {
        args.extend([
            "-vf",
            "setparams=range=full:colorspace=bt709:color_primaries=bt709:color_trc=bt709",
        ]);
    }
    args.extend([
        "-flush_packets",
        "1",
        "-flvflags",
        "no_metadata+no_duration_filesize",
        "-f",
        "flv",
        "pipe:1",
    ]);
    args.into_iter().map(str::to_owned).collect()
}

fn decoder_args(format: Format, size: [u32; 2]) -> Vec<String> {
    let target = match format {
        Format::High444 => "bgra",
        // FFmpeg releases use either yuv420p or its full-range alias
        // yuvj420p. "+" preserves the decoded plane bytes in both cases.
        Format::I420 => "+",
    };
    // Leave FFmpeg room for decoder alignment while bounding the allocation
    // by the negotiated size. The SPS check separately enforces visible size.
    let [width, height] = size.map(|axis| axis.next_multiple_of(16) + 128);
    let max_pixels = (width * height).to_string();
    [
        "-xerror",
        "-protocol_whitelist",
        "pipe",
        "-threads",
        "1",
        "-flags",
        "low_delay",
        "-fflags",
        "+noparse+nofillin",
        "-err_detect",
        "explode",
        "-max_pixels",
        &max_pixels,
        "-probesize",
        "32",
        "-analyzeduration",
        "1",
        "-fpsprobesize",
        "0",
        "-c:v",
        "h264",
        "-f",
        "flv",
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "rawvideo",
        "-threads",
        "1",
        "-pix_fmt",
        target,
        "-flush_packets",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}
