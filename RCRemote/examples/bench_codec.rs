//! 编码路径性能剖析（bench）
//!
//! 目的：回答「4K/60fps 到底卡在哪一步」。
//! 远程控制的单帧成本由四段构成，任何一段超预算都会掉帧：
//!   1. 脏块检测（逐像素比较整屏）
//!   2. RGB565 转换（逐像素位运算）
//!   3. zlib 压缩（受数据量和级别影响）
//!   4. 发送（受网络影响，不在本 bench 范围）
//!
//! 运行：cargo run --release -p rcremote --example bench_codec
//! 或直接 cargo test --release -p rcremote 的一部分。

use std::time::Instant;

fn make_frame(w: usize, h: usize, seed: u32) -> Vec<u8> {
    // 造一张接近真实桌面的图：大片纯色 + 局部文字纹理 + 少量随机噪声。
    // 全随机噪声会让 zlib 完全失效，测不出真实压缩率。
    let mut v = vec![0u8; w * h * 4];
    let mut x = seed | 1;
    for y in 0..h {
        for px in 0..w {
            let i = (y * w + px) * 4;
            // 背景渐变
            let base = ((px * 7 + y * 3) % 64) as u8;
            let (b, g, r) = (base, base.wrapping_add(12), base.wrapping_add(24));
            // 中部模拟文字区域：高频黑白
            let in_text = y > h / 4 && y < h * 3 / 4 && px > w / 8 && px < w * 7 / 8;
            let (b, g, r) = if in_text && (px / 3 + y / 2) % 5 == 0 {
                (250, 250, 250)
            } else {
                (b, g, r)
            };
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let n = (x & 0x0F) as u8;
            v[i] = b.wrapping_add(n);
            v[i + 1] = g;
            v[i + 2] = r;
            v[i + 3] = 255;
        }
    }
    v
}

