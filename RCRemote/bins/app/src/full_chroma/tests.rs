use super::*;
use std::time::{Duration, Instant};

#[test]
fn size_capability_matches_both_codec_constructors() {
    let native = VIDEO_CODEC_H264_444;
    let paired = VIDEO_CODEC_AVC444;
    let cases = [
        ([15, 64], false, false),
        ([97, 65], true, true),
        ([4096, 2304], true, true),
        ([5120, 1440], true, true),
        ([5120, 1843], true, false), // The even component height exceeds the pixel budget.
        ([4097, 2303], true, false), // Both padded component axes grow.
        ([8192, 1152], true, true),
        ([8192, 1153], false, false),
        ([8193, 16], false, false),
        ([16, 4097], false, false),
        ([u32::MAX, u32::MAX], false, false),
    ];
    let program = Path::new("unused");
    for (size, native_ok, paired_ok) in cases {
        for (id, expected) in [(native, native_ok), (paired, paired_ok)] {
            assert_eq!(supports_size(id, size), expected, "{id}: {size:?}");
            assert_eq!(Encoder::open(program, id, size, 30, 8000).is_ok(), expected);
            assert_eq!(Decoder::open(program, id, size).is_ok(), expected);
        }
    }
    assert!(!supports_size(255, [1920, 1080]));
}

#[test]
fn limits_and_missing_keyframe() {
    assert!(Encoder::open(Path::new("unused"), VIDEO_CODEC_H264_444, [0, 64], 30, 800).is_err());
    assert!(Encoder::open(
        Path::new("unused"),
        VIDEO_CODEC_AVC444,
        [4096, 4096],
        30,
        800
    )
    .is_err());
    assert!(Encoder::open(Path::new("unused"), VIDEO_CODEC_H264_444, [64, 64], 0, 800).is_err());
    for codec in [VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444] {
        let mut decoder = Decoder::open(Path::new("unused"), codec, [64, 64]).unwrap();
        assert!(decoder.decode(&[1, 2, 3], false).unwrap().is_none());
        assert!(decoder.decode(&[1, 2, 3], true).is_err());
        let mut encoder = Encoder::open(Path::new("unused"), codec, [64, 64], 30, 800).unwrap();
        encoder.cancellation().cancel();
        assert_eq!(
            encoder.encode(&[], true).unwrap_err(),
            "full-chroma codec cancelled"
        );
        decoder.cancellation().cancel();
        assert!(decoder.decode(&[], true).unwrap_err().contains("cancelled"));
    }
}

#[test]
#[ignore = "requires an external FFmpeg with libx264"]
fn ffmpeg_roundtrip() {
    let ffmpeg = find_ffmpeg().unwrap();
    assert!(wait_detection(Duration::from_secs(5)));
    for codec in [VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444] {
        assert!(encode_available(codec), "{:?}", unavailable_reason(codec));
        assert!(decode_available(codec));
        // Exercise both H.264 cropping and the AVC444v2 padded component sizes.
        let size = [97, 65];
        let mut pixels = vec![0u8; (size[0] * size[1] * 4) as usize];
        for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
            let x = index % size[0] as usize;
            let color = if x < 48 {
                [210, 140, 45, 255]
            } else {
                [32, 140, 213, 255]
            };
            pixel.copy_from_slice(&color);
        }
        let mut encoder = Encoder::new(codec, size, 60, 10_000).unwrap();
        let mut decoder = Decoder::new(codec, size).unwrap();
        for keyframe in [true, false, false, true, false] {
            let unit = encoder.encode(&pixels, keyframe).unwrap();
            assert_eq!(unit.keyframe, keyframe);
            let frame = decoder.decode(&unit.data, unit.keyframe).unwrap().unwrap();
            assert_eq!(frame.len(), pixels.len());
            for (offset, source) in [(8, &pixels[8..12]), (56 * 4, &pixels[56 * 4..56 * 4 + 4])] {
                assert!(source
                    .iter()
                    .zip(&frame[offset..offset + 4])
                    .all(|(a, b)| a.abs_diff(*b) <= 12));
            }
        }
    }

    let mut enc = ComponentEncoder::new([64, 48], 30, 4000).unwrap();
    let mut dec = ComponentDecoder::new([64, 48]).unwrap();
    let original = Yuv420 {
        width: 64,
        height: 48,
        y: [vec![0; 1536], vec![255; 1536]].concat(),
        u: vec![0; 768],
        v: vec![255; 768],
    };
    let packet = enc.encode(original.clone(), true).unwrap();
    let frame = dec.decode(&packet.data, true).unwrap().unwrap();
    for (expected, actual) in [
        (&original.y, &frame.y),
        (&original.u, &frame.u),
        (&original.v, &frame.v),
    ] {
        assert!(expected
            .iter()
            .zip(actual)
            .all(|(a, b)| a.abs_diff(*b) <= 3));
    }
    let mut native = Decoder::open(&ffmpeg, VIDEO_CODEC_H264_444, [64, 48]).unwrap();
    assert!(native
        .decode(&packet.data, true)
        .unwrap_err()
        .contains("profile"));

    let args = vec![
        "-f".to_owned(),
        "rawvideo".to_owned(),
        "-video_size".to_owned(),
        "64x48".to_owned(),
        "-i".to_owned(),
        "pipe:0".to_owned(),
        "-f".to_owned(),
        "null".to_owned(),
        "-".to_owned(),
    ];
    let process = process::Process::spawn(&ffmpeg, &args, |_source| -> Result<(), String> {
        thread::sleep(Duration::from_millis(75));
        Err("test output".into())
    })
    .unwrap();
    let cancel = Cancellation::default();
    let signal = cancel.clone();
    let worker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        signal.cancel();
    });
    let start = Instant::now();
    assert_eq!(
        process
            .receive(start + Duration::from_secs(1), &cancel)
            .unwrap_err(),
        "full-chroma codec cancelled"
    );
    assert!(start.elapsed() < Duration::from_millis(300));
    drop(process);
    worker.join().unwrap();
}

#[test]
#[ignore = "requires an external FFmpeg with libx264"]
fn ffmpeg_roundtrip_at_maximum_width() {
    assert!(wait_detection(Duration::from_secs(5)));
    let size = [8192, 1152];
    let [width, height] = size.map(|n| n as usize);
    let left = [210u8, 140, 45, 255];
    let right = [35u8, 140, 215, 255];
    let row = [left.repeat(width / 2), right.repeat(width / 2)].concat();
    let pixels = row.repeat(height);
    for codec in [VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444] {
        let mut encoder = Encoder::new(codec, size, 30, 16_000).unwrap();
        let mut decoder = Decoder::new(codec, size).unwrap();
        let unit = encoder.encode(&pixels, true).unwrap();
        assert!(unit.keyframe);
        let frame = decoder.decode(&unit.data, true).unwrap().unwrap();
        assert_eq!(frame.len(), pixels.len());
        for (x, color) in [(width / 4, left), (width * 3 / 4, right)] {
            let offset = (height / 2 * width + x) * 4;
            assert!(color
                .iter()
                .zip(&frame[offset..offset + 4])
                .all(|(a, b)| a.abs_diff(*b) <= 12));
        }
    }
}
