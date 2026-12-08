//! 帧合成器：接收端把脏块/整帧重组为一张 BGRA 画布
//!
//! 关键修复：
//! * 关键帧整帧与增量块共用同一画布，避免分辨率切换后错位
//! * 块跳跃（丢帧）时自动请求关键帧，而不是画出残缺画面
//!
//! ## 4K/60fps 关键优化：零拷贝交帧
//!
//! 旧实现每帧 `canvas().to_vec()` 复制整张画布：
//!   1080p = 8MB/帧，30fps ≈ 240MB/s
//!   4K    = 33MB/帧，60fps ≈ **2GB/s 纯拷贝**，还要叠加每帧一次
//!   33MB 的 malloc/free（超过 32MB 会走 mmap，每次都是缺页+清零）
//!
//! 更糟的是脏块模式**需要上一帧内容作为基线**，所以画布既不能直接送出去、
//! 也不能送出去之后再改 —— 朴素的写法只能在"送"和"留"之间二选一。
//!
//! 这里的解法是让画布本身用 `Arc<Vec<u8>>` 持有：
//!   * 送帧时 `Arc::clone` —— 只加引用计数，零数据拷贝
//!   * 下一帧通过 `Arc::get_mut` 尝试独占画布：
//!       - 独占时，直接写入原缓冲，无需复制上一帧来初始化画布
//!       - 共享时，脏块复制上一帧作为基线；整帧直接使用新缓冲
//!   * 稳态 60fps 下 UI 的绘制远快于帧间隔，绝大多数帧都能走原地路径
//!
//! 于是「脏块基线」和「零拷贝送帧」这两个原本互斥的需求同时满足。

use crate::codec::{self, FrameBegin, FrameMode, TileDesc};
use std::borrow::Cow;
use std::sync::Arc;

pub const MAX_FRAME_PIXELS: usize = 7680 * 4320;
pub const MAX_FRAME_BYTES: usize = 72 * 1024 * 1024;

pub struct FrameAssembler {
    pub width: usize,
    pub height: usize,
    /// 当前画面。用 Arc 持有以便零拷贝送出
    canvas: Option<Arc<Vec<u8>>>,
    format: Option<u8>,
    /// 上一次成功合成的帧号，用于检测丢帧
    pub last_frame_id: Option<u32>,
    pub need_keyframe: bool,
    pub lost_frames: u64,
    /// 统计：原地 blit 次数 / 因共享而复制次数（便于定位性能问题）
    pub stat_inplace: u64,
    pub stat_copy: u64,
}

impl FrameAssembler {
    pub fn new() -> Self {
        FrameAssembler {
            width: 0,
            height: 0,
            canvas: None,
            format: None,
            last_frame_id: None,
            need_keyframe: true,
            lost_frames: 0,
            stat_inplace: 0,
            stat_copy: 0,
        }
    }

    pub fn canvas(&self) -> &[u8] {
        self.canvas.as_ref().map(|c| c.as_slice()).unwrap_or(&[])
    }

    pub fn stride(&self) -> usize {
        self.width * 4
    }

    fn reuse_full_canvas(&mut self, len: usize) -> Option<&mut [u8]> {
        let canvas = self.canvas.as_mut().filter(|canvas| canvas.len() == len)?;
        let pixels = Arc::get_mut(canvas)?;
        self.stat_inplace += 1;
        Some(pixels)
    }

    fn tile_canvas_mut(&mut self) -> &mut [u8] {
        let canvas = self.canvas.as_mut().expect("脏块必须有基线");
        if Arc::get_mut(canvas).is_some() {
            self.stat_inplace += 1;
        } else {
            *canvas = Arc::new(canvas.as_ref().clone());
            self.stat_copy += 1;
        }
        Arc::get_mut(canvas).unwrap()
    }

