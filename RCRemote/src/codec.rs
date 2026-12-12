//! 帧编码：脏块（tile）差分 + 像素格式压缩 + zlib
//!
//! 设计动机（来自实测数据）：
//!   1920x1080 BGRA = 8.1MB，桌面静态时两帧差异仅 0.03% 的字节
//!   全帧 zlib level6 = 931KB / 101ms  → 成为帧率瓶颈
//! 因此引入两级优化：
//!   1) 将画面切成 64x64 脏块网格，只传变化块（静止桌面几乎 0 流量）
//!   2) 每种块按 RGB565（2 字节/像素）打包后 zlib，流量再减 ~50%
//! 静态文本场景实测：8.1MB → 通常 < 30KB。

use crate::util::crc32;
use flate2::bufread::ZlibDecoder;
use std::io::Read;
use std::ops::Range;

pub const FMT_BGRA: u8 = 0;
pub const FMT_RGB565: u8 = 1;

pub const TILE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMode {
    /// 整帧原始（关键帧、分辨率变化时）
    Full = 0,
    /// 脏块增量
    Tiles = 1,
    /// Independently decodable H.264 access unit with SPS/PPS and IDR.
    H264Key = 2,
    /// H.264 access unit that depends on preceding frames.
    H264Delta = 3,
    HevcKey = 4,
    HevcDelta = 5,
    Av1Key = 6,
    Av1Delta = 7,
    H264444Key = 8,
    H264444Delta = 9,
    Avc444Key = 10,
    Avc444Delta = 11,
}

#[derive(Debug, Clone)]
pub struct FrameBegin {
    pub frame_id: u32,
    pub width: u16,
    pub height: u16,
    pub stride: u32,
    pub fmt: u8,
    pub chunks: u16,
    pub comp: u8,
    pub crc: u32,
    pub monitor: u8,
    pub ts_ms: u64,
    /// FrameMode wire value.
    pub mode: u8,
    /// tile 边长
    pub tile: u16,
    /// 脏块数量（mode=1 时有效）
    pub tile_count: u16,
}

impl FrameBegin {
    pub fn is_keyframe(&self) -> bool {
        self.mode == FrameMode::Full as u8 || self.mode == FrameMode::H264Key as u8 || self.mode == FrameMode::HevcKey as u8
            || self.mode == FrameMode::Av1Key as u8
            || self.mode == FrameMode::H264444Key as u8
            || self.mode == FrameMode::Avc444Key as u8
    }

    pub fn is_hevc(&self) -> bool {
        self.mode == FrameMode::HevcKey as u8 || self.mode == FrameMode::HevcDelta as u8
    }

    pub fn is_av1(&self) -> bool {
        self.mode == FrameMode::Av1Key as u8 || self.mode == FrameMode::Av1Delta as u8
    }

    pub fn video_codec(&self) -> Option<u8> {
        use crate::proto::{VIDEO_CODEC_AV1, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC, VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444};
        if self.is_h264() {
            Some(VIDEO_CODEC_H264)
        } else if self.is_hevc() {
            Some(VIDEO_CODEC_HEVC)
        } else if self.is_av1() {
            Some(VIDEO_CODEC_AV1)
        } else if self.mode == FrameMode::H264444Key as u8 || self.mode == FrameMode::H264444Delta as u8 {
            Some(VIDEO_CODEC_H264_444)
        } else if self.mode == FrameMode::Avc444Key as u8 || self.mode == FrameMode::Avc444Delta as u8 {
            Some(VIDEO_CODEC_AVC444)
        } else {
            None
        }
    }

    pub fn is_video(&self) -> bool { self.video_codec().is_some() }

    pub fn is_h264(&self) -> bool {
        self.mode == FrameMode::H264Key as u8 || self.mode == FrameMode::H264Delta as u8
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(40);
        v.extend_from_slice(&self.frame_id.to_le_bytes());
        v.extend_from_slice(&self.width.to_le_bytes());
        v.extend_from_slice(&self.height.to_le_bytes());
        v.extend_from_slice(&self.stride.to_le_bytes());
        v.push(self.fmt);
        v.extend_from_slice(&self.chunks.to_le_bytes());
        v.push(self.comp);
        v.extend_from_slice(&self.crc.to_le_bytes());
        v.push(self.monitor);
        v.extend_from_slice(&self.ts_ms.to_le_bytes());
        v.push(self.mode);
        v.extend_from_slice(&self.tile.to_le_bytes());
        v.extend_from_slice(&self.tile_count.to_le_bytes());
        v
    }

    pub fn decode(b: &[u8]) -> Result<Self, String> {
        if b.len() < 24 {
            return Err("FrameBegin too short".into());
        }
        let rd = |o: usize, n: usize| &b[o..o + n];
        Ok(FrameBegin {
            frame_id: u32::from_le_bytes(rd(0, 4).try_into().unwrap()),
            width: u16::from_le_bytes(rd(4, 2).try_into().unwrap()),
            height: u16::from_le_bytes(rd(6, 2).try_into().unwrap()),
            stride: u32::from_le_bytes(rd(8, 4).try_into().unwrap()),
            fmt: b[12],
            chunks: u16::from_le_bytes(rd(13, 2).try_into().unwrap()),
            comp: b[15],
            crc: u32::from_le_bytes(rd(16, 4).try_into().unwrap()),
            monitor: b[20],
            ts_ms: if b.len() >= 29 {
                u64::from_le_bytes(rd(21, 8).try_into().unwrap())
            } else {
                0
            },
            mode: if b.len() > 29 { b[29] } else { 0 },
            tile: if b.len() >= 32 {
                u16::from_le_bytes(rd(30, 2).try_into().unwrap())
            } else {
                TILE as u16
            },
            tile_count: if b.len() >= 34 {
                u16::from_le_bytes(rd(32, 2).try_into().unwrap())
            } else {
                0
            },
        })
    }
}

