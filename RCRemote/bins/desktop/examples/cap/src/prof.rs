//! 采集+编码流水线性能剖析（不联网，纯本地测量每一环耗时）

#[path = "../../../src/capture.rs"]
mod capture;

use rcremote::codec;
use std::time::Instant;

fn main() {
    let mut cap = match capture::GdiCapturer::new(0) {
        Ok(c) => c,
        Err(e) => {
            println!("FAIL: {e}");
            return;
        }
    };
    let w = cap.width as usize;
    let h = cap.height as usize;
    let stride = cap.stride;
    println!("采集 {w}x{h} stride={stride}");

    // 制造画面变化：让鼠标持续移动（调用方自己动）
    let mut prev = cap.grab().unwrap().to_vec();
    let mut tile_buf = Vec::new();
    let mut payload = Vec::new();

    let mut t_grab = 0f64;
    let mut t_diff = 0f64;
    let mut t_enc = 0f64;
    let mut t_crc = 0f64;
    let mut ndirty = 0usize;
    let mut total_payload = 0usize;
    let n = 60;

    let t_all = Instant::now();
    for i in 0..n {
        let t0 = Instant::now();
        let data = cap.grab().unwrap().to_vec();
        t_grab += t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let dirty = codec::detect_dirty_tiles(&prev, &data, stride, w, h, codec::TILE);
        t_diff += t1.elapsed().as_secs_f64() * 1000.0;
        ndirty += dirty.len();

        payload.clear();
        let t2 = Instant::now();
        for &(tx, ty, tw, th) in &dirty {
            codec::extract_tile_rgb565(&data, stride, tx, ty, tw, th, &mut tile_buf);
            let comp = codec::compress(&tile_buf, 3);
            let body = if comp.len() + 32 < tile_buf.len() {
                comp
            } else {
                tile_buf.clone()
            };
            payload.extend_from_slice(&body);
        }
        t_enc += t2.elapsed().as_secs_f64() * 1000.0;

        let t3 = Instant::now();
        let _crc = rcremote::util::crc32(&payload);
        t_crc += t3.elapsed().as_secs_f64() * 1000.0;
        total_payload += payload.len();

        prev = data;
        if i % 20 == 0 {
            println!("  iter {i}: dirty tiles={} payload={}B", dirty.len(), payload.len());
        }
    }
    let total = t_all.elapsed().as_secs_f64() * 1000.0;

    println!("\n=== {n} 帧统计 (总耗时 {total:.0}ms, 单帧 {:.1}ms => {:.1}fps) ===", total / n as f64, n as f64 * 1000.0 / total);
    println!("抓屏        : {:>7.1}ms/帧", t_grab / n as f64);
    println!("脏块检测    : {:>7.1}ms/帧", t_diff / n as f64);
    println!("RGB565+压缩 : {:>7.1}ms/帧", t_enc / n as f64);
    println!("CRC32       : {:>7.1}ms/帧", t_crc / n as f64);
    println!("平均脏块数  : {:.1}", ndirty as f64 / n as f64);
    println!("平均负载    : {} B", total_payload / n as usize);
}
