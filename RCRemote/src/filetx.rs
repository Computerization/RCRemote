//! 文件传输（双向）
//!
//! 安全要点（修复点）：
//! * 接收端做**路径净化**：只保留最后一级文件名，剥离任何目录成分
//! * 落地前二次校验规范化路径必须仍在目标目录内，杜绝 `..\` 穿越与绝对路径
//! * 处理 Windows 保留名（CON/NUL/COM1…）与非法字符
//! * 按 TCP 顺序分块写盘；校验声明大小与 CRC，取消或失败删除未完成文件
//! * token-bucket 限速，避免挤占画面带宽

use crate::net::Conn;
use crate::proto::*;
use crate::util;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub const FILE_CHUNK: usize = 128 * 1024;

#[derive(Clone, Debug)]
pub struct Offer {
    pub name: String,
    pub size: u64,
    pub crc: u32,
}

/// 路径净化：只保留最后一级文件名，去掉任何目录成分与非法字符
pub fn sanitize_filename(name: &str) -> String {
    // 同时处理 / 和 \，Windows 上 Path::file_name 对两者都能正确拆分
    let unified = name.replace('\\', "/");
    let base = unified
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("unnamed");

    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();

    // 去掉首尾的点与空格（Windows 会静默截断，可能造成同名覆盖）
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ').to_string();
    let trimmed = if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed
    };

    // Windows 保留设备名
    let stem_upper = trimmed.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&stem_upper.as_str())
        || ["COM", "LPT"].iter().any(|p| stem_upper.strip_prefix(p).is_some_and(|n| matches!(n, "¹" | "²" | "³")))
    {
        format!("_{trimmed}")
    } else {
        trimmed
    }
}

/// 解析落地路径：确保最终路径一定位于 dest_dir 之内
pub fn resolve_dest(dest_dir: &Path, name: &str) -> Result<PathBuf, String> {
    let safe = sanitize_filename(name);
    std::fs::create_dir_all(dest_dir).map_err(|e| format!("创建目录失败: {e}"))?;
    let dest_abs = dest_dir
        .canonicalize()
        .unwrap_or_else(|_| dest_dir.to_path_buf());
    let full = dest_abs.join(&safe);

    // 二次校验：父目录规范化后必须仍在 dest_abs 内
    if let Some(parent) = full.parent() {
        let cp = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        if !cp.starts_with(&dest_abs) {
            return Err(format!("拒绝写入越界路径: {}", full.display()));
        }
    }
    // 文件名本身不得再带分隔符
    if let Some(f) = full.file_name() {
        let fs = f.to_string_lossy();
        if fs.contains('/') || fs.contains('\\') || fs == ".." {
            return Err(format!("非法文件名: {fs}"));
        }
    }
    Ok(full)
}

/// 计算文件大小与滚动 CRC（分块读，避免大文件吃内存）
pub fn file_crc(path: &Path) -> std::io::Result<(u64, u32)> {
    checksum(&mut File::open(path)?)
}

pub fn read_chunk(reader: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    read_chunk_until(reader, buffer, || false)
}

/// Fills a wire chunk across short reads, checking cancellation between read calls.
pub fn read_chunk_until(
    reader: &mut impl Read,
    buffer: &mut [u8],
    cancelled: impl Fn() -> bool,
) -> io::Result<usize> {
    check_cancelled(&cancelled)?;
    let mut read = 0;
    while read < buffer.len() {
        let result = reader.read(&mut buffer[read..]);
        check_cancelled(&cancelled)?;
        match result {
            Ok(0) => break,
            Ok(amount) => read += amount,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {},
            Err(error) => return Err(error),
        }
    }
    Ok(read)
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "file transfer cancelled",
        ));
    }
    Ok(())
}

/// Updates the wire CRC with exactly one chunk.
pub fn roll_crc(acc: u32, chunk: &[u8]) -> u32 {
    acc.rotate_left(5) ^ util::crc32(chunk)
}

pub fn checksum(reader: &mut impl Read) -> std::io::Result<(u64, u32)> {
    checksum_until(reader, || false)
}

pub fn checksum_until(reader: &mut impl Read, cancelled: impl Fn() -> bool) -> std::io::Result<(u64, u32)> {
    checksum_with_progress(reader, cancelled, |_| Ok(()))
}

/// Reports cumulative bytes checksummed, starting at zero before the first read.
/// An error from the observer stops the scan.
pub fn checksum_with_progress(
    reader: &mut impl Read,
    cancelled: impl Fn() -> bool,
    progress: impl FnMut(u64) -> std::io::Result<()>,
) -> std::io::Result<(u64, u32)> {
    checksum_with_buffer(reader, &mut vec![0; FILE_CHUNK], cancelled, progress)
}