/// 单个脏块描述（跟在 FrameBegin 之后、FrameChunk 之前，作为独立 message）
#[derive(Debug, Clone)]
pub struct TileDesc {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    /// 该块数据在帧内总负载里的偏移
    pub off: u32,
    /// 该块数据长度
    pub len: u32,
}

impl TileDesc {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(16);
        v.extend_from_slice(&self.x.to_le_bytes());
        v.extend_from_slice(&self.y.to_le_bytes());
        v.extend_from_slice(&self.w.to_le_bytes());
        v.extend_from_slice(&self.h.to_le_bytes());
        v.extend_from_slice(&self.off.to_le_bytes());
        v.extend_from_slice(&self.len.to_le_bytes());
        v
    }
    pub fn decode(b: &[u8]) -> Result<Self, String> {
        if b.len() < 16 {
            return Err("TileDesc too short".into());
        }
        let rd = |o: usize, n: usize| &b[o..o + n];
        Ok(TileDesc {
            x: u16::from_le_bytes(rd(0, 2).try_into().unwrap()),
            y: u16::from_le_bytes(rd(2, 2).try_into().unwrap()),
            w: u16::from_le_bytes(rd(4, 2).try_into().unwrap()),
            h: u16::from_le_bytes(rd(6, 2).try_into().unwrap()),
            off: u32::from_le_bytes(rd(8, 4).try_into().unwrap()),
            len: u32::from_le_bytes(rd(12, 4).try_into().unwrap()),
        })
    }
}

/// BGRA -> RGB565，字节数减半
///
/// 性能要点（4K 下这条路径是真正的瓶颈）：
///   * 旧实现用 `extend_from_slice` 逐像素追加，每个像素都要过一次
///     `Vec::push` 的容量检查与指针更新，3840x2160 = 829 万像素时开销可观
///   * 改成先 `resize` 定长、再按索引写入，边界检查能被 LLVM 提升掉
///   * 位运算用 `(r & 0xF8) << 8` 代替 `(r >> 3) << 11`，结果完全等价
///     （都是取高 5 位放到 bit11~15），但少一次移位
#[inline]
fn bgr_to_565(b: u8, g: u8, r: u8) -> u16 {
    ((r as u16 & 0xF8) << 8) | ((g as u16 & 0xFC) << 3) | (b as u16 >> 3)
}

pub fn bgra_to_rgb565(src: &[u8], px: usize, out: &mut Vec<u8>) {
    let n = px.min(src.len() / 4);
    out.clear();
    out.resize(n * 2, 0);
    for i in 0..n {
        let p = i * 4;
        let v = bgr_to_565(src[p], src[p + 1], src[p + 2]);
        out[i * 2] = (v & 0xFF) as u8;
        out[i * 2 + 1] = (v >> 8) as u8;
    }
}

/// 从整帧 BGRA 中取一个矩形块，转成 RGB565
///
/// 逐行处理，先校验整行长度，再将源像素和输出像素配对。
pub fn extract_tile_rgb565(
    src: &[u8],
    stride: usize,
    fx: usize,
    fy: usize,
    fw: usize,
    fh: usize,
    out: &mut Vec<u8>,
) {
    out.clear();
    out.resize(fw * fh * 2, 0);
    for y in 0..fh {
        let src_row = (fy + y) * stride + fx * 4;
        let dst_row = y * fw * 2;
        // 源数据不足（分辨率刚变化）时保留剩余输出行为零。
        let Some(src_row) = src.get(src_row..src_row + fw * 4) else {
            break;
        };
        let dst_row = &mut out[dst_row..dst_row + fw * 2];
        for (src, dst) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(2)) {
            dst.copy_from_slice(&bgr_to_565(src[0], src[1], src[2]).to_le_bytes());
        }
    }
}

/// Cap the automatic full-frame compression effort as pixel count increases.
pub fn adaptive_level(level: u32, pixels: usize) -> u32 {
    let cap = if pixels > 4096 * 2160 {
        1
    } else if pixels > 3_000_000 {
        2
    } else {
        9
    };
    level.clamp(1, cap)
}

