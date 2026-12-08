//! 4K / 高帧率端到端验证（合成数据）
//!
//! 本机只有 1080p 屏，无法真机跑 4K。但 4K 的三条风险都能用合成数据验证：
//!   1. FrameBegin 的 width/height 是 u16，3840x2160 能不能正确编解码
//!   2. 整帧 16.6MB 的 zlib 编解码链路是否完整、CRC 是否对得上
//!   3. 脏块 RLE 在 4K 尺寸下的偏移/长度是否越界
//!
//! 另外验证零拷贝交帧：多帧连续合成时，`stat_inplace` 应该远大于 `stat_copy`。

use rcremote::assembler::FrameAssembler;
use rcremote::codec::{self, FrameBegin, FrameMode, TileDesc};

fn make_4k_pattern(w: usize, h: usize) -> Vec<u8> {
    let mut v = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            // 桌面感：上半浅色、下半深色、中间一条横幅 + 网格线
            let band = if y < h / 3 {
                200u8
            } else if y < h * 2 / 3 {
                90
            } else {
                40
            };
            let grid = if x % 240 == 0 || y % 180 == 0 { 60 } else { 0 };
            v[i] = band.wrapping_sub(grid).wrapping_add((x % 17) as u8);
            v[i + 1] = band;
            v[i + 2] = band.wrapping_add(20);
            v[i + 3] = 255;
        }
    }
    v
}