fn bench(label: &str, w: usize, h: usize) {
    let a = make_frame(w, h, 12345);
    let mut b = make_frame(w, h, 12345);
    // 修改屏幕上的一条横带，模拟滚动时的局部更新。
    let dirty_rows = h / 8;
    for y in h / 3..h / 3 + dirty_rows {
        for px in 0..w {
            let i = (y * w + px) * 4;
            b[i] = b[i].wrapping_add(40);
        }
    }
    let px = w * h;
    let stride = w * 4;

    println!("\n=== {label} ({w}x{h}, {:.1} Mpx) ===", px as f32 / 1e6);

    // 1) 脏块检测
    let t = Instant::now();
    let mut tiles = Vec::new();
    for _ in 0..10 {
        tiles = rcremote::codec::detect_dirty_tiles(
            std::hint::black_box(&a), &b, stride, w, h, rcremote::codec::TILE,
        );
    }
    let d = t.elapsed().as_secs_f64() / 10.0;
    println!(
        "  脏块检测   {:>8.2} ms  ({} 块, 上限 {:>6.0} fps)",
        d * 1000.0,
        tiles.len(),
        1.0 / d
    );

    let bounds = [[0, (h / 3) as i32, w as i32, (h / 3 + dirty_rows) as i32]];
    let t = Instant::now();
    let mut bounded = Vec::new();
    for _ in 0..10 {
        bounded = rcremote::codec::detect_dirty_tiles_in_regions(
            std::hint::black_box(&a), &b, stride, w, h, rcremote::codec::TILE, &bounds,
        );
    }
    let bounded = std::hint::black_box(bounded);
    let bounded_ms = t.elapsed().as_secs_f64() * 100.0;
    assert_eq!(bounded, tiles);
    println!("  局部脏块检测 {bounded_ms:>6.2} ms  ({} 块)", bounded.len());

    // 2) 整帧 RGB565
    let t = Instant::now();
    let mut rgb = Vec::new();
    for _ in 0..10 {
        rcremote::codec::bgra_to_rgb565(&a, px, &mut rgb);
    }
    let d = t.elapsed().as_secs_f64() / 10.0;
    println!(
        "  整帧转565  {:>8.2} ms  ({} KB, 上限 {:>6.0} fps)",
        d * 1000.0,
        rgb.len() / 1024,
        1.0 / d
    );

    // 3) 整帧 zlib（不同级别）
    let t = Instant::now();
    let mut old_len = 0;
    for _ in 0..3 {
        old_len = rcremote::codec::compress(&rgb, 1).len();
    }
    println!(
        "  旧版整帧zlib1 {:>6.2} ms  ({} KiB)",
        t.elapsed().as_secs_f64() * 1000.0 / 3.0,
        old_len / 1024
    );
    for level in [1u32, 2, 3, 6] {
        let t = Instant::now();
        let mut out_len = 0;
        for _ in 0..3 {
            let c = rcremote::codec::compress_frame(&rgb, level);
            out_len = c.len();
        }
        let d = t.elapsed().as_secs_f64() / 3.0;
        println!(
            "  整帧zlib{level}  {:>8.2} ms  ({} KB → {} KB, 上限 {:>6.0} fps)",
            d * 1000.0,
            rgb.len() / 1024,
            out_len / 1024,
            1.0 / d
        );
    }

    // 4) 脏块编码（真实路径：RLE 快压缩）
    let mut tile_buf = Vec::new();
    let t = Instant::now();
    let mut body_total = 0usize;
    for _ in 0..10 {
        body_total = 0;
        for &(tx, ty, tw, th) in &tiles {
            rcremote::codec::extract_tile_rgb565(&a, stride, tx, ty, tw, th, &mut tile_buf);
            let c = rcremote::codec::compress_fast(&tile_buf);
            body_total += c.len();
        }
    }
    let d = t.elapsed().as_secs_f64() / 10.0;
    println!(
        "  脏块RLE    {:>8.2} ms  ({} 块 → {} KB, 上限 {:>6.0} fps)",
        d * 1000.0,
        tiles.len(),
        body_total / 1024,
        1.0 / d
    );

    // 4b) 同样的块走 zlib，用于对比（这是优化前的路径）
    let level = rcremote::codec::adaptive_level(6, px);
    let t = Instant::now();
    let mut zlib_total = 0usize;
    for _ in 0..3 {
        zlib_total = 0;
        for &(tx, ty, tw, th) in &tiles {
            rcremote::codec::extract_tile_rgb565(&a, stride, tx, ty, tw, th, &mut tile_buf);
            let c = rcremote::codec::compress(&tile_buf, level);
            zlib_total += c.len().min(tile_buf.len());
        }
    }
    let dz = t.elapsed().as_secs_f64() / 3.0;
    println!(
        "  脏块zlib{level}  {:>8.2} ms  ({} 块 → {} KB, 上限 {:>6.0} fps)  ← 优化前",
        dz * 1000.0,
        tiles.len(),
        zlib_total / 1024,
        1.0 / dz
    );
    if dz > 0.0 && d > 0.0 {
        println!(
            "  → RLE 快 {:.1} 倍，体积是 zlib 的 {:.2} 倍",
            dz / d,
            body_total as f64 / zlib_total.max(1) as f64
        );
    }

    // 5) 收端合成
    let mut asm = rcremote::assembler::FrameAssembler::new();
    let begin = rcremote::codec::FrameBegin {
        frame_id: 1,
        width: w as u16,
        height: h as u16,
        stride: stride as u32,
        fmt: rcremote::codec::FMT_RGB565,
        chunks: 1,
        comp: 1,
        crc: 0,
        monitor: 0,
        ts_ms: 0,
        mode: 0,
        tile: rcremote::codec::TILE as u16,
        tile_count: 0,
    };
    let t = Instant::now();
    for i in 0..10 {
        let mut bg = begin.clone();
        bg.frame_id = i + 1;
        let _ = asm.assemble(&bg, &[], &rgb).unwrap();
    }
    let d = t.elapsed().as_secs_f64() / 10.0;
    println!(
        "  收端合成   {:>8.2} ms  (含零拷贝交帧, 上限 {:>6.0} fps)",
        d * 1000.0,
        1.0 / d
    );
    println!(
        "  合成器统计 inplace={} copy={}",
        asm.stat_inplace, asm.stat_copy
    );
}

fn main() {
    println!("RCRemote 编码路径剖析");
    bench("1080p", 1920, 1080);
    bench("1440p", 2560, 1440);
    bench("4K", 3840, 2160);
    println!("\n注：上限 = 1/耗时，是单段独占 CPU 时的理论帧率。");
    println!("    实际帧率是所有段串行相加的结果。");
}