    /// 合成一帧
    ///
    /// * `Ok(Some(arc))` —— 画布已更新，`arc` 与内部画布共享数据（零拷贝）
    /// * `Ok(None)` —— 需要关键帧（丢帧 / 首帧）
    pub fn assemble(
        &mut self,
        begin: &FrameBegin,
        tiles: &[TileDesc],
        payload: &[u8],
    ) -> Result<Option<Arc<Vec<u8>>>, String> {
        let w = begin.width as usize;
        let h = begin.height as usize;
        if w == 0 || h == 0 {
            return Err("非法分辨率".into());
        }
        if w > 16384 || h > 16384 || w * h > MAX_FRAME_PIXELS {
            return Err(format!("分辨率超限 {w}x{h}"));
        }
        if !matches!(begin.fmt, codec::FMT_RGB565 | codec::FMT_BGRA) || !matches!(begin.mode, 0 | 1)
        {
            return Err("不支持的帧格式".into());
        }
        if begin.mode == FrameMode::Tiles as u8 {
            if (self.width, self.height) != (w, h) || self.format != Some(begin.fmt) {
                self.need_keyframe = true;
                return Ok(None);
            }
            let Some(prev) = self.last_frame_id else {
                self.need_keyframe = true;
                return Ok(None);
            };
            if begin.frame_id != prev.wrapping_add(1) {
                self.lost_frames += 1;
                self.need_keyframe = true;
                return Ok(None);
            }
            if self.need_keyframe {
                return Ok(None);
            }
        }
        self.need_keyframe = true;
        let bytes_per_pixel = if begin.fmt == codec::FMT_BGRA { 4 } else { 2 };

        if begin.mode == FrameMode::Full as u8 {
            let expect = w * h * bytes_per_pixel;
            let raw = if payload.len() == expect {
                Cow::Borrowed(payload)
            } else {
                Cow::Owned(codec::decompress(payload, expect)?)
            };
            if raw.len() != expect {
                return Err(format!("整帧尺寸不符 {} != {}", raw.len(), expect));
            }
            if begin.fmt == codec::FMT_BGRA {
                match raw {
                    Cow::Borrowed(pixels) => {
                        if let Some(canvas) = self.reuse_full_canvas(pixels.len()) {
                            canvas.copy_from_slice(pixels);
                        } else {
                            self.canvas = Some(Arc::new(pixels.to_vec()));
                        }
                    }
                    Cow::Owned(pixels) => self.canvas = Some(Arc::new(pixels)),
                }
            } else if let Some(canvas) = self.reuse_full_canvas(w * h * 4) {
                rgb565_to_bgra(&raw, canvas);
            } else {
                self.canvas = Some(Arc::new(new_bgra_canvas(&raw)));
            }
            self.width = w;
            self.height = h;
        } else {
            let canvas_stride = w * 4;
            let mut decoded = Vec::with_capacity(tiles.len());
            let mut remaining = w * h;
            for t in tiles {
                let s = t.off as usize;
                let e = s.checked_add(t.len as usize).ok_or("块偏移溢出")?;
                if e > payload.len() {
                    return Err(format!("块偏移越界 {s}..{e} > {}", payload.len()));
                }
                let body = &payload[s..e];
                let (tw, th) = (t.w as usize, t.h as usize);
                if tw == 0
                    || th == 0
                    || t.x as usize + tw > w
                    || t.y as usize + th > h
                    || tw * th > remaining
                {
                    return Err("块尺寸或坐标越界".into());
                }
                remaining -= tw * th;
                let expect = tw * th * bytes_per_pixel;
                // decompress_any：自动识别 RLE / zlib / 原始，
                // 这样新旧两版协议的数据都能吃
                decoded.push(codec::decompress_any(body, expect)?);
            }
            let canvas = self.tile_canvas_mut();
            for (t, raw) in tiles.iter().zip(decoded) {
                if begin.fmt == codec::FMT_BGRA {
                    let line = t.w as usize * 4;
                    for (dy, source) in raw.chunks_exact(line).enumerate() {
                        let start = (t.y as usize + dy) * canvas_stride + t.x as usize * 4;
                        canvas[start..start + line].copy_from_slice(source);
                    }
                } else {
                    codec::blit_tile_rgb565(
                        canvas,
                        canvas_stride,
                        t.x as usize,
                        t.y as usize,
                        t.w as usize,
                        t.h as usize,
                        &raw,
                    )?;
                }
            }
        }

        self.format = Some(begin.fmt);
        self.last_frame_id = Some(begin.frame_id);
        self.need_keyframe = false;
        // 零拷贝交出：只加引用计数
        Ok(Some(Arc::clone(self.canvas.as_ref().unwrap())))
    }
}