fn main() {
    let failures = std::sync::atomic::AtomicU32::new(0);
    let mut pass = 0u32;

    macro_rules! check {
        ($cond:expr, $($msg:tt)*) => {
            if $cond {
                pass += 1;
            } else {
                println!("  ✗ FAIL: {}", format!($($msg)*));
                failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        };
    }

    for (w, h, name) in [
        (3840usize, 2160usize, "4K UHD"),
        (2560, 1440, "1440p"),
        (1920, 1080, "1080p"),
    ] {
        println!("\n=== {name} ({w}x{h}) ===");
        let frame = make_4k_pattern(w, h);
        let stride = w * 4;
        let px = w * h;

        // ---- 1. FrameBegin 编解码 ----
        let fb = FrameBegin {
            frame_id: 42,
            width: w as u16,
            height: h as u16,
            stride: stride as u32,
            fmt: codec::FMT_RGB565,
            chunks: 1,
            comp: 1,
            crc: 0xDEADBEEF,
            monitor: 1,
            ts_ms: 123456789,
            mode: FrameMode::Full as u8,
            tile: codec::TILE as u16,
            tile_count: 0,
        };
        let enc = fb.encode();
        let dec = FrameBegin::decode(&enc).expect("FrameBegin 解码失败");
        check!(
            dec.width == w as u16 && dec.height == h as u16,
            "分辨率往返失败: {}x{}",
            dec.width,
            dec.height
        );
        check!(dec.stride == stride as u32, "stride 往返失败");
        check!(dec.ts_ms == 123456789, "时间戳往返失败");

        // ---- 2. 整帧 RGB565 + zlib + 解压 + CRC ----
        let mut rgb = Vec::new();
        codec::bgra_to_rgb565(&frame, px, &mut rgb);
        check!(rgb.len() == px * 2, "RGB565 长度错: {}", rgb.len());

        let lv = codec::adaptive_level(6, px);
        let comp = codec::compress(&rgb, lv);
        let crc_tx = rcremote::util::crc32(&comp);
        check!(
            codec::verify_frame(&comp, crc_tx),
            "CRC 自校验失败（4K 整帧）"
        );

        let raw = codec::decompress_any(&comp, px * 2).expect("整帧解压失败");
        check!(raw.len() == px * 2, "解压长度错: {}", raw.len());

        // 抽样比对像素，确认转换没有错位
        let mut sample_ok = true;
        for &i in &[0usize, px / 3, px / 2, px - 1] {
            let v_src = ((frame[i * 4 + 2] as u16 & 0xF8) << 8)
                | ((frame[i * 4 + 1] as u16 & 0xFC) << 3)
                | (frame[i * 4] as u16 >> 3);
            let v_dst = u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]]);
            if v_src != v_dst {
                sample_ok = false;
                println!(
                    "    像素 {i}: 源 {:04X} vs 还原 {:04X}",
                    v_src, v_dst
                );
            }
        }
        check!(sample_ok, "整帧像素抽样不一致");

        println!(
            "  整帧: {}KB → {}KB (zlib{lv}), 压缩比 {:.1}%",
            rgb.len() / 1024,
            comp.len() / 1024,
            comp.len() as f64 * 100.0 / rgb.len() as f64
        );

        // ---- 3. 脏块 RLE 往返 ----
        let dirty = vec![
            (0usize, 0usize, 64usize, 64usize),
            (w / 2, h / 2, 64, 64),
            (w - 64, h - 64, 64, 64),
            (w / 3, h / 4, 40, 40),
        ];
        let mut tile_buf = Vec::new();
        let mut all_ok = true;
        for &(tx, ty, tw, th) in &dirty {
            codec::extract_tile_rgb565(&frame, stride, tx, ty, tw, th, &mut tile_buf);
            let expect = tw * th * 2;
            if tile_buf.len() != expect {
                all_ok = false;
                println!("    块 {:?} 提取长度错", (tx, ty, tw, th));
                continue;
            }
            let body = codec::compress_fast(&tile_buf);
            let back = codec::decompress_any(&body, expect).expect("块解压失败");
            if back.len() != expect {
                all_ok = false;
                println!("    块 {:?} 解压长度错", (tx, ty, tw, th));
                continue;
            }
            if back != tile_buf {
                all_ok = false;
                println!("    块 {:?} RLE 往返内容不一致", (tx, ty, tw, th));
            }
        }
        check!(all_ok, "脏块 RLE 往返失败");

        // ---- 4. 合成器 + 零拷贝 ----
        let mut asm = FrameAssembler::new();
        let mut ok_frames = 0;
        for fid in 1..=8u32 {
            let mut b = fb.clone();
            b.frame_id = fid;
            match asm.assemble(&b, &[], &comp) {
                Ok(Some(_arc)) => ok_frames += 1,
                Ok(None) => {}
                Err(e) => println!("    合成失败: {e}"),
            }
        }
        check!(ok_frames == 8, "整帧合成 {} / 8", ok_frames);
        check!(
            asm.width == w && asm.height == h,
            "合成器分辨率 {}x{}",
            asm.width,
            asm.height
        );
        // 前一帧 Arc 在循环里立刻被丢弃，所以后续帧应能原地复用
        println!(
            "  零拷贝: inplace={} copy={} replace={}",
            asm.stat_inplace, asm.stat_copy, asm.stat_replace
        );
        check!(
            asm.stat_inplace >= 6,
            "零拷贝复用不足: inplace={} copy={}",
            asm.stat_inplace,
            asm.stat_copy
        );

        // ---- 5. 脏块增量合成（验证 4K 下的偏移寻址）----
        // 注意：新开一个合成器，帧号必须紧接着关键帧（1 → 2），
        // 否则会被丢帧检测判为乱序并拒绝 —— 这是协议的正确行为。
        let mut asm2 = FrameAssembler::new();
        let mut b1 = fb.clone();
        b1.frame_id = 1;
        let _ = asm2.assemble(&b1, &[], &comp).unwrap();
        let mut payload = Vec::new();
        let mut descs = Vec::new();
        for &(tx, ty, tw, th) in &dirty {
            codec::extract_tile_rgb565(&frame, stride, tx, ty, tw, th, &mut tile_buf);
            let body = codec::compress_fast(&tile_buf);
            let off = payload.len() as u32;
            payload.extend_from_slice(&body);
            descs.push(TileDesc {
                x: tx as u16,
                y: ty as u16,
                w: tw as u16,
                h: th as u16,
                off,
                len: body.len() as u32,
            });
        }
        let mut b2 = fb.clone();
        b2.frame_id = 2;
        b2.mode = FrameMode::Tiles as u8;
        b2.tile_count = descs.len() as u16;
        let r = asm2.assemble(&b2, &descs, &payload);
        check!(matches!(r, Ok(Some(_))), "4K 脏块增量合成失败");

        // 5b. 增量合成后画布内容应与「源帧经 RGB565 量化后」一致
        //
        // 注意不能直接和原始 BGRA 比：传输链路是 BGRA → RGB565（5/6/5 位）→ BGRA，
        // 属于有损量化，颜色必然有 ±8 级别的偏差。这里比较的是
        // 「量化后的期望值」与「实际画布」，才能真正验证寻址没错位。
        {
            let mut b3 = fb.clone();
            b3.frame_id = 3;
            b3.mode = FrameMode::Tiles as u8;
            b3.tile_count = descs.len() as u16;
            if let Ok(Some(_)) = asm2.assemble(&b3, &descs, &payload) {
                let canvas = asm2.canvas();
                let mut same = true;
                let mut checked = 0;
                for &(tx, ty, tw, th) in &dirty {
                    for row in 0..th {
                        for col in 0..tw {
                            let sx = (ty + row) * stride + (tx + col) * 4;
                            let dx = (ty + row) * (w * 4) + (tx + col) * 4;
                            // 按 RGB565 量化再展开，作为期望值
                            let b5 = (frame[sx] as u16) >> 3;
                            let g6 = (frame[sx + 1] as u16) >> 2;
                            let r5 = (frame[sx + 2] as u16) >> 3;
                            let eb = ((b5 << 3) | (b5 >> 2)) as u8;
                            let eg = ((g6 << 2) | (g6 >> 4)) as u8;
                            let er = ((r5 << 3) | (r5 >> 2)) as u8;
                            if canvas[dx] != eb || canvas[dx + 1] != eg || canvas[dx + 2] != er {
                                if same {
                                    println!(
                                        "    画布不符 @({},{}) 实测 {:02X}{:02X}{:02X} 期望 {:02X}{:02X}{:02X}",
                                        tx + col, ty + row,
                                        canvas[dx], canvas[dx + 1], canvas[dx + 2],
                                        eb, eg, er
                                    );
                                }
                                same = false;
                            }
                            checked += 1;
                        }
                    }
                }
                println!("  增量合成: 比对了 {checked} 个像素");
                check!(same, "增量合成后画布内容与量化期望不一致");
            }
        }
    }

    println!("\n==============================================");
    if failures.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        println!("全部通过（{pass} 项检查）");
    } else {
        println!(
            "失败 {} 项（通过 {pass} 项）",
            failures.load(std::sync::atomic::Ordering::Relaxed)
        );
        std::process::exit(1);
    }
}
