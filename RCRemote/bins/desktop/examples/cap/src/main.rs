//! 采集诊断：抓一帧、保存 BMP、测量各压缩级别耗时与压缩率

#[path = "../../../src/capture.rs"]
mod capture;

use rcremote::codec;
use std::time::Instant;

fn save_bmp(path: &str, data: &[u8], w: i32, h: i32, stride: usize) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    let img_size = (stride * h as usize) as u32;
    let file_size = 54 + img_size;
    // BITMAPFILEHEADER
    f.write_all(b"BM")?;
    f.write_all(&file_size.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&54u32.to_le_bytes())?;
    // BITMAPINFOHEADER
    f.write_all(&40u32.to_le_bytes())?;
    f.write_all(&w.to_le_bytes())?;
    f.write_all(&(-h).to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&img_size.to_le_bytes())?;
    f.write_all(&2835i32.to_le_bytes())?;
    f.write_all(&2835i32.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    // 每行
    for y in 0..h as usize {
        let off = y * stride;
        f.write_all(&data[off..off + stride])?;
    }
    Ok(())
}

fn main() {
    let idx = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    println!("显示器列表:");
    for (i, (n, w, h)) in capture::enumerate_monitors().iter().enumerate() {
        println!("  [{i}] {n} {w}x{h}");
    }

    let mut cap = match capture::GdiCapturer::new(idx) {
        Ok(c) => c,
        Err(e) => {
            println!("FAIL 创建采集器: {e}");
            return;
        }
    };
    println!("采集器: {}x{} stride={}", cap.width, cap.height, cap.stride);

    let t0 = Instant::now();
    let d = cap.grab().unwrap().to_vec();
    println!("首次抓屏耗时: {:?} 大小 {} KB", t0.elapsed(), d.len() / 1024);

    // 连抓 10 次测耗时
    let t = Instant::now();
    for _ in 0..10 {
        cap.grab().unwrap();
    }
    println!("平均抓屏耗时: {:?}", t.elapsed() / 10);

    // 统计像素多样性（判断是否全黑/噪声）
    let mut nonzero = 0usize;
    for i in (0..d.len()).step_by(4) {
        if d[i] != 0 || d[i + 1] != 0 || d[i + 2] != 0 {
            nonzero += 1;
        }
    }
    let total = d.len() / 4;
    println!(
        "非黑像素占比: {:.1}%  ({nonzero}/{total})",
        nonzero as f64 * 100.0 / total as f64
    );

    let _ = save_bmp("work_capture.bmp", &d, cap.width, cap.height, cap.stride);
    println!("已保存 work_capture.bmp");

    for lvl in [1u32, 3, 6, 9] {
        let t = Instant::now();
        let c = codec::compress(&d, lvl);
        let el = t.elapsed();
        println!(
            "zlib level {lvl}: {:.1} KB ({:.1}%) 耗时 {:?}",
            c.len() as f64 / 1024.0,
            c.len() as f64 * 100.0 / d.len() as f64,
            el
        );
    }

    // 第二帧与第一帧差异
    std::thread::sleep(std::time::Duration::from_millis(500));
    let d2 = cap.grab().unwrap().to_vec();
    let changed = d.iter().zip(d2.iter()).filter(|(a, b)| a != b).count();
    println!(
        "两帧差异字节数: {} ({:.2}%)",
        changed,
        changed as f64 * 100.0 / d.len() as f64
    );
    if let Some((x, y, w, h)) = codec::diff_rect(&d, &d2, cap.width as usize, cap.height as usize, 4) {
        println!("变化矩形: x={x} y={y} w={w} h={h}");
    } else {
        println!("变化矩形: 无变化");
    }
}