// ─────────────────── 脏块专用快压缩（RLE + 字节分类） ───────────────────
//
// 为什么不能用 zlib 编脏块：
//   实测 1080p 90 个脏块（239KB 原始数据）用 zlib 要 **34ms**，
//   上限 29fps —— 这就是之前 60fps 跑不上去的真正原因。
//   zlib 对每块都要重建一次流的头部/字典（每块 ~10-30KB，太小了），
//   固定开销占了大头；而桌面脏块本身重复度极高（大片纯色、文字前景背景），
//   根本不需要 zlib 那么强的建模能力。
//
// 这里的 RLE 变体专为「屏幕脏块」设计，三个观察：
//   1. 一行之内相邻像素常常完全相同（纯色区域）→ 行程编码极有效
//   2. RGB565 的低字节（绿色低 3 位 + 蓝色）噪声大，高字节稳定
//      → 拆成两个字节平面分别编码，各自重复度更高
//   3. 文字区域是「同色前景 + 同色背景」交替 → 行程很短但重复
//
// 格式（每块独立）：
//   [格式标记: 0x7E = RLE] [plane0 长度 u32] [plane0] [plane1]
//   每个平面内部：控制字节
//     0x00-0x7F : 接下来 (n+1) 个字面字节，即 1-128 个
//     0x80-0xFF : 重复下一个字节 (n-0x80+3) 次，即 3-130 次
//
// **行程上限必须是 130，不是 131**：
//   控制字节 0x80+r-3 要落在 0x80..=0xFF，所以 r-3 最大 0x7F=127，
//   即 r 最大 130。早期写成 131 时，r=131 会算出 0x80+128=0x100，
//   截断成 0x00 —— 解码端把它当成"1 个字面字节"，整段数据错位。
//   这个 off-by-one 只在"行程恰好 131"时触发，随机数据几乎碰不到，
//   但桌面纯色区域动辄上千像素，被拆成多段 131 时必然踩中。
const MAX_RUN: usize = 130;
//
// 实测收益：1080p 90 块从 34ms 降到 ~4ms（8 倍以上），
// 压缩率略差于 zlib（约 1.2-1.5 倍体积），但对实时性来说这笔交易划算。
//
// 解压端通过首字节判断格式，不认识的按原始数据处理 —— 向后兼容。

pub const RLE_MAGIC: u8 = 0x7E;
/// 原始数据标记（压缩不划算时使用）
pub const RAW_MAGIC: u8 = 0x01;

/// 把字节流按 RLE 变体压进 out
fn rle_encode_plane(mut src: &[u8], out: &mut Vec<u8>) {
    while let Some(&value) = src.first() {
        // A run can start at the last byte of a literal block.
        let literal_limit = src.len().min(128);
        let next_run = src[..src.len().min(literal_limit + 2)]
            .windows(3)
            .position(|w| w[0] == w[1] && w[1] == w[2]);
        let count = if next_run == Some(0) {
            let run = 3 + src[3..src.len().min(MAX_RUN)]
                .iter()
                .take_while(|&&byte| byte == value)
                .count();
            out.extend_from_slice(&[0x80 + (run - 3) as u8, value]);
            run
        } else {
            let literals = next_run.unwrap_or(literal_limit);
            out.push((literals - 1) as u8);
            out.extend_from_slice(&src[..literals]);
            literals
        };
        src = &src[count..];
    }
}

fn rle_decode_plane(src: &[u8], expect: usize, out: &mut Vec<u8>) -> Result<(), String> {
    let end = out.len() + expect;
    let mut i = 0;
    while i < src.len() {
        let ctl = src[i];
        i += 1;
        if ctl < 0x80 {
            let count = ctl as usize + 1;
            if count > end - out.len() || count > src.len() - i {
                return Err("RLE 字面块尺寸错误".into());
            }
            out.extend_from_slice(&src[i..i + count]);
            i += count;
        } else {
            let count = (ctl - 0x80) as usize + 3;
            if count > end - out.len() || i == src.len() {
                return Err("RLE 游程尺寸错误".into());
            }
            out.resize(out.len() + count, src[i]);
            i += 1;
        }
    }
    if out.len() != end {
        return Err("RLE 解压尺寸不符".into());
    }
    Ok(())
}

/// 脏块快压缩：拆高低字节平面 + RLE
///
/// 输出格式（首字节是格式标记，解压端据此判断）：
///   * `RLE_MAGIC (0x7E)` + lo_len(u32) + lo + hi  —— RLE 压缩
///   * `RAW_MAGIC (0x01)` + 原始字节                —— 压缩不划算时原样带上
///
/// 压缩体必须小于原始数据。等长负载留给旧版无标记的原始块。
pub fn compress_fast(data: &[u8]) -> Vec<u8> {
    compress_fast_with_planes(data, &mut Vec::new())
}

fn compress_fast_with_planes(data: &[u8], planes: &mut Vec<u8>) -> Vec<u8> {
    planes.resize(data.len(), 0);
    let (lo, hi) = planes.split_at_mut(data.len().div_ceil(2));
    let pairs = data.chunks_exact(2);
    for ((lo, hi), pair) in lo.iter_mut().zip(hi.iter_mut()).zip(pairs.clone()) {
        *lo = pair[0];
        *hi = pair[1];
    }
    if let [tail] = pairs.remainder() {
        lo[hi.len()] = *tail;
    }

    let mut out = Vec::with_capacity(data.len().min(1024));
    out.extend_from_slice(&[RLE_MAGIC, 0, 0, 0, 0]);
    rle_encode_plane(lo, &mut out);
    let lo_len = out.len() - 5;
    rle_encode_plane(hi, &mut out);

    if out.len() >= data.len() {
        let mut raw = Vec::with_capacity(1 + data.len());
        raw.push(RAW_MAGIC);
        raw.extend_from_slice(data);
        return raw;
    }
    out[1..5].copy_from_slice(&(lo_len as u32).to_le_bytes());
    out
}

/// Encode dirty tiles with RLE or marked raw bodies, preserving their input order.
pub fn compress_tiles_parallel(
    strips: &[(&[u8], (usize, usize, usize, usize))],
    max_threads: usize,
) -> Vec<Vec<u8>> {
    compress_tiles(strips, max_threads, 0)
}