/// The rolling CRC depends on chunk boundaries. Supply the same buffer size used for sending.
pub fn checksum_with_buffer(
    reader: &mut impl Read,
    buffer: &mut [u8],
    cancelled: impl Fn() -> bool,
    mut progress: impl FnMut(u64) -> std::io::Result<()>,
) -> std::io::Result<(u64, u32)> {
    if buffer.is_empty() || buffer.len() > FILE_CHUNK {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    check_cancelled(&cancelled)?;
    progress(0)?;

    let mut total = 0;
    let mut acc = 0u32;
    loop {
        let n = read_chunk_until(reader, buffer, &cancelled)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        acc = roll_crc(acc, &buffer[..n]);
        progress(total)?;
    }
    Ok((total, acc))
}

pub fn send_file(
    conn: &Arc<Mutex<Conn>>,
    src: &Path,
    limiter: &util::RateLimiter,
    cancel: &AtomicBool,
) -> Result<u64, String> {
    let mut f = File::open(src).map_err(|e| format!("打开源文件失败: {e}"))?;
    let name = sanitize_filename(
        &src.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unnamed".into()),
    );
    let is_cancelled = || cancel.load(Ordering::Acquire);
    let read_error = |error: io::Error| {
        if is_cancelled() {
            "已取消".into()
        } else {
            error.to_string()
        }
    };
    let mut buf = vec![0; FILE_CHUNK];
    let (size, crc) = checksum_with_buffer(&mut f, &mut buf, is_cancelled, |_| Ok(()))
        .map_err(read_error)?;
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    check_cancelled(&is_cancelled).map_err(read_error)?;

    {
        let mut w = Writer::new();
        w.str(&name);
        w.u64(size);
        w.u32(crc);
        conn.lock()
            .unwrap()
            .send(&Frame::new(MsgType::FileOffer, 0, w.finish()))
            .map_err(|e| e.to_string())?;
    }

    let abort = |reason: String| {
        let _ = conn
            .lock()
            .unwrap()
            .send(&Frame::new(MsgType::FileCancel, 0, Vec::new()));
        reason
    };
    let mut sent = 0u64;
    let mut sent_crc = 0;
    let mut seq = 0u32;
    loop {
        let n = read_chunk_until(&mut f, &mut buf, is_cancelled)
            .map_err(|error| abort(read_error(error)))?;
        if n as u64 != (size - sent).min(FILE_CHUNK as u64) {
            return Err(abort("源文件大小已更改".into()));
        }
        if n == 0 {
            break;
        }
        let wait = limiter.acquire(n as u64);
        if wait > 0 {
            std::thread::sleep(std::time::Duration::from_millis(wait.min(200)));
        }
        sent_crc = roll_crc(sent_crc, &buf[..n]);
        check_cancelled(&is_cancelled).map_err(|error| abort(read_error(error)))?;
        let mut w = Writer {
            buf: Vec::with_capacity(4 + n),
        };
        w.u32(seq);
        w.bytes(&buf[..n]);
        conn.lock()
            .unwrap()
            .send(&Frame::new(MsgType::FileChunk, seq, w.finish()))
            .map_err(|e| e.to_string())?;
        sent += n as u64;
        seq = seq.wrapping_add(1);
    }

    if sent_crc != crc {
        return Err(abort("源文件内容已更改".into()));
    }
    check_cancelled(&is_cancelled).map_err(|error| abort(read_error(error)))?;
    let mut w = Writer::new();
    w.u64(sent);
    w.u32(crc);
    conn.lock()
        .unwrap()
        .send(&Frame::new(MsgType::FileDone, seq, w.finish()))
        .map_err(|e| e.to_string())?;
    Ok(sent)
}

pub struct RecvState {
    file: Option<File>,
    path: PathBuf,
    expect: u64,
    written: u64,
    next: u32,
    expected_crc: u32,
    crc: u32,
    receive_dir: PathBuf,
}

impl RecvState {
    pub fn new(receive_dir: PathBuf) -> Self {
        Self { file: None, path: PathBuf::new(), expect: 0, written: 0, next: 0, expected_crc: 0, crc: 0, receive_dir }
    }

    pub fn begin(&mut self, payload: &[u8]) -> Result<(String, u64), String> {
        self.begin_at(payload, None)
    }

    /// Keep the offered name separate from the incomplete file on disk.
    pub fn begin_staged(&mut self, payload: &[u8]) -> Result<(String, u64), String> {
        self.begin_at(payload, Some(&format!("RCRemote-{}.part", crate::crypto::gen_token())))
    }

    fn begin_at(&mut self, payload: &[u8], temporary: Option<&str>) -> Result<(String, u64), String> {
        if self.file.is_some() {
            return Err("已有文件正在接收".into());
        }
        let mut r = Reader::new(payload);
        let name = r.str()?;
        let size = r.u64()?;
        let crc = r.u32()?;
        let path = resolve_dest(&self.receive_dir, temporary.unwrap_or(&name))?;
        // create_new 不会跟随已有末级链接，也不会覆盖同名文件。
        let file = OpenOptions::new().write(true).create_new(true).open(&path)
            .map_err(|e| format!("创建接收文件失败（同名文件不会覆盖）: {e}"))?;
        self.file = Some(file);
        self.path = path;
        self.expect = size;
        self.written = 0;
        self.next = 0;
        self.expected_crc = crc;
        self.crc = 0;
        Ok((sanitize_filename(&name), size))
    }

    pub fn write_chunk(&mut self, payload: &[u8]) -> Result<usize, String> {
        let mut r = Reader::new(payload);
        let seq = r.u32()?;
        let file = self.file.as_mut().ok_or("未收到 FileOffer")?;
        let data = r.rest();
        if seq != self.next || data.is_empty() || data.len() > FILE_CHUNK
            || data.len() as u64 > self.expect - self.written
        {
            return Err("文件块序号或大小不符".into());
        }
        file.write_all(data).map_err(|e| e.to_string())?;
        self.written += data.len() as u64;
        self.next = self.next.wrapping_add(1);
        self.crc = roll_crc(self.crc, data);
        Ok(data.len())
    }

    pub fn finish(&mut self, payload: &[u8]) -> Result<PathBuf, String> {
        let outcome = (|| {
            let file = self.file.as_mut().ok_or("未收到 FileOffer")?;
            let mut r = Reader::new(payload);
            if r.u64()? != self.expect || self.written != self.expect
                || r.u32()? != self.expected_crc || self.crc != self.expected_crc
            {
                return Err("文件大小或 CRC 不符".into());
            }
            file.flush().map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = outcome {
            self.cancel();
            return Err(e);
        }
        self.file = None;
        Ok(std::mem::take(&mut self.path))
    }

    pub fn cancel(&mut self) {
        let _ = self.cancel_checked();
    }

    pub fn cancel_checked(&mut self) -> std::io::Result<()> {
        if let Some(file) = self.file.take() {
            drop(file);
            match std::fs::remove_file(std::mem::take(&mut self.path)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }
}

impl Drop for RecvState {
    fn drop(&mut self) { self.cancel(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct ShortReader<'a> {
        remaining: &'a [u8],
        calls: &'a Cell<usize>,
    }

    impl Read for ShortReader<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.calls.set(self.calls.get() + 1);
            if self.calls.get() % 2 == 1 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let limit = buffer.len().min(4096);
            self.remaining.read(&mut buffer[..limit])
        }
    }

    #[test]
    fn checksum_keeps_legacy_chunk_boundaries_across_short_reads_and_interrupts() {
        let bytes: Vec<_> = (0..FILE_CHUNK + 7).map(|i| (i % 251) as u8).collect();
        let (full, tail) = bytes.split_at(FILE_CHUNK);
        let expected = util::crc32(full).rotate_left(5) ^ util::crc32(tail);
        let calls = Cell::new(0);
        let mut reader = ShortReader {
            remaining: &bytes,
            calls: &calls,
        };
        assert_eq!(
            checksum(&mut reader).unwrap(),
            (bytes.len() as u64, expected)
        );
    }

    #[test]
    fn checksum_cancels_during_a_wire_chunk() {
        let bytes = [0x5a; 8192];
        for stop_after in [1, 2] {
            let calls = Cell::new(0);
            let mut reader = ShortReader {
                remaining: &bytes,
                calls: &calls,
            };
            let mut reports = Vec::new();
            let error = checksum_with_progress(
                &mut reader,
                || calls.get() >= stop_after,
                |checked| {
                    reports.push(checked);
                    Ok(())
                },
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(calls.get(), stop_after);
            assert_eq!(
                reader.remaining.len(),
                bytes.len() - (stop_after - 1) * 4096
            );
            assert_eq!(reports, [0]);
        }
    }
}
