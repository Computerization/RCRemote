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
//!   * 脏块帧用写时复制：独占时原地 blit，UI 仍持有旧帧时才复制基线
//!   * 整帧无需基线：可复用独占画布，或直接用新像素替换，绝不复制旧像素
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
    /// 成功帧按 BGRA 像素缓冲的处理方式三选一计数，不计 Arc 句柄复制。
    /// 复用上一帧像素缓冲。
    pub stat_inplace: u64,
    /// 为保留共享的脏块基线，复制了上一帧像素。
    pub stat_copy: u64,
    /// 使用全新的像素缓冲（含首帧、直接接管解压结果）；未复制基线。
    pub stat_replace: u64,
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
            stat_replace: 0,
        }
    }

    pub fn canvas(&self) -> &[u8] {
        self.canvas.as_ref().map(|c| c.as_slice()).unwrap_or(&[])
    }

    pub fn stride(&self) -> usize {
        self.width * 4
    }

    fn tile_canvas_mut(&mut self) -> &mut [u8] {
        let canvas = self.canvas.as_mut().expect("脏块必须有基线");
        let previous = canvas.as_slice().as_ptr();
        let pixels = Arc::make_mut(canvas);
        // Count an actual pixel clone, not a (possibly racing) Arc strong count.
        if pixels.as_ptr() == previous {
            self.stat_inplace += 1;
        } else {
            self.stat_copy += 1;
        }
        pixels
    }

    fn reuse_full_canvas(&mut self, len: usize) -> Option<&mut [u8]> {
        let dst = Arc::get_mut(self.canvas.as_mut()?)?;
        if dst.len() != len {
            return None;
        }
        self.stat_inplace += 1;
        Some(dst)
    }

    /// Only called after validating the entire keyframe. Never needs the old pixels.
    fn store_full(&mut self, fmt: u8, raw: Cow<'_, [u8]>) {
        let pixels = match (fmt, raw) {
            (codec::FMT_BGRA, Cow::Owned(decoded)) => decoded,
            (codec::FMT_BGRA, Cow::Borrowed(src)) => {
                if let Some(dst) = self.reuse_full_canvas(src.len()) {
                    dst.copy_from_slice(src);
                    return;
                }
                src.to_vec()
            }
            (_, src) => {
                let len = src.len() * 2; // RGB565 -> BGRA
                if let Some(dst) = self.reuse_full_canvas(len) {
                    rgb565_to_bgra(&src, dst);
                    return;
                }
                // Write expanded pixels once; flattening the Vec reuses its allocation.
                bgra_pixels(&src).collect::<Vec<_>>().into_flattened()
            }
        };
        if let Some(dst) = self.canvas.as_mut().and_then(Arc::get_mut) {
            *dst = pixels;
        } else {
            self.canvas = Some(Arc::new(pixels));
        }
        self.stat_replace += 1;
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
        if begin.mode == FrameMode::Tiles as u8
            && (self.width != w
                || self.height != h
                || self.format != Some(begin.fmt)
                || self.canvas().len() != w * h * 4)
        {
            self.need_keyframe = true;
            return Ok(None);
        }
        let bytes_per_pixel = if begin.fmt == codec::FMT_BGRA { 4 } else { 2 };

        // 丢帧检测
        if let Some(prev) = self.last_frame_id {
            if begin.frame_id != prev.wrapping_add(1) && begin.mode == FrameMode::Tiles as u8 {
                self.lost_frames += 1;
                self.need_keyframe = true;
                return Ok(None);
            }
        } else if begin.mode == FrameMode::Tiles as u8 {
            // 从未收到关键帧，无法增量
            self.need_keyframe = true;
            return Ok(None);
        }

        if self.need_keyframe && begin.mode == FrameMode::Tiles as u8 {
            return Ok(None);
        }
        self.need_keyframe = true;

        if begin.mode == FrameMode::Full as u8 {
            let expect = w * h * bytes_per_pixel;
            // Raw keyframes already have exactly the required size; borrow them
            // rather than allocating and copying another full screen.
            let raw = if payload.len() == expect {
                Cow::Borrowed(payload)
            } else {
                Cow::Owned(codec::decompress(payload, expect)?)
            };
            if raw.len() != expect {
                return Err(format!("整帧尺寸不符 {} != {}", raw.len(), expect));
            }
            self.store_full(begin.fmt, raw);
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

        self.width = w;
        self.height = h;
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
    for (dst, pixel) in dst.chunks_exact_mut(4).zip(bgra_pixels(src)) {
        dst.copy_from_slice(&pixel);
    }
}

fn bgra_pixels(src: &[u8]) -> impl Iterator<Item = [u8; 4]> + '_ {
    src.chunks_exact(2).map(|p| {
        let v = u16::from_le_bytes([p[0], p[1]]);
        let (b, g, r) = codec::expand565_pub(v);
        [b, g, r, 255]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(width: u16, fmt: u8) -> FrameBegin {
        FrameBegin {
            frame_id: 1,
            width,
            height: 1,
            stride: u32::from(width) * 4,
            fmt,
            chunks: 1,
            comp: 0,
            crc: 0,
            monitor: 0,
            ts_ms: 0,
            mode: FrameMode::Full as u8,
            tile: 1,
            tile_count: 0,
        }
    }

    fn stats(a: &FrameAssembler) -> (u64, u64, u64) {
        (a.stat_inplace, a.stat_copy, a.stat_replace)
    }

    #[test]
    fn full_reuses_unique_pixels_replaces_shared_pixels_and_seeds_delta() {
        let mut a = FrameAssembler::new();
        let mut f = full(2, codec::FMT_BGRA);
        let first = a.assemble(&f, &[], &[1; 8]).unwrap().unwrap();
        let ptr = first.as_ptr();
        drop(first);
        f.frame_id += 1;
        let old = a.assemble(&f, &[], &[2; 8]).unwrap().unwrap();
        assert_eq!(old.as_ptr(), ptr);
        assert_eq!(stats(&a), (1, 0, 1));

        f.frame_id += 1;
        let key = a.assemble(&f, &[], &[3; 8]).unwrap().unwrap();
        assert_eq!(old.as_slice(), &[2; 8]);
        assert_eq!(key.as_slice(), &[3; 8]);
        assert_eq!(stats(&a), (1, 0, 2));

        f.frame_id += 1;
        f.mode = FrameMode::Tiles as u8;
        f.tile_count = 1;
        let tile = TileDesc {
            x: 1,
            y: 0,
            w: 1,
            h: 1,
            off: 0,
            len: 4,
        };
        let delta = a.assemble(&f, &[tile], &[4; 4]).unwrap().unwrap();
        assert_eq!(delta.as_slice(), &[3, 3, 3, 3, 4, 4, 4, 4]);
        assert_eq!(key.as_slice(), &[3; 8]);
        assert_eq!(stats(&a), (1, 1, 2));
    }

    #[test]
    fn raw_and_zlib_rgb565_replace_retained_canvas() {
        let rgb = [0x00, 0xf8, 0x1f, 0x00]; // red, blue
        let zlib = codec::compress(&rgb, 1);
        assert_ne!(zlib.len(), rgb.len());
        for body in [rgb.as_slice(), zlib.as_slice()] {
            let mut a = FrameAssembler::new();
            let mut f = full(2, codec::FMT_RGB565);
            let old = a.assemble(&f, &[], &[0; 4]).unwrap().unwrap();
            f.frame_id += 1;
            let new = a.assemble(&f, &[], body).unwrap().unwrap();
            assert_eq!(old.as_slice(), &[0, 0, 0, 255, 0, 0, 0, 255]);
            assert_eq!(new.as_slice(), &[0, 0, 255, 255, 255, 0, 0, 255]);
            assert_eq!(stats(&a), (0, 0, 2));
            let ptr = new.as_ptr();
            drop(new);
            f.frame_id += 1;
            let reused = a.assemble(&f, &[], &[0xff; 4]).unwrap().unwrap();
            assert_eq!(reused.as_ptr(), ptr);
            assert_eq!(reused.as_slice(), &[255; 8]);
            assert_eq!(stats(&a), (1, 0, 2));
        }
    }

    #[test]
    fn zlib_bgra_replacement_adopts_decoded_storage() {
        let mut a = FrameAssembler::new();
        let mut f = full(16, codec::FMT_BGRA);
        let old = a.assemble(&f, &[], &[9; 64]).unwrap().unwrap();
        let zlib = codec::compress(&[7; 64], 1);
        assert_ne!(zlib.len(), 64);
        f.frame_id += 1;
        let key = a.assemble(&f, &[], &zlib).unwrap().unwrap();
        assert_eq!(old.as_slice(), &[9; 64]);
        assert_eq!(key.as_slice(), &[7; 64]);
        assert_eq!(stats(&a), (0, 0, 2));

        // At the decoder/storage boundary the Vec itself must become the canvas.
        let decoded = vec![5; 64];
        let ptr = decoded.as_ptr();
        a.store_full(codec::FMT_BGRA, Cow::Owned(decoded));
        assert_eq!(a.canvas().as_ptr(), ptr);
        assert_eq!(key.as_slice(), &[7; 64]);
    }

    #[test]
    fn invalid_full_preserves_committed_canvas_until_valid_resize() {
        let mut a = FrameAssembler::new();
        let f = full(2, codec::FMT_BGRA);
        let old = a.assemble(&f, &[], &[5; 8]).unwrap().unwrap();
        let mut resize = full(1, codec::FMT_RGB565);
        resize.frame_id = 2;
        for bad in [&f, &resize] {
            assert!(a.assemble(bad, &[], &[0xff]).is_err());
            assert!(a.need_keyframe);
            assert_eq!((a.width, a.height, a.last_frame_id), (2, 1, Some(1)));
            assert_eq!(a.format, Some(codec::FMT_BGRA));
            assert!(Arc::ptr_eq(a.canvas.as_ref().unwrap(), &old));
            assert_eq!(stats(&a), (0, 0, 1));
        }
        let mut delta = f.clone();
        delta.frame_id = 2;
        delta.mode = FrameMode::Tiles as u8;
        assert!(a.assemble(&delta, &[], &[]).unwrap().is_none());
        let new = a.assemble(&resize, &[], &[0xff; 2]).unwrap().unwrap();
        assert_eq!(old.as_slice(), &[5; 8]);
        assert_eq!(new.as_slice(), &[255; 4]);
        assert_eq!((a.width, a.height, a.last_frame_id), (1, 1, Some(2)));
        assert!(!a.need_keyframe);
        assert_eq!(stats(&a), (0, 0, 2));
    }
}
