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

pub const FMT_BGRA: u8 = 0;
pub const FMT_RGB565: u8 = 1;

pub const TILE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMode {
    /// 整帧原始（关键帧、分辨率变化时）
    Full = 0,
    /// 脏块增量
    Tiles = 1,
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
    /// 0=整帧 1=脏块
    pub mode: u8,
    /// tile 边长
    pub tile: u16,
    /// 脏块数量（mode=1 时有效）
    pub tile_count: u16,
}

impl FrameBegin {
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
/// 逐行处理：每行先算出源/目的起始偏移，行内只做 `x*4` 与 `x*2` 的线性步进，
/// 避免在内层循环里反复乘 stride。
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
        // 源数据不足（分辨率刚变化）时停在该行，不越界
        if src_row + fw * 4 > src.len() {
            break;
        }
        for x in 0..fw {
            let p = src_row + x * 4;
            let v = bgr_to_565(src[p], src[p + 1], src[p + 2]);
            out[dst_row + x * 2] = (v & 0xFF) as u8;
            out[dst_row + x * 2 + 1] = (v >> 8) as u8;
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
fn rle_encode_plane(src: &[u8], out: &mut Vec<u8>) {
    let mut i = 0usize;
    let n = src.len();
    while i < n {
        // 找当前行程长度（上限 MAX_RUN，超过就下一轮继续）
        let mut run = 1usize;
        while i + run < n && src[i + run] == src[i] && run < MAX_RUN {
            run += 1;
        }
        if run >= 3 {
            out.push(0x80 + (run - 3) as u8);
            out.push(src[i]);
            i += run;
        } else {
            // 收集字面量，直到遇到足够长的行程
            let start = i;
            let mut lit = 0usize;
            while i < n && lit < 0x80 {
                let mut r = 1usize;
                while i + r < n && src[i + r] == src[i] && r < MAX_RUN {
                    r += 1;
                }
                if r >= 3 {
                    break;
                }
                let take = r.min(0x80 - lit);
                i += take;
                lit += take;
            }
            let count = i - start;
            if count == 0 {
                // 理论上不会到这里，兜底前进一步避免死循环
                out.push(0);
                out.push(src[i]);
                i += 1;
                continue;
            }
            out.push((count - 1) as u8);
            out.extend_from_slice(&src[start..i]);
        }
    }
}

fn rle_decode_plane(src: &[u8], expect: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(expect);
    let mut i = 0;
    while i < src.len() {
        let ctl = src[i];
        i += 1;
        if ctl < 0x80 {
            let count = ctl as usize + 1;
            if count > expect - out.len() || count > src.len() - i {
                return Err("RLE 字面块尺寸错误".into());
            }
            out.extend_from_slice(&src[i..i + count]);
            i += count;
        } else {
            let count = (ctl - 0x80) as usize + 3;
            if count > expect - out.len() || i == src.len() {
                return Err("RLE 游程尺寸错误".into());
            }
            out.resize(out.len() + count, src[i]);
            i += 1;
        }
    }
    if out.len() != expect {
        return Err("RLE 解压尺寸不符".into());
    }
    Ok(out)
}

/// 脏块快压缩：拆高低字节平面 + RLE
///
/// 输出格式（首字节是格式标记，解压端据此判断）：
///   * `RLE_MAGIC (0x7E)` + lo_len(u32) + lo + hi  —— RLE 压缩
///   * `RAW_MAGIC (0x01)` + 原始字节                —— 压缩不划算时原样带上
///
/// 为什么不能"压不小就直接返回原始数据"：
///   那样解压端只能靠启发式判断（"长度等于期望就是原始"），
///   而 RLE 压缩后的数据也可能刚好等于期望长度；
///   反过来，原始 RGB565 数据的首字节完全可能正好是 0x7E，
///   于是被误判成 RLE 头，解出来一堆垃圾 —— 这是实测踩到的真 bug。
///   显式标记一个字节，代价 1 字节，彻底消除歧义。
pub fn compress_fast(data: &[u8]) -> Vec<u8> {
    let px = data.len() / 2;
    // 拆平面
    let mut lo = Vec::with_capacity(px);
    let mut hi = Vec::with_capacity(px + 1);
    for i in 0..px {
        lo.push(data[i * 2]);
        hi.push(data[i * 2 + 1]);
    }
    // 奇数长度：最后一个字节只属于 lo，也必须保留，
    // 否则 108p 以下的奇数尺寸块会丢尾字节，解出来末像素变成黑点。
    if data.len() % 2 == 1 {
        lo.push(data[data.len() - 1]);
    }
    let mut body_lo = Vec::with_capacity(px / 2);
    let mut body_hi = Vec::with_capacity(px / 2);
    rle_encode_plane(&lo, &mut body_lo);
    rle_encode_plane(&hi, &mut body_hi);

    let total = 5 + body_lo.len() + body_hi.len();
    if total >= data.len() {
        // 压不小：带 RAW 标记原样返回
        let mut out = Vec::with_capacity(1 + data.len());
        out.push(RAW_MAGIC);
        out.extend_from_slice(data);
        return out;
    }
    let mut out = Vec::with_capacity(total);
    out.push(RLE_MAGIC);
    out.extend_from_slice(&(body_lo.len() as u32).to_le_bytes());
    out.extend_from_slice(&body_lo);
    out.extend_from_slice(&body_hi);
    out
}

/// 多线程并行编码一组脏块
///
/// 为什么需要：60fps 的帧预算是 16.7ms。1080p 单线程 RLE 在所有脏块上
/// 要 3-7ms —— 表面上够，但那是"整屏都在变"的极端情况；
/// 4K 一次要 7-24ms，单线程直接超预算。
///
/// 分块是天然并行的：每个 64×64 块独立编解码，块之间零依赖。
/// 这里按块数均分给若干线程，线程数取 CPU 核数的一半上限 8 ——
/// 采集线程自己也要 CPU，开满反而互相抢。
///
/// 小批量不值得开线程（线程启动开销约 30-60μs），阈值设为 8 块。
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
    let encode = |data: &[u8]| {
        let fast = compress_fast(data);
        if zlib_level == 0 {
            return fast;
        }
        let tight = compress(data, zlib_level);
        // A body of the uncompressed length is reserved for legacy raw tiles.
        if tight.len() < data.len() && tight.len() < fast.len() {
            tight
        } else {
            fast
        }
    };
    let n = strips.len();
    if n == 0 {
        return Vec::new();
    }
    if n < 8 || max_threads <= 1 {
        return strips.iter().map(|(d, _)| encode(d)).collect();
    }

    let threads = max_threads.min(n).max(1);
    let per = n.div_ceil(threads);
    let mut results: Vec<Vec<u8>> = vec![Vec::new(); n];

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        // 用 chunks_mut 把结果切片交给各线程，天然无数据竞争
        for (chunk_idx, out_chunk) in results.chunks_mut(per).enumerate() {
            let base = chunk_idx * per;
            let part = &strips[base..base + out_chunk.len()];
            handles.push(scope.spawn(move || {
                for (i, (d, _)) in part.iter().enumerate() {
                    out_chunk[i] = encode(d);
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    });
    results
}

/// 解 fast 格式；按首字节的显式标记分派
fn decompress_fast(data: &[u8], expect: usize) -> Result<Vec<u8>, String> {
    if data.first() == Some(&RAW_MAGIC) {
        return if data.len() - 1 == expect {
            Ok(data[1..].to_vec())
        } else {
            Err("RAW 尺寸不符".into())
        };
    }
    let header = data.get(1..5).ok_or("RLE 头不完整")?;
    let lo_len = u32::from_le_bytes(header.try_into().unwrap()) as usize;
    let (lo_data, hi_data) = data[5..]
        .split_at_checked(lo_len)
        .ok_or("RLE 平面长度错误")?;
    let lo = rle_decode_plane(lo_data, expect.div_ceil(2))?;
    let hi = rle_decode_plane(hi_data, expect / 2)?;
    let mut out = Vec::with_capacity(expect);
    for (&l, &h) in lo.iter().zip(&hi) {
        out.extend_from_slice(&[l, h]);
    }
    if lo.len() > hi.len() {
        out.push(lo[hi.len()]);
    }
    Ok(out)
}

/// 统一解压入口：自动识别 zlib / RLE / RAW / 无标记原始
///
/// 判定顺序（很重要）：
///   1. 长度恰好等于期望 → 老版本的无标记原始数据，直接返回
///   2. 带 RAW_MAGIC / RLE_MAGIC → 新格式
///   3. 其余 → 按 zlib 解（0x78 开头）
pub fn decompress_any(data: &[u8], expect: usize) -> Result<Vec<u8>, String> {
    if data.len() == expect {
        return Ok(data.to_vec());
    }
    match data.first() {
        Some(&RAW_MAGIC) | Some(&RLE_MAGIC) => decompress_fast(data, expect),
        _ => decompress(data, expect),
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
    if tile.len() < fw * fh * 2 {
        return Err(format!(
            "tile data too short: need {} got {}",
            fw * fh * 2,
            tile.len()
        ));
    }
    for y in 0..fh {
        let row = (fy + y) * stride + fx * 4;
        for x in 0..fw {
            let ti = (y * fw + x) * 2;
            let v = u16::from_le_bytes([tile[ti], tile[ti + 1]]);
            let (b, g, r) = expand565(v);
            let p = row + x * 4;
            if p + 3 >= dst.len() {
                return Err(format!("贴块越界: p={p} dst={}", dst.len()));
            }
            dst[p] = b;
            dst[p + 1] = g;
            dst[p + 2] = r;
            dst[p + 3] = 255;
        }
    }
    Ok(())
}

type TileBounds = (usize, usize, usize, usize);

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
    let mut encoded = vec![0; zlib_rs::compress_bound(data.len())];
    let config = zlib_rs::DeflateConfig {
        level: level.min(9) as i32,
        ..Default::default()
    };
    let (compressed, status) = zlib_rs::compress_slice(&mut encoded, data, config);
    let len = compressed.len();
    if status != zlib_rs::ReturnCode::Ok {
        return compress(data, level);
    }
    encoded.truncate(len);
    encoded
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
    use flate2::read::ZlibDecoder;
    use std::io::Read;
    let mut d = ZlibDecoder::new(data).take(expect.saturating_add(1) as u64);
    let mut out = Vec::with_capacity(expect);
    d.read_to_end(&mut out).map_err(|e| e.to_string())?;
    if out.len() != expect {
        return Err("zlib 解压尺寸不符".into());
    }
    Ok(out)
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