pub fn compress_tiles(
    strips: &[(&[u8], (usize, usize, usize, usize))],
    max_threads: usize,
    zlib_level: u32,
) -> Vec<Vec<u8>> {
    encode_tile_batch(
        strips,
        |(pixels, _)| pixels.len(),
        max_threads,
        zlib_level,
        |(pixels, _), _, compressor| compressor.encode(pixels),
    )
}

/// Extract and encode desktop tiles in row order. Each worker reuses one
/// pixel buffer instead of staging every uncompressed tile for the whole frame.
pub fn compress_desktop_tiles(
    frame: &[u8],
    stride: usize,
    tiles: &[TileBounds],
    format: u8,
    max_threads: usize,
    zlib_level: u32,
) -> Vec<Vec<u8>> {
    let true_color = format == FMT_BGRA;
    let bytes_per_pixel = if true_color { 4 } else { 2 };
    encode_tile_batch(
        tiles,
        |&(_, _, w, h)| w * h * bytes_per_pixel,
        max_threads,
        zlib_level,
        |&(x, y, w, h), pixels, compressor| {
            if true_color {
                pixels.clear();
                pixels.reserve(w * h * 4);
                for row in y..y + h {
                    let start = row * stride + x * 4;
                    pixels.extend_from_slice(&frame[start..start + w * 4]);
                }
            } else {
                extract_tile_rgb565(frame, stride, x, y, w, h, pixels);
            }
            compressor.encode(pixels)
        },
    )
}

