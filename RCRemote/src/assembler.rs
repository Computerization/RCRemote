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
//!   * 下一帧开工前检查 `strong_count`：
//!       - 若 == 1（UI 已经画完并丢掉了），说明我们是唯一持有者，
//!         直接 `Arc::get_mut` **原地 blit**，一次拷贝都不做
//!       - 若 > 1（UI 还在用上一帧），才复制一份新缓冲
//!   * 稳态 60fps 下 UI 的绘制远快于帧间隔，绝大多数帧都能走原地路径
//!
//! 于是「脏块基线」和「零拷贝送帧」这两个原本互斥的需求同时满足。

use crate::codec::{self, FrameBegin, FrameMode, TileDesc};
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

    fn ensure(&mut self, w: usize, h: usize) {
        let need = w * h * 4;
        let fits = self
            .canvas
            .as_ref()
            .map(|c| self.width == w && self.height == h && c.len() == need)
            .unwrap_or(false);
        if !fits {
            self.width = w;
            self.height = h;
            self.canvas = Some(Arc::new(vec![0u8; need]));
            self.last_frame_id = None;
            self.need_keyframe = true;
        }
    }

    /// 取出可写画布。共享时先脱离（复制），独占时直接原地返回。
    fn canvas_mut(&mut self) -> &mut Vec<u8> {
        let shared = self
            .canvas
            .as_ref()
            .map(|c| Arc::strong_count(c) > 1)
            .unwrap_or(false);
        if shared {
            // UI 还在用上一帧，只能复制一份再改
            let copy = Arc::new(self.canvas.as_ref().unwrap().as_ref().clone());
            self.canvas = Some(copy);
            self.stat_copy += 1;
        } else {
            self.stat_inplace += 1;
        }
        let arc = self.canvas.as_mut().expect("canvas 已由 ensure 初始化");
        Arc::get_mut(arc).expect("独占时必有可变引用")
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
        self.ensure(w, h);
        if self.format != Some(begin.fmt) && begin.mode == FrameMode::Tiles as u8 {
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
            let raw = if payload.len() == expect {
                payload.to_vec()
            } else {
                codec::decompress(payload, expect)?
            };
            if raw.len() != expect {
                return Err(format!("整帧尺寸不符 {} != {}", raw.len(), expect));
            }
            let canvas = self.canvas_mut();
            if begin.fmt == codec::FMT_BGRA {
                canvas.copy_from_slice(&raw);
            } else {
                rgb565_to_bgra(&raw, canvas);
            }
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
            let canvas = self.canvas_mut();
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
    let n = (dst.len() / 4).min(src.len() / 2);
    for i in 0..n {
        let v = u16::from_le_bytes([src[i * 2], src[i * 2 + 1]]);
        let (b, g, r) = codec::expand565_pub(v);
        let p = i * 4;
        dst[p] = b;
        dst[p + 1] = g;
        dst[p + 2] = r;
        dst[p + 3] = 255;
    }
}
