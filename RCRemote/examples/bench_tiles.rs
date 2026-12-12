//! Reproducible mixed-content tile workload. Run in release mode, without other builds.
use rcremote::codec::{compress_desktop_tiles, FMT_BGRA, FMT_RGB565};
use std::{hint::black_box, time::Instant};

fn main() {
    const SIDE: usize = 64;
    const COLS: usize = 16;
    const ROWS: usize = 9;
    let stride = SIDE * COLS * 4;
    let mut frame = vec![0x88; stride * SIDE * ROWS];
    let mut seed = 17u32;
    for (i, pixel) in frame.chunks_exact_mut(4).enumerate() {
        if (i / SIDE % COLS + i / (SIDE * SIDE * COLS)) % 5 == 0 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            pixel[..3].copy_from_slice(&seed.to_le_bytes()[..3]);
        }
        pixel[3] = 255;
    }
    let tiles: Vec<_> = (0..COLS * ROWS - 1)
        .map(|i| (i % COLS * SIDE, i / COLS * SIDE, SIDE, SIDE))
        .collect();
    for format in [FMT_RGB565, FMT_BGRA] {
        for level in [0, 1] {
            let encode = |workers| {
                compress_desktop_tiles(black_box(&frame), stride, &tiles, format, workers, level)
            };
            let expected = encode(1);
            let mut times = Vec::with_capacity(101);
            for i in 0..111 {
                let start = Instant::now();
                let output = encode(4);
                let elapsed = start.elapsed();
                assert_eq!(output, expected);
                if i >= 10 {
                    times.push(elapsed.as_micros());
                }
            }
            times.sort_unstable();
            let bytes: usize = expected.iter().map(Vec::len).sum();
            println!("format={format} level={level} bytes={bytes} p50_us={} p95_us={}", times[50], times[95]);
        }
    }
}