fn encode_tile_batch<T: Sync>(
    inputs: &[T],
    size: impl Fn(&T) -> usize,
    max_threads: usize,
    zlib_level: u32,
    encode_tile: impl Fn(&T, &mut Vec<u8>, &mut TileCompressor) -> Vec<u8> + Sync,
) -> Vec<Vec<u8>> {
    let n = inputs.len();
    if n == 0 {
        return Vec::new();
    }
    let threads = if n < 8 || max_threads <= 1 {
        1
    } else {
        // Scoped threads cost enough to outweigh small batches. zlib does more work
        // per byte, so it can benefit from parallelism at a smaller input size.
        let target_bytes = if zlib_level == 0 {
            512 * 1024
        } else {
            64 * 1024
        };
        let bytes: usize = inputs.iter().map(size).sum();
        bytes.div_ceil(target_bytes).clamp(1, max_threads.min(n))
    };
    if threads == 1 {
        let mut encode = TileCompressor::new(zlib_level);
        let mut pixels = Vec::new();
        return inputs.iter().map(|tile| encode_tile(tile, &mut pixels, &mut encode)).collect();
    }

    let per = n.div_ceil(threads);
    let mut results: Vec<Vec<u8>> = vec![Vec::new(); n];

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        // 用 chunks_mut 把结果切片交给各线程，天然无数据竞争
        for (chunk_idx, out_chunk) in results.chunks_mut(per).enumerate() {
            let base = chunk_idx * per;
            let part = &inputs[base..base + out_chunk.len()];
            let encode_tile = &encode_tile;
            handles.push(scope.spawn(move || {
                let mut encode = TileCompressor::new(zlib_level);
                let mut pixels = Vec::new();
                for (output, input) in out_chunk.iter_mut().zip(part) {
                    *output = encode_tile(input, &mut pixels, &mut encode);
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    });
    results
}

struct TileCompressor {
    solid: Option<([u8; 4], usize, Vec<u8>)>,
    level: u32,
    zlib: Option<flate2::write::ZlibEncoder<Vec<u8>>>,
    planes: Vec<u8>,
}

impl TileCompressor {
    fn new(level: u32) -> Self {
        Self { level, zlib: None, planes: Vec::new(), solid: None }
    }

    fn encode(&mut self, data: &[u8]) -> Vec<u8> {
        // Cache one repeated four-byte pattern per worker, never across frames.
        // Compare every byte before reuse; noisy tiles usually fail on the first word.
        if data.len() >= 256 && data[4..] == data[..data.len() - 4] {
            let pattern = [data[0], data[1], data[2], data[3]];
            if let Some((previous, len, encoded)) = &self.solid {
                if *len == data.len() && *previous == pattern {
                    return encoded.clone();
                }
            }
            let encoded = self.encode_uncached(data);
            self.solid = Some((pattern, data.len(), encoded.clone()));
            return encoded;
        }
        self.encode_uncached(data)
    }

    fn encode_uncached(&mut self, data: &[u8]) -> Vec<u8> {
        use std::io::Write;

        let fast = compress_fast_with_planes(data, &mut self.planes);
        if self.level == 0 {
            return fast;
        }
        // Reset ends each independent stream and reuses the compressor.
        let encoder = self.zlib.get_or_insert_with(|| {
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(self.level.min(9)))
        });
        match encoder.write_all(data).and_then(|()| encoder.reset(Vec::new())) {
            // A body of the uncompressed length is reserved for legacy raw tiles.
            Ok(tight) if tight.len() < data.len() && tight.len() < fast.len() => tight,
            Ok(mut unused) => {
                unused.clear();
                *encoder.get_mut() = unused;
                fast
            }
            Err(_) => {
                self.zlib = None;
                fast
            }
        }
    }
}

fn decompress_rle(
    data: &[u8],
    expect: usize,
    planes: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let header = data.get(1..5).ok_or("RLE 头不完整")?;
    let lo_len = u32::from_le_bytes(header.try_into().unwrap()) as usize;
    let (lo_data, hi_data) = data[5..]
        .split_at_checked(lo_len)
        .ok_or("RLE 平面长度错误")?;
    planes.clear();
    planes.reserve(expect);
    let lo_size = expect.div_ceil(2);
    rle_decode_plane(lo_data, lo_size, planes)?;
    rle_decode_plane(hi_data, expect / 2, planes)?;
    let (lo, hi) = planes.split_at(lo_size);
    out.extend(lo.iter().zip(hi).flat_map(|(&l, &h)| [l, h]));
    out.extend_from_slice(&lo[hi.len()..]);
    Ok(())
}

/// 统一解压入口：自动识别 zlib / RLE / RAW / 无标记原始
///
/// 判定顺序（很重要）：
///   1. 长度恰好等于期望 → 老版本的无标记原始数据，直接返回
///   2. 带 RAW_MAGIC / RLE_MAGIC → 新格式
///   3. 其余 → 按 zlib 解（0x78 开头）
pub fn decompress_any(data: &[u8], expect: usize) -> Result<Vec<u8>, String> {
    if let Some(raw) = raw_tile(data, expect)? {
        return Ok(raw.to_vec());
    }
    let mut out = Vec::new();
    decompress_tile(data, expect, &mut Vec::new(), &mut out, &mut None)?;
    Ok(out)
}

fn raw_tile(data: &[u8], expect: usize) -> Result<Option<&[u8]>, String> {
    if data.len() == expect {
        return Ok(Some(data));
    }
    if let Some((&RAW_MAGIC, raw)) = data.split_first() {
        if raw.len() != expect {
            return Err("RAW 尺寸不符".into());
        }
        return Ok(Some(raw));
    }
    Ok(None)
}

fn decompress_tile<'a>(
    data: &'a [u8],
    expect: usize,
    planes: &mut Vec<u8>,
    out: &mut Vec<u8>,
    zlib: &mut Option<ZlibDecoder<&'a [u8]>>,
) -> Result<(), String> {
    if data.first() == Some(&RLE_MAGIC) {
        decompress_rle(data, expect, planes, out)
    } else {
        let decoder = match zlib {
            Some(decoder) => {
                decoder.reset(data);
                decoder
            }
            None => zlib.insert(ZlibDecoder::new(data)),
        };
        read_zlib(decoder, expect, out)
    }
}

enum TilePixels {
    Payload(Range<usize>),
    Decoded(Range<usize>),
}

/// Stage one batch before touching the canvas. Only compressed tiles need
/// pixel storage, and RLE tiles share a single pair of plane buffers.
#[derive(Default)]
pub(crate) struct TileDecoder {
    tiles: Vec<TilePixels>,
    pixels: Vec<u8>,
    planes: Vec<u8>,
}

impl TileDecoder {
    pub(crate) fn stage_tiles(
        &mut self,
        payload: &[u8],
        ranges: impl ExactSizeIterator<Item = Result<(Range<usize>, usize), String>>,
    ) -> Result<(), String> {
        self.tiles.clear();
        self.tiles.reserve(ranges.len());
        self.pixels.clear();
        // Reuse the inflater within this payload and reset it for each stream.
        let mut zlib = None;
        for range in ranges {
            let (range, expect) = range?;
            let data = &payload[range.clone()];
            let pixels = if let Some(raw) = raw_tile(data, expect)? {
                TilePixels::Payload(range.end - raw.len()..range.end)
            } else {
                let start = self.pixels.len();
                decompress_tile(data, expect, &mut self.planes, &mut self.pixels, &mut zlib)?;
                TilePixels::Decoded(start..self.pixels.len())
            };
            self.tiles.push(pixels);
        }
        Ok(())
    }

    pub(crate) fn tiles<'a>(&'a self, payload: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
        self.tiles.iter().map(move |pixels| match pixels {
            TilePixels::Payload(range) => &payload[range.clone()],
            TilePixels::Decoded(range) => &self.pixels[range.clone()],
        })
    }

    pub(crate) fn release_large_buffers(&mut self) {
        // Keep enough for a typical desktop delta without pinning a large
        // one-off update in memory for the rest of the session.
        if self.pixels.capacity() + self.planes.capacity() > 8 * 1024 * 1024 {
            self.pixels = Vec::new();
            self.planes = Vec::new();
        }
    }
}

#[cfg(test)]
mod tile_tests {
    use super::*;

