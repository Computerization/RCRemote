//! 无头联调客户端：验证握手/鉴权/脏块帧/输入注入

use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};
use rcremote::net::Conn;
use rcremote::proto::*;
use rcremote::util;
use std::time::{Duration, Instant};

struct Canvas {
    w: usize,
    h: usize,
    data: Vec<u8>, // BGRA 重建缓冲
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Canvas {
            w,
            h,
            data: vec![0u8; w * h * 4],
        }
    }
    fn resize(&mut self, w: usize, h: usize) {
        if self.w != w || self.h != h {
            self.w = w;
            self.h = h;
            self.data = vec![0u8; w * h * 4];
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut addr = String::new();
    let mut token = String::new();
    let mut want_frames: u32 = 30;
    let mut do_input = false;
    let mut dump = false;
    // v1.1：可下发帧率 / 画质 / 码率，用于压测
    let mut set_fps: u32 = 30;
    let mut set_quality: u32 = 78;
    let mut set_kbps: u32 = 20_000;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--token" | "-t" => {
                i += 1;
                if let Some(v) = args.get(i) { token = v.clone(); }
            }
            "--timeout" => {
                i += 1;
                if let Some(v) = args.get(i) { want_frames = v.parse().unwrap_or(30); }
            }
            "--fps" => {
                i += 1;
                if let Some(v) = args.get(i) { set_fps = v.parse().unwrap_or(30); }
            }
            "--quality" | "-q" => {
                i += 1;
                if let Some(v) = args.get(i) { set_quality = v.parse().unwrap_or(78); }
            }
            "--kbps" | "-b" => {
                i += 1;
                if let Some(v) = args.get(i) { set_kbps = v.parse().unwrap_or(20_000); }
            }
            "--input" => do_input = true,
            "--dump" => dump = true,
            _ if !args[i].starts_with('-') => {
                if addr.is_empty() { addr = args[i].clone(); }
                else if token.is_empty() { token = args[i].clone(); }
                else { want_frames = args[i].parse().unwrap_or(want_frames); }
            }
            _ => {}
        }
        i += 1;
    }
    if addr.is_empty() { addr = "127.0.0.1:9100".into(); }
    if token.is_empty() { token = "TEST-1234-ABCD".into(); }

    println!(
        "[test] 连接 {addr} 期望帧 {want_frames} 输入={do_input} 下发 fps={set_fps} 画质={set_quality} 码率={set_kbps}kbps"
    );

    let endpoints = build_endpoints(&addr);
    println!("[test] 端点: {}", endpoints.iter().map(|e| e.describe()).collect::<Vec<_>>().join(" → "));
    let transport = match rcremote::transport::connect_cascade(&endpoints, Duration::from_secs(8), false, &|m| println!("[test]   {m}")) {
        Ok(t) => t,
        Err(e) => {
            println!("[test] FAIL 连接失败: {e}");
            std::process::exit(1);
        }
    };
    let mut conn = Conn::new(transport).unwrap();

    match rcremote::session::authenticate_client(&mut conn, "rctest", &token, true) {
        Ok(version) => println!("[test] OK 加密鉴权 服务端={version}"),
        Err(e) => {
            eprintln!("[test] FAIL 鉴权失败: {e}");
            std::process::exit(2);
        }
    }

    let mut w = Writer::new();
    w.u32(set_quality).u32(set_fps).u32(set_kbps);
    conn.send(&Frame::new(MsgType::SetQuality, 0, w.finish()))
        .unwrap();

    let start = Instant::now();
    let mut frames = 0u32;
    let mut wire_bytes = 0u64;
    let mut cur: Option<FrameBegin> = None;
    let mut tiles: Vec<TileDesc> = Vec::new();
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut canvas: Option<Canvas> = None;
    let mut input_step = 0u32;
    let mut last_input = Instant::now();
    let mut last_ping = Instant::now();
    let mut first_frame_ms: Option<u128> = None;
    let mut compressed_bytes = 0u64;
    let mut raw_bytes = 0u64;
    let deadline = start + Duration::from_secs(90);

    while frames < want_frames && Instant::now() < deadline {
        if do_input && last_input.elapsed() > Duration::from_millis(8) {
            last_input = Instant::now();
            input_step += 1;
            let (sw, sh) = canvas
                .as_ref()
                .map(|c| (c.w as i32, c.h as i32))
                .unwrap_or((1920, 1080));
            let cx = sw / 2 + ((input_step as f32 * 0.7).sin() * 300.0) as i32;
            let cy = sh / 2 + ((input_step as f32 * 0.7).cos() * 200.0) as i32;
            let mut w = Writer::new();
            w.i32(cx.max(0)).i32(cy.max(0));
            let _ = conn.send(&Frame::new(MsgType::MouseMove, 0, w.finish()));
            if input_step % 12 == 0 {
                let mut w = Writer::new();
                w.u8(0).u8(1);
                let _ = conn.send(&Frame::new(MsgType::MouseButton, 0, w.finish()));
                let mut w = Writer::new();
                w.u8(0).u8(0);
                let _ = conn.send(&Frame::new(MsgType::MouseButton, 0, w.finish()));
            }
        }

        if last_ping.elapsed() > Duration::from_secs(2) {
            last_ping = Instant::now();
            let mut w = Writer::new();
            w.u64(util::now_ms());
            let _ = conn.send(&Frame::new(MsgType::Ping, 0, w.finish()));
        }

        let f = match conn.recv() {
            Ok(Some(f)) => f,
            Ok(None) => continue,
            Err(e) => {
                println!("[test] FAIL 接收错误: {e}");
                std::process::exit(3);
            }
        };
        wire_bytes += f.encoded_len() as u64;
        match MsgType::from_u16(f.msg_type) {
            Some(MsgType::FrameBegin) => {
                let b = FrameBegin::decode(&f.payload).unwrap();
                if canvas.is_none() {
                    canvas = Some(Canvas::new(b.width as usize, b.height as usize));
                }
                if let Some(c) = canvas.as_mut() {
                    c.resize(b.width as usize, b.height as usize);
                }
                tiles = Vec::new();
                chunks = Vec::new();
                cur = Some(b);
            }
            Some(MsgType::TileDesc) => {
                if let Ok(t) = TileDesc::decode(&f.payload) {
                    tiles.push(t);
                }
            }
            Some(MsgType::FrameChunk) => {
                let mut r = Reader::new(&f.payload);
                let _fid = r.u32().unwrap();
                let _idx = r.u16().unwrap();
                chunks.push(r.rest().to_vec());
            }
            Some(MsgType::FrameEnd) => {
                let b = match cur.take() {
                    Some(b) => b,
                    None => continue,
                };
                let mut payload = Vec::new();
                for c in chunks.drain(..) {
                    payload.extend_from_slice(&c);
                }
                if !codec::verify_frame(&payload, b.crc) {
                    println!("[test] FAIL 帧 CRC 不通过 frame={}", b.frame_id);
                    std::process::exit(4);
                }
                let canvas = canvas.as_mut().unwrap();
                if b.mode == FrameMode::Full as u8 {
                    let raw = codec::decompress(&payload, canvas.w * canvas.h * 2).unwrap();
                    if raw.len() != canvas.w * canvas.h * 2 {
                        println!("[test] FAIL 整帧大小异常 {} vs {}", raw.len(), canvas.w * canvas.h * 2);
                        std::process::exit(5);
                    }
                    // RGB565 -> BGRA
                    for i in 0..canvas.w * canvas.h {
                        let v = u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]]);
                        let r5 = ((v >> 11) & 0x1F) as u8;
                        let g6 = ((v >> 5) & 0x3F) as u8;
                        let b5 = (v & 0x1F) as u8;
                        canvas.data[i * 4] = (b5 << 3) | (b5 >> 2);
                        canvas.data[i * 4 + 1] = (g6 << 2) | (g6 >> 4);
                        canvas.data[i * 4 + 2] = (r5 << 3) | (r5 >> 3);
                        canvas.data[i * 4 + 3] = 255;
                    }
                    raw_bytes += raw.len() as u64;
                } else {
                    for t in &tiles {
                        let s = t.off as usize;
                        let e = s + t.len as usize;
                        if e > payload.len() {
                            println!("[test] FAIL 块偏移越界");
                            std::process::exit(6);
                        }
                        let body = &payload[s..e];
                        let expect = t.w as usize * t.h as usize * 2;
                        let raw = match codec::decompress_any(body, expect) {
                            Ok(d) => d,
                            Err(_) => body.to_vec(),
                        };
                        if let Err(err) = codec::blit_tile_rgb565(
                            &mut canvas.data,
                            canvas.w * 4,
                            t.x as usize,
                            t.y as usize,
                            t.w as usize,
                            t.h as usize,
                            &raw,
                        ) {
                            println!("[test] FAIL 贴块失败: {err}");
                            std::process::exit(7);
                        }
                        raw_bytes += raw.len() as u64;
                    }
                }
                compressed_bytes += payload.len() as u64;
                if first_frame_ms.is_none() {
                    first_frame_ms = Some(start.elapsed().as_millis());
                    println!(
                        "[test] 首帧 {}ms: {}x{} mode={} tiles={} 负载={}KB",
                        first_frame_ms.unwrap(),
                        b.width,
                        b.height,
                        if b.mode == 0 { "整帧" } else { "脏块" },
                        tiles.len(),
                        payload.len() / 1024
                    );
                    if dump {
                        save_bmp("frame_dump.bmp", &canvas.data, canvas.w, canvas.h);
                        println!("[test] 已保存 frame_dump.bmp");
                    }
                }
                frames += 1;
            }
            Some(MsgType::ScreenInfo) => {
                let mut r = Reader::new(&f.payload);
                let w = r.u16().unwrap();
                let h = r.u16().unwrap();
                let _f = r.u8().unwrap();
                let _m = r.u16().unwrap();
                let n = r.u8().unwrap_or(0);
                println!("[test] OK ScreenInfo {w}x{h} 显示器={n}");
            }
            Some(MsgType::Ping) => {
                let mut w = Writer::new();
                w.u64(util::now_ms());
                let _ = conn.send(&Frame::new(MsgType::Pong, 0, w.finish()));
            }
            Some(MsgType::Error) => {
                let mut r = Reader::new(&f.payload);
                println!("[test] 服务端错误: {}", r.str().unwrap_or_default());
            }
            _ => {}
        }
    }

    let el = start.elapsed().as_secs_f32();
    if frames == 0 {
        println!("[test] FAIL 未收到任何帧");
        std::process::exit(8);
    }
    println!(
        "[test] PASS {frames} 帧 / {:.1}s = {:.1}fps | 线上 {}KB 压缩后 {}KB 重建 {}KB | 压缩比 {:.1}%",
        el,
        frames as f32 / el,
        wire_bytes / 1024,
        compressed_bytes / 1024,
        raw_bytes / 1024,
        compressed_bytes as f64 * 100.0 / raw_bytes.max(1) as f64
    );

    let mut w = Writer::new();
    w.str("");
    let _ = conn.send(&Frame::new(MsgType::Disconnect, 0, w.finish()));
    std::thread::sleep(Duration::from_millis(150));
    conn.shutdown();
}