impl Default for FrameAssembler {
    fn default() -> Self {
        Self::new()
    }
}

/// RGB565 -> BGRA
///
/// 位扩展逻辑与 `codec::blit_tile_rgb565` 共用同一个 `expand565`，
/// 保证「关键帧路径」与「脏块路径」对同一像素给出完全相同的颜色。
pub fn rgb565_to_bgra(src: &[u8], dst: &mut [u8]) {
    for (source, target) in src.chunks_exact(2).zip(dst.chunks_exact_mut(4)) {
        target.copy_from_slice(&bgra_pixel([source[0], source[1]]));
    }
}

#[inline]
fn bgra_pixel(source: [u8; 2]) -> [u8; 4] {
    let (b, g, r) = codec::expand565_pub(u16::from_le_bytes(source));
    [b, g, r, 255]
}

fn new_bgra_canvas(src: &[u8]) -> Vec<u8> {
    let (pixels, _) = src.as_chunks::<2>();
    pixels
        .iter()
        .copied()
        .map(bgra_pixel)
        .collect::<Vec<_>>()
        .into_flattened()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(width: u16, height: u16, fmt: u8) -> FrameBegin {
        FrameBegin {
            frame_id: 1,
            width,
            height,
            stride: u32::from(width) * 4,
            fmt,
            chunks: 1,
            comp: 1,
            crc: 0,
            monitor: 0,
            ts_ms: 0,
            mode: FrameMode::Full as u8,
            tile: 1,
            tile_count: 0,
        }
    }

    #[test]
    fn new_full_canvas_does_not_copy_or_modify_a_retained_frame() {
        for (format, bytes_per_pixel) in [(codec::FMT_BGRA, 4), (codec::FMT_RGB565, 2)] {
            let mut header = full(16, 16, format);
            let mut assembler = FrameAssembler::new();
            let black = vec![0; 256 * bytes_per_pixel];
            let first = assembler.assemble(&header, &[], &black).unwrap().unwrap();
            let first_ptr = first.as_ptr();
            drop(first);

            header.frame_id += 1;
            let mut colored = black.clone();
            if format == codec::FMT_BGRA {
                colored[..4].copy_from_slice(&[156, 170, 140, 255]);
            } else {
                colored[..2].copy_from_slice(&[0x53, 0x8d]);
            }
            let retained = assembler.assemble(&header, &[], &colored).unwrap().unwrap();
            assert_eq!(assembler.stat_inplace, 1);
            assert_eq!(retained.as_ptr(), first_ptr);
            assert_eq!(&retained[..4], &[156, 170, 140, 255]);
            let before = retained.as_ref().clone();

            header.frame_id += 1;
            let raw = assembler.assemble(&header, &[], &black).unwrap().unwrap();
            assert_eq!(assembler.stat_inplace, 1);
            assert_eq!(retained.as_slice(), before);
            assert_eq!(&raw[..3], &[0; 3]);
            let raw_before = raw.as_ref().clone();

            header.frame_id += 1;
            let white = codec::compress_frame(&vec![255; black.len()], 2);
            let current = assembler.assemble(&header, &[], &white).unwrap().unwrap();
            assert_eq!(assembler.stat_copy, 0);
            assert_eq!(raw.as_slice(), raw_before);
            assert_eq!(current.as_slice(), &[255; 1024]);

            header.frame_id += 1;
            header.mode = FrameMode::Tiles as u8;
            header.tile_count = 1;
            let tile = TileDesc {
                x: 1,
                y: 1,
                w: 1,
                h: 1,
                off: 0,
                len: bytes_per_pixel as u32,
            };
            let partial = assembler
                .assemble(&header, &[tile], &black[..bytes_per_pixel])
                .unwrap()
                .unwrap();
            assert_eq!(&partial[68..71], &[0; 3]);
            assert_eq!(&partial[..68], &[255; 68]);
            assert_eq!(&partial[72..], &[255; 952]);
            assert_eq!(current.as_slice(), &[255; 1024]);
            assert_eq!(assembler.stat_copy, 1);
        }
    }

    #[test]
    fn malformed_resized_keyframe_preserves_canvas_until_recovery() {
        let mut assembler = FrameAssembler::new();
        let original = full(2, 2, codec::FMT_BGRA);
        let old = assembler
            .assemble(&original, &[], &[5; 16])
            .unwrap()
            .unwrap();

        let mut resized = full(3, 1, codec::FMT_RGB565);
        resized.frame_id = 2;
        let wrong_size = codec::compress(&[0; 4], 1);
        assert_ne!(wrong_size.len(), 6);
        for payload in [&[0xff][..], wrong_size.as_slice()] {
            assert!(assembler.assemble(&resized, &[], payload).is_err());
            assert_eq!((assembler.width, assembler.height), (2, 2));
            assert_eq!(assembler.last_frame_id, Some(1));
            assert_eq!(assembler.format, Some(codec::FMT_BGRA));
            assert!(Arc::ptr_eq(assembler.canvas.as_ref().unwrap(), &old));
            assert_eq!(assembler.canvas(), &[5; 16]);
            assert!(assembler.need_keyframe);
        }

        let mut old_delta = original;
        old_delta.frame_id = 2;
        old_delta.mode = FrameMode::Tiles as u8;
        assert!(assembler.assemble(&old_delta, &[], &[]).unwrap().is_none());

        let key = assembler
            .assemble(&resized, &[], &[0, 0xf8, 0xe0, 7, 0x1f, 0])
            .unwrap()
            .unwrap();
        let colors = [0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255];
        assert_eq!(key.as_slice(), &colors);
        assert_eq!((assembler.width, assembler.height), (3, 1));
        assert_eq!(assembler.last_frame_id, Some(2));
        assert!(!assembler.need_keyframe);

        resized.frame_id += 1;
        resized.mode = FrameMode::Tiles as u8;
        resized.tile_count = 1;
        let tile = TileDesc {
            x: 2,
            y: 0,
            w: 1,
            h: 1,
            off: 0,
            len: 2,
        };
        let next = assembler
            .assemble(&resized, &[tile], &[0xff; 2])
            .unwrap()
            .unwrap();
        assert_eq!(&next[..8], &colors[..8]);
        assert_eq!(&next[8..], &[255; 4]);
        assert_eq!(key.as_slice(), &colors);
        assert_eq!(old.as_slice(), &[5; 16]);
    }

    #[test]
    fn malformed_later_tile_does_not_modify_the_canvas() {
        let mut assembler = FrameAssembler::new();
        let mut header = full(2, 1, codec::FMT_RGB565);
        let baseline = assembler.assemble(&header, &[], &[0; 4]).unwrap().unwrap();
        let ptr = baseline.as_ptr();
        drop(baseline);

        header.frame_id = 2;
        header.mode = FrameMode::Tiles as u8;
        header.tile_count = 2;
        let first = TileDesc {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            off: 0,
            len: 2,
        };
        let truncated = TileDesc {
            x: 1,
            off: 2,
            len: 1,
            ..first.clone()
        };
        assert!(assembler
            .assemble(&header, &[first, truncated], &[0, 0xf8, 0xff])
            .is_err());
        assert_eq!(assembler.canvas(), &[0, 0, 0, 255, 0, 0, 0, 255]);
        assert_eq!(assembler.canvas().as_ptr(), ptr);
        assert_eq!(assembler.last_frame_id, Some(1));
        assert!(assembler.need_keyframe);
    }
}