    #[test]
    fn tiled_capture_matches_the_existing_encoder_in_both_pixel_formats() {
        let stride = 256 * 4 + 32;
        let mut seed = 19u32;
        let pixels: Vec<u8> = (0..stride * 256).map(|index| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if index / stride < 128 { 0x4e } else { (seed >> 24) as u8 }
        }).collect();
        let tiles: Vec<TileBounds> = (0..8).flat_map(|row| {
            (0..8).map(move |col| (col * 32, row * 32, 32, 32))
        }).collect();
        for format in [FMT_BGRA, FMT_RGB565] {
            let raw: Vec<Vec<u8>> = tiles.iter().map(|&(x, y, w, h)| {
                let mut tile = Vec::new();
                if format == FMT_BGRA {
                    for row in y..y + h {
                        let start = row * stride + x * 4;
                        tile.extend_from_slice(&pixels[start..start + w * 4]);
                    }
                } else {
                    extract_tile_rgb565(&pixels, stride, x, y, w, h, &mut tile);
                }
                tile
            }).collect();
            let strips: Vec<_> = raw.iter().zip(&tiles).map(|(data, &tile)| (data.as_slice(), tile)).collect();
            for level in [0, 1] {
                let previous = compress_tiles(&strips, 4, level);
                let current = compress_desktop_tiles(&pixels, stride, &tiles, format, 4, level);
                assert_eq!(current, previous);
                // An uneven final chunk must stay in descriptor order.
                let partial = &tiles[..tiles.len() - 1];
                assert_eq!(
                    compress_desktop_tiles(&pixels, stride, partial, format, 3, level),
                    compress_desktop_tiles(&pixels, stride, partial, format, 1, level),
                );
            }
        }
    }

    #[test]
    fn repeated_tile_cache_checks_extent_pattern_and_last_byte() {
        for level in [0, 1] {
            let mut worker = TileCompressor::new(level);
            let base = [11u8, 22, 33, 255].repeat(1024);
            let mut changed = base.clone();
            *changed.last_mut().unwrap() = 77;
            for pixels in [&base[..], &base, &changed, &base[..256], &[99; 256], &base] {
                assert_eq!(worker.encode(pixels), TileCompressor::new(level).encode_uncached(pixels));
            }
        }
    }

    #[test]
    fn smaller_tiles_cover_every_change_without_adding_descriptors() {
        let (width, height) = (93, 72);
        let stride = width * 4;
        let initial = vec![0; stride * height];
        let mut current = initial.clone();
        current[12] = 1;
        current[70 * stride + 90 * 4] = 1;
        let coarse = detect_dirty_tiles(&initial, &current, stride, width, height, TILE);
        let refined = refine_dirty_tiles(&initial, &current, stride, &coarse, 32).unwrap();
        assert_eq!(refined, [(0, 0, 32, 32), (64, 64, 29, 8)]);
        let mut assembled = initial.clone();
        for (x, y, w, h) in refined {
            for row in y..y + h {
                let range = row * stride + x * 4..row * stride + (x + w) * 4;
                assembled[range.clone()].copy_from_slice(&current[range]);
            }
        }
        assert_eq!(assembled, current);
        current[200] = 1;
        assert!(refine_dirty_tiles(&initial, &current, stride, &coarse, 32).is_none());
    }

    #[test]
    fn rgb565_tile_packing_preserves_padded_stride_and_short_rows() {
        let mut src = [0xff; 49];
        src[23..35].copy_from_slice(&[0, 0, 255, 0, 0, 255, 0, 127, 255, 0, 0, 255]);
        let mut out = vec![0xff; 100];
        extract_tile_rgb565(&src, 19, 1, 1, 3, 2, &mut out);
        assert_eq!(out, [0x00, 0xf8, 0xe0, 0x07, 0x1f, 0x00, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn rgb565_tile_rejects_incomplete_destination_before_writing() {
        let mut canvas = [17; 15];
        assert!(blit_tile_rgb565(&mut canvas, 8, 0, 0, 2, 2, &[0; 8]).is_err());
        assert_eq!(canvas, [17; 15]);
    }

    #[test]
    fn rle_preserves_literal_and_run_boundaries() {
        for literal_count in [127, 128] {
            let mut literal: Vec<_> = (0..literal_count).map(|i| (i % 2) as u8).collect();
            let mut plane = literal.clone();
            plane.extend([7; 131]);
            plane.extend([9; 132]);

            let mut out = Vec::new();
            rle_encode_plane(&plane, &mut out);
            literal.insert(0, (literal_count - 1) as u8);
            literal.extend([0xff, 7, 0, 7, 0xff, 9, 1, 9, 9]);
            assert_eq!(out, literal);
        }
    }

    #[test]
    fn rle_preserves_an_odd_tail_in_the_low_plane() {
        let bytes = [7; 263];
        let body = compress_fast(&bytes);
        let expected = [RLE_MAGIC, 5, 0, 0, 0, 0xff, 7, 1, 7, 7, 0xff, 7, 0, 7];
        assert_eq!(body, expected);
        assert_eq!(decompress_any(&expected, bytes.len()).unwrap(), bytes);
    }

    #[test]
    fn tile_zlib_matches_the_existing_zlib_size_and_stream_checks() {
        let bytes = [9; 512];
        let body = compress(&bytes, 1);
        let mut trailing = body.clone();
        trailing.extend_from_slice(&[0xaa, 0xbb]);
        let mut bad_checksum = body.clone();
        *bad_checksum.last_mut().unwrap() ^= 1;
        for stream in [
            body.as_slice(),
            &body[..body.len() / 2],
            trailing.as_slice(),
            bad_checksum.as_slice(),
        ] {
            for expect in [bytes.len() - 1, bytes.len(), bytes.len() + 1] {
                assert_eq!(decompress_any(stream, expect), decompress(stream, expect));
            }
        }
    }

    #[test]
    fn tile_encoder_reuses_discarded_zlib_output() {
        let flat = [7; 512];
        let patterned: Vec<u8> = (0..4096).map(|index| index as u8).collect();
        let mut encoder = TileCompressor::new(1);
        let fast = compress_fast(&flat);
        assert_eq!(encoder.encode_uncached(&flat), fast);
        let buffer = encoder.zlib.as_mut().unwrap().get_mut();
        assert!(buffer.is_empty());
        assert!(buffer.capacity() > 0);
        let allocation = buffer.as_ptr();
        assert_eq!(encoder.encode_uncached(&flat), fast);
        assert_eq!(encoder.zlib.as_mut().unwrap().get_mut().as_ptr(), allocation);

        let encoded = encoder.encode(&patterned);
        assert_eq!(encoded, compress(&patterned, 1));
        assert_eq!(decompress_any(&encoded, patterned.len()).unwrap(), patterned);
        assert_eq!(encoder.encode_uncached(&flat), fast);
    }

    #[test]
    fn zlib_tiles_are_independent_within_a_payload() {
        let first = [9; 512];
        let second = [29; 1024];
        let mut payload = compress(&first, 1);
        let split = payload.len();
        payload.extend_from_slice(&compress(&second, 1));
        let ranges = [Ok((0..split, first.len())), Ok((split..payload.len(), second.len()))];
        let mut decoder = TileDecoder::default();
        decoder.stage_tiles(&payload, ranges.into_iter()).unwrap();
        assert_eq!(
            decoder.tiles(&payload).collect::<Vec<_>>(),
            [first.as_slice(), second.as_slice()]
        );
    }
}

/// 把 RGB565 块贴回 BGRA 整帧缓冲
///
/// **位扩展必须与 `assembler::rgb565_to_bgra` 完全一致**。
/// 早期两处写法不同：
///   这里     r5 → (r5 << 3) | (r5 >> 3)
///   整帧路径 r5 → (r5 << 3) | (r5 >> 2)
/// 结果同一个像素走「关键帧」和走「脏块」会显示成不同颜色，
/// 差值小到肉眼不注意，但截图对比会露出（实测红通道差 3）。
/// 现在统一成「高位补低位」的标准写法，两边共用同一段逻辑。
#[inline]
fn expand565(v: u16) -> (u8, u8, u8) {
    let r5 = ((v >> 11) & 0x1F) as u8;
    let g6 = ((v >> 5) & 0x3F) as u8;
    let b5 = (v & 0x1F) as u8;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);
    (b, g, r)
}

/// 供 assembler 复用的公开版本，确保两条路径的位扩展完全一致
#[inline]
pub fn expand565_pub(v: u16) -> (u8, u8, u8) {
    expand565(v)
}

pub fn blit_tile_rgb565(
    dst: &mut [u8],
    stride: usize,
    fx: usize,
    fy: usize,
    fw: usize,
    fh: usize,
    tile: &[u8],
) -> Result<(), String> {
    let (src_line, src_size) = fw
        .checked_mul(2)
        .and_then(|line| line.checked_mul(fh).map(|size| (line, size)))
        .ok_or("RGB565 tile size overflow")?;
    if tile.len() < src_size {
        return Err(format!(
            "tile data too short: need {src_size} got {}",
            tile.len()
        ));
    }
    if src_size == 0 {
        return Ok(());
    }
    let dst_line = src_line.checked_mul(2).ok_or("RGB565 tile stride overflow")?;
    let start = fx
        .checked_mul(4)
        .and_then(|x| fy.checked_mul(stride)?.checked_add(x))
        .ok_or("RGB565 tile offset overflow")?;
    let end = (fh - 1)
        .checked_mul(stride)
        .and_then(|last_row| start.checked_add(last_row)?.checked_add(dst_line))
        .filter(|&end| end <= dst.len())
        .ok_or("RGB565 tile exceeds the canvas")?;
    // Validate the whole tile once so the row loop can expand pixels in pairs.
    let dst = &mut dst[start..end];
    for (y, src) in tile[..src_size].chunks_exact(src_line).enumerate() {
        let offset = y * stride;
        let (src, _) = src.as_chunks::<2>();
        let (dst, _) = dst[offset..offset + dst_line].as_chunks_mut::<4>();
        for (&pixel, bgra) in src.iter().zip(dst) {
            let (b, g, r) = expand565(u16::from_le_bytes(pixel));
            *bgra = [b, g, r, 255];
        }
    }
    Ok(())
}

pub type TileBounds = (usize, usize, usize, usize);

fn tile_at(column: usize, row: usize, tile: usize, w: usize, h: usize) -> TileBounds {
    let x = column * tile;
    let y = row * tile;
    (x, y, tile.min(w - x), tile.min(h - y))
}

fn pixels_changed(prev: &[u8], cur: &[u8], stride: usize, (x, y, w, h): TileBounds) -> bool {
    (y..y + h).any(|row| {
        let start = row * stride + x * 4;
        let end = start + w * 4;
        end <= prev.len() && prev[start..end] != cur[start..end]
    })
}

/// Keep smaller tiles only if they cover fewer pixels without adding tiles.
pub fn refine_dirty_tiles(
    previous: &[u8],
    current: &[u8],
    stride: usize,
    coarse: &[TileBounds],
    tile: usize,
) -> Option<Vec<TileBounds>> {
    if tile == 0 || previous.len() != current.len() {
        return None;
    }
    let mut refined = Vec::with_capacity(coarse.len());
    let mut shrunk = false;
    for &(x, y, width, height) in coarse {
        let mut area = 0;
        for dy in (0..height).step_by(tile) {
            for dx in (0..width).step_by(tile) {
                let w = tile.min(width - dx);
                let h = tile.min(height - dy);
                let bounds = (x + dx, y + dy, w, h);
                if pixels_changed(previous, current, stride, bounds) {
                    if refined.len() == coarse.len() {
                        return None;
                    }
                    refined.push(bounds);
                    area += w * h;
                }
            }
        }
        shrunk |= area < width * height;
    }
    shrunk.then_some(refined)
}

/// Compare two frames and report changed tiles in row order.
pub fn detect_dirty_tiles(
    prev: &[u8],
    cur: &[u8],
    stride: usize,
    w: usize,
    h: usize,
    tile: usize,
) -> Vec<TileBounds> {
    let columns = w.div_ceil(tile);
    let resized = prev.len() != cur.len();
    (0..h.div_ceil(tile))
        .flat_map(|row| (0..columns).map(move |column| tile_at(column, row, tile, w, h)))
        .filter(|&bounds| resized || pixels_changed(prev, cur, stride, bounds))
        .collect()
}

/// Compare tiles intersecting capture damage relative to `prev`. Regions are
/// exclusive at the right and bottom edges and may overlap or cross the screen.
pub fn detect_dirty_tiles_in_regions(
    prev: &[u8],
    cur: &[u8],
    stride: usize,
    w: usize,
    h: usize,
    tile: usize,
    regions: &[[i32; 4]],
) -> Vec<TileBounds> {
    if prev.len() != cur.len() {
        return detect_dirty_tiles(prev, cur, stride, w, h, tile);
    }
    let columns = w.div_ceil(tile);
    let mut candidates = vec![false; columns * h.div_ceil(tile)];
    let clip = |edge: i32, size| (edge.max(0) as usize).min(size);
    for &[left, top, right, bottom] in regions {
        let (left, right) = (clip(left, w), clip(right, w));
        let (top, bottom) = (clip(top, h), clip(bottom, h));
        if left >= right || top >= bottom {
            continue;
        }
        for row in top / tile..bottom.div_ceil(tile) {
            let first = row * columns + left / tile;
            let end = row * columns + right.div_ceil(tile);
            candidates[first..end].fill(true);
        }
    }
    candidates
        .into_iter()
        .enumerate()
        .filter(|&(_, candidate)| candidate)
        .map(|(index, _)| tile_at(index % columns, index / columns, tile, w, h))
        .filter(|&bounds| pixels_changed(prev, cur, stride, bounds))
        .collect()
}

/// 把整帧图像按 chunk_size 切块
pub fn split_chunks(data: &[u8], chunk_size: usize) -> Vec<&[u8]> {
    data.chunks(chunk_size.max(1024)).collect()
}

pub fn verify_frame(data: &[u8], expect_crc: u32) -> bool {
    crc32(data) == expect_crc
}

/// Encode a complete screen frame as zlib, compatible with the existing decoder.
pub fn compress_frame(data: &[u8], level: u32) -> Vec<u8> {
    compress_frame_bounded(data, level, usize::MAX).unwrap_or_else(|| compress(data, level))
}

/// Stop deflating as soon as the frame cannot fit. One spare byte allows
/// the compressor to signal completion when the payload exactly fits.
pub fn compress_frame_bounded(data: &[u8], level: u32, limit: usize) -> Option<Vec<u8>> {
    if limit == 0 { return None; }
    let capacity = zlib_rs::compress_bound(data.len()).min(limit.saturating_add(1));
    let mut encoded = vec![0; capacity];
    let config = zlib_rs::DeflateConfig {
        level: level.min(9) as i32,
        ..Default::default()
    };
    let (compressed, status) = zlib_rs::compress_slice(&mut encoded, data, config);
    let len = compressed.len();
    if status != zlib_rs::ReturnCode::Ok || len > limit {
        return None;
    }
    encoded.truncate(len);
    Some(encoded)
}

pub fn compress(data: &[u8], level: u32) -> Vec<u8> {
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut e = ZlibEncoder::new(Vec::new(), Compression::new(level.clamp(0, 9)));
    if e.write_all(data).is_err() {
        return data.to_vec();
    }
    e.finish().unwrap_or_else(|_| data.to_vec())
}

pub fn decompress(data: &[u8], expect: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(expect);
    read_zlib(flate2::read::ZlibDecoder::new(data), expect, &mut out)?;
    Ok(out)
}

fn read_zlib(decoder: impl Read, expect: usize, out: &mut Vec<u8>) -> Result<(), String> {
    let start = out.len();
    out.reserve(expect);
    let mut d = decoder.take(expect.saturating_add(1) as u64);
    d.read_to_end(out).map_err(|e| e.to_string())?;
    if out.len() - start != expect {
        return Err("zlib 解压尺寸不符".into());
    }
    Ok(())
}

/// 变化矩形（保留给统计/调试用）
pub fn diff_rect(
    a: &[u8],
    b: &[u8],
    width: usize,
    height: usize,
    bpp: usize,
) -> Option<(usize, usize, usize, usize)> {
    if a.len() != b.len() || a.len() < width * height * bpp {
        return None;
    }
    let row_bytes = width * bpp;
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;
    for y in 0..height {
        let off = y * row_bytes;
        if a[off..off + row_bytes] != b[off..off + row_bytes] {
            found = true;
            if y < min_y {
                min_y = y;
            }
            max_y = y;
            for x in 0..width {
                let p = off + x * bpp;
                if a[p..p + bpp] != b[p..p + bpp] {
                    if x < min_x {
                        min_x = x;
                    }
                    if x > max_x {
                        max_x = x;
                    }
                }
            }
        }
    }
    if !found {
        return None;
    }
    Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}