fn save_bmp(path: &str, data: &[u8], w: usize, h: usize) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::File::create(path) {
        let stride = w * 4;
        let img = (stride * h) as u32;
        let _ = f.write_all(b"BM");
        let _ = f.write_all(&(54 + img).to_le_bytes());
        let _ = f.write_all(&0u32.to_le_bytes());
        let _ = f.write_all(&54u32.to_le_bytes());
        let _ = f.write_all(&40u32.to_le_bytes());
        let _ = f.write_all(&(w as i32).to_le_bytes());
        let _ = f.write_all(&(-(h as i32)).to_le_bytes());
        let _ = f.write_all(&1u16.to_le_bytes());
        let _ = f.write_all(&32u16.to_le_bytes());
        let _ = f.write_all(&0u32.to_le_bytes());
        let _ = f.write_all(&img.to_le_bytes());
        let _ = f.write_all(&2835i32.to_le_bytes());
        let _ = f.write_all(&2835i32.to_le_bytes());
        let _ = f.write_all(&0u32.to_le_bytes());
        let _ = f.write_all(&0u32.to_le_bytes());
        let _ = f.write_all(&data[..stride * h]);
    }
}

fn build_endpoints(host: &str) -> Vec<rcremote::transport::Endpoint> {
    use rcremote::transport::Endpoint;
    if let Some(rest) = host.strip_prefix("relay://") {
        if let Some((addr, room)) = rest.rsplit_once('/') {
            return vec![Endpoint::Relay { addr: addr.to_string(), room: room.to_string() }];
        }
        return vec![Endpoint::Direct(rest.to_string())];
    }
    if let Some(rest) = host.strip_prefix("auto://") {
        let parts: Vec<&str> = rest.splitn(3, '/').collect();
        if parts.len() == 3 {
            return vec![
                Endpoint::Direct(parts[2].to_string()),
                Endpoint::Relay { addr: parts[0].to_string(), room: parts[1].to_string() },
            ];
        }
        if parts.len() == 2 {
            return vec![Endpoint::Relay { addr: parts[0].to_string(), room: parts[1].to_string() }];
        }
    }
    vec![Endpoint::Direct(host.to_string())]
}