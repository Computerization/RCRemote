//! UAC 同意提示、锁屏 / 登录界面、Ctrl+Alt+Del 画面等 Winlogon 安全桌面的远程
//! 显示与输入 —— GUI 进程侧的客户端与线协议。
//!
//! 背景：这些系统界面运行在独立的 "Winlogon" 安全桌面上。普通用户进程既抓不到
//! 它的画面，也向它发送不了输入 —— 这是 Windows 的设计。所以本功能拆成两半：
//!   * `secure_service`（SYSTEM 服务）按会话拉起 `secure_bridge`（SYSTEM，运行在
//!     用户会话里），由桥接进程附着到安全桌面抓屏、注入输入；
//!   * 本模块：运行在普通用户 GUI 进程里的客户端，通过本机命名管道取画面、发输入。
//!
//! 只要输入桌面是 Winlogon，桥接就持续回传画面（锁屏、解锁 / 登录、UAC、系统提示
//! 均在同一窗口内连续显示，主控端可以直接输入密码解锁或确认 UAC）。
//! Default 桌面只转发键鼠输入，普通画面、剪贴板和文件拖放继续由用户进程处理。
//!
//! 桥接端校验登记的客户端 SID、会话、映像路径和握手密钥。密钥可由 SYSTEM、
//! Administrators 和登记的 SID 读取，登记 SID 的权限仅限读取。客户端校验管道
//! 由 SYSTEM 所有且服务端处于同一会话。
//!
//! 线协议 v4 使用小端编码，每条消息为 `[u32 长度][u8 类型][负载]`，长度含类型字节。
//! Desktop 消息公布提示框代次（0 表示关闭）与当前安全桌面的种类；输入消息携带
//! 相同代次。会话撤销使用普通 Key/Button 抬起消息，桥接在桌面结束或管道退出时
//! 清理仍持有的输入。

#![cfg(windows)]

use rcremote::input::{HeldInput, MouseMsg};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY, HANDLE, HLOCAL,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE,
    OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, GetNamedPipeServerSessionId, PeekNamedPipe};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
    SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::IO::{
    CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramData, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};

pub const SERVICE_NAME: &str = "RCRemoteSecureDesktop";
pub const PROTOCOL_VERSION: u32 = 4;
pub const KEY_LEN: usize = 32;
const SYSTEM_SID: &str = "S-1-5-18";
const RETRY_MIN: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(10);
const LOG_INTERVAL_SECS: u64 = 30;
static LAST_LOG_SECS: AtomicU64 = AtomicU64::new(0);

/// 桥接正在回传的 Winlogon 桌面种类。决定主控端的提示文案与输入策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecureKind {
    /// 未知的安全桌面（默认按锁屏 / 登录界面处理）。
    Unknown,
    /// UAC 同意提示（consent.exe）。
    Consent,
    /// 锁屏、登录界面、欢迎屏幕（LogonUI.exe）。
    Logon,
}

impl SecureKind {
    pub fn from_wire(kind: u8) -> Self {
        match kind {
            1 => Self::Consent,
            2 => Self::Logon,
            _ => Self::Unknown,
        }
    }

    pub(crate) fn to_wire(self) -> u8 {
        match self {
            Self::Consent => 1,
            Self::Logon => 2,
            Self::Unknown => 0,
        }
    }
}

// ---------------------------------------------------------------------------
// 线协议
// ---------------------------------------------------------------------------

pub mod wire {
    pub const HELLO: u8 = 1;
    pub const MOVE: u8 = 2;
    pub const BUTTON: u8 = 3;
    pub const WHEEL: u8 = 4;
    pub const KEY: u8 = 5;
    pub const UNICODE: u8 = 6;
    pub const PING: u8 = 7;
    pub const MACHINE_UPDATE: u8 = 8;
    pub const HELLO_ACK: u8 = 0x80;
    pub const DESKTOP: u8 = 0x81;
    pub const FRAME: u8 = 0x82;
    pub const PONG: u8 = 0x83;
    /// Default 桌面输入就绪；普通画面仍由 GUI 采集。
    pub const NORMAL_DESKTOP: u8 = 0x84;
    /// 一条消息（含长度前缀）的上限：8K 全屏 BGRA 也只有 ~132MB，这里按 64MB 截断。
    pub const MAX_MESSAGE_BYTES: usize = 64 << 20;
}

pub(crate) const MACHINE_UPDATE_CAPABILITY: &str = "machine-update";
// Reserved writer route for authenticated local maintenance, independent of input epochs.
const MAINTENANCE_ROUTE: u64 = u64::MAX;

#[derive(Debug, PartialEq)]
pub struct SecureFrame {
    pub origin: (i32, i32),
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    /// BGRA，自顶向下，每行 `stride` 字节。
    pub pixels: Vec<u8>,
}

impl SecureFrame {
    pub fn len(&self) -> usize {
        self.stride * self.height as usize
    }
}

/// 桥接 → 客户端 的消息。
#[derive(Debug, PartialEq)]
pub enum ToClient {
    HelloAck { ok: bool, reason: String },
    Desktop { epoch: u32, kind: SecureKind },
    NormalDesktop { epoch: u32 },
    Frame(SecureFrame),
    Pong,
}

/// 客户端 → 桥接 的消息。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToBridge<'a> {
    Hello {
        key: &'a [u8; KEY_LEN],
        pid: u32,
    },
    Move {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    Button {
        button: u8,
        down: bool,
    },
    Wheel {
        delta: i16,
        horizontal: bool,
    },
    Key {
        vk: u16,
        scancode: u16,
        extended: bool,
        down: bool,
    },
    Unicode(&'a [u16]),
    Ping,
}

fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}
fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// 编码成不含长度前缀的消息体（`[u8 类型][负载]`）。
pub fn encode(msg: ToBridge<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    match msg {
        ToBridge::Hello { key, pid } => {
            put_u8(&mut out, wire::HELLO);
            put_u32(&mut out, PROTOCOL_VERSION);
            out.extend_from_slice(key);
            put_u32(&mut out, pid);
        }
        ToBridge::Move { x, y, w, h } => {
            put_u8(&mut out, wire::MOVE);
            put_i32(&mut out, x);
            put_i32(&mut out, y);
            put_i32(&mut out, w);
            put_i32(&mut out, h);
        }
        ToBridge::Button { button, down } => {
            put_u8(&mut out, wire::BUTTON);
            put_u8(&mut out, button);
            put_u8(&mut out, u8::from(down));
        }
        ToBridge::Wheel { delta, horizontal } => {
            put_u8(&mut out, wire::WHEEL);
            out.extend_from_slice(&delta.to_le_bytes());
            put_u8(&mut out, u8::from(horizontal));
        }
        ToBridge::Key {
            vk,
            scancode,
            extended,
            down,
        } => {
            put_u8(&mut out, wire::KEY);
            put_u16(&mut out, vk);
            put_u16(&mut out, scancode);
            put_u8(&mut out, u8::from(extended));
            put_u8(&mut out, u8::from(down));
        }
        ToBridge::Unicode(units) => {
            put_u8(&mut out, wire::UNICODE);
            put_u32(&mut out, units.len() as u32);
            for unit in units {
                put_u16(&mut out, *unit);
            }
        }
        ToBridge::Ping => put_u8(&mut out, wire::PING),
    }
    out
}

/// 加上长度前缀，得到可直接写入管道的字节。
pub fn frame_message(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 4);
    put_u32(&mut out, body.len() as u32);
    out.extend_from_slice(body);
    out
}

pub struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    pub fn u8(&mut self) -> Result<u8, String> {
        let v = *self.buf.get(self.pos).ok_or("消息截断")?;
        self.pos += 1;
        Ok(v)
    }
    pub fn u16(&mut self) -> Result<u16, String> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }
    pub fn i16(&mut self) -> Result<i16, String> {
        Ok(self.u16()? as i16)
    }
    pub fn u32(&mut self) -> Result<u32, String> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
    pub fn i32(&mut self) -> Result<i32, String> {
        Ok(self.u32()? as i32)
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.remaining() < n {
            return Err(format!(
                "消息截断：需要 {n} 字节，只剩 {}",
                self.remaining()
            ));
        }
        let slice = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }
    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }
}

/// 解析桥接发来的消息体（不含长度前缀）。
pub fn decode(body: &[u8]) -> Result<ToClient, String> {
    let mut c = Cursor::new(body);
    let kind = c.u8()?;
    match kind {
        wire::NORMAL_DESKTOP => {
            let epoch = c.u32()?;
            if epoch == 0 || c.remaining() != 0 {
                return Err("普通桌面状态无效".into());
            }
            Ok(ToClient::NormalDesktop { epoch })
        }
        wire::HELLO_ACK => {
            let ok = c.u8()? == 1;
            let len = c.u32()? as usize;
            let bytes = c.take(len)?;
            let reason = String::from_utf8_lossy(bytes).into_owned();
            Ok(ToClient::HelloAck { ok, reason })
        }
        wire::DESKTOP => {
            let epoch = c.u32()?;
            // v2 bridge: no kind byte. Treat it as an unclassified secure desktop.
            let kind = match c.u8() {
                Ok(kind) => SecureKind::from_wire(kind),
                Err(_) if c.remaining() == 0 => SecureKind::Unknown,
                Err(error) => return Err(error),
            };
            if c.remaining() != 0 {
                return Err("桌面状态包含多余数据".into());
            }
            Ok(ToClient::Desktop { epoch, kind })
        }
        wire::FRAME => {
            let origin_x = c.i32()?;
            let origin_y = c.i32()?;
            let width = c.i32()?;
            let height = c.i32()?;
            let stride = c.u32()? as usize;
            if width <= 0
                || height <= 0
                || stride < width as usize * 4
                || stride > 1 << 20
                || height > 1 << 16
            {
                return Err(format!("画面几何非法: {width}x{height} stride {stride}"));
            }
            let pixels = c.take(stride * height as usize)?.to_vec();
            Ok(ToClient::Frame(SecureFrame {
                origin: (origin_x, origin_y),
                width,
                height,
                stride,
                pixels,
            }))
        }
        wire::PONG => Ok(ToClient::Pong),
        other => Err(format!("未知消息类型 {other}")),
    }
}

// ---------------------------------------------------------------------------
// 文件位置与配置
// ---------------------------------------------------------------------------

pub(crate) fn program_data_dir() -> Result<PathBuf, String> {
    let folder =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, HANDLE::default()) }
            .map_err(|e| format!("无法定位 ProgramData: {e}"))?;
    let path = unsafe { folder.to_string() };
    unsafe { CoTaskMemFree(Some(folder.0.cast())) };
    let path = path.map_err(|e| format!("无法读取 ProgramData 路径: {e}"))?;
    Ok(PathBuf::from(path).join("RCRemoteSecureDesktop"))
}

/// 服务 / 桥接进程共用的追加式日志（带时间戳，失败静默）。
pub fn log_line(message: &str) {
    use std::io::Write;
    let Ok(dir) = program_data_dir() else { return };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("secure-desktop.log"))
    {
        let _ = writeln!(file, "[{now}] {message}");
    }
}

pub(crate) const PIPE_CLIENT_ACCESS: u32 = 0x0012_019b;

fn system_owned_pipe(handle: HANDLE) -> bool {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut sid = PWSTR::null();
    unsafe {
        if GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .0 != 0
        {
            return false;
        }
        let trusted = ConvertSidToStringSidW(owner, &mut sid).is_ok()
            && sid.to_string().ok().as_deref() == Some(SYSTEM_SID);
        let _ = LocalFree(HLOCAL(sid.0.cast()));
        let _ = LocalFree(HLOCAL(descriptor.0));
        trusted
    }
}

pub fn pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\{SERVICE_NAME}-{session}")
}

/// 安装脚本写下的配置。
#[derive(Debug, Default, Clone)]
pub struct Config {
    /// 允许连接桥接的 GUI 可执行文件完整路径。
    pub client_path: Option<PathBuf>,
    /// 唯一允许连接桥接的用户 SID。
    pub user_sid: Option<String>,
}

impl Config {
    pub fn load() -> Result<Self, String> {
        let path = program_data_dir()?.join("secure-desktop.json");
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
        Ok(Self {
            client_path: json_string(&text, "client_path").map(PathBuf::from),
            user_sid: json_string(&text, "user_sid"),
        })
    }
}

pub fn read_key() -> Result<[u8; KEY_LEN], String> {
    let path = program_data_dir()?.join("secure-desktop.key");
    let bytes = std::fs::read(&path).map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    let key: [u8; KEY_LEN] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| format!("密钥长度应为 {KEY_LEN} 字节，实际 {}", bytes.len()))?;
    Ok(key)
}

/// 极简 JSON 字符串字段读取（配置文件只有两个扁平字段，不值得引入 serde）。
fn json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)? + needle.len();
    let rest = json[start..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

pub fn current_session_id() -> u32 {
    let mut session = 0u32;
    unsafe {
        let _ = ProcessIdToSessionId(std::process::id(), &mut session);
    }
    session
}

// ---------------------------------------------------------------------------
// 令牌 / SID 工具
// ---------------------------------------------------------------------------

pub fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn token_user_sid(token: HANDLE) -> Option<String> {
    unsafe {
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        if len == 0 {
            return None;
        }
        let mut buf = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut len,
        )
        .ok()?;
        let user = &*(buf.as_ptr().cast::<TOKEN_USER>());
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).ok()?;
        let sid = text.to_string().unwrap_or_default();
        LocalFree(HLOCAL(text.0.cast()));
        (!sid.is_empty()).then_some(sid)
    }
}

/// 进程主令牌的用户 SID；无权查询时返回 None。
pub fn process_user_sid(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(process);
        opened.ok()?;
        let sid = token_user_sid(token);
        let _ = CloseHandle(token);
        sid
    }
}

pub fn current_user_sid() -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let sid = token_user_sid(token);
        let _ = CloseHandle(token);
        sid
    }
}

/// 同一路径的规范化比较（去掉 8.3 短名 / `\\?\` 前缀差异，忽略大小写）。
pub fn same_path(a: &Path, b: &Path) -> bool {
    let canonical = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_lowercase()
    };
    canonical(a) == canonical(b)
}

// ---------------------------------------------------------------------------
// 管道 I/O
// ---------------------------------------------------------------------------

pub struct Pipe(pub HANDLE);

unsafe impl Send for Pipe {}

impl Drop for Pipe {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn win32_code(error: &windows::core::Error) -> u32 {
    (error.code().0 as u32) & 0xFFFF
}

const PIPE_IO_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn pipe_operation(
    handle: HANDLE,
    timeout: Option<Duration>,
    start: impl FnOnce(&mut OVERLAPPED) -> windows::core::Result<()>,
) -> windows::core::Result<u32> {
    let event = Pipe(unsafe { CreateEventW(None, true, false, None) }?);
    let mut operation = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    let mut transferred = 0;
    match start(&mut operation) {
        Ok(()) => unsafe { GetOverlappedResult(handle, &operation, &mut transferred, false) }?,
        Err(e) if win32_code(&e) == ERROR_IO_PENDING.0 => {
            if let Some(timeout) = timeout {
                let result = unsafe {
                    GetOverlappedResultEx(
                        handle,
                        &operation,
                        &mut transferred,
                        timeout.as_millis() as u32,
                        false,
                    )
                };
                if result.is_err() {
                    // The kernel must finish with the buffer and OVERLAPPED before either is dropped.
                    unsafe {
                        let _ = CancelIoEx(handle, Some(&operation));
                        let _ = GetOverlappedResult(handle, &operation, &mut transferred, true);
                    }
                }
                result?;
            } else {
                unsafe { GetOverlappedResult(handle, &operation, &mut transferred, true) }?;
            }
        }
        Err(e) => return Err(e),
    }
    Ok(transferred)
}

pub(crate) fn wait_for_message(handle: HANDLE) -> Result<bool, String> {
    let mut available = 0;
    unsafe { PeekNamedPipe(handle, None, 0, None, Some(&mut available), None) }
        .map_err(|e| format!("查询管道失败: {e}"))?;
    Ok(available != 0)
}

fn read_exact(handle: HANDLE, mut buf: &mut [u8], deadline: Instant) -> Result<(), String> {
    while !buf.is_empty() {
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .ok_or("读取管道超时")?;
        let got = pipe_operation(handle, Some(timeout), |operation| unsafe {
            ReadFile(handle, Some(buf), None, Some(operation))
        })
        .map_err(|e| format!("读取管道失败: {e}"))?;
        if got == 0 {
            return Err("管道已关闭".into());
        }
        buf = &mut buf[got as usize..];
    }
    Ok(())
}

pub fn write_all(handle: HANDLE, mut buf: &[u8]) -> Result<(), String> {
    let deadline = Instant::now() + PIPE_IO_TIMEOUT;
    while !buf.is_empty() {
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .ok_or("写入管道超时")?;
        let put = pipe_operation(handle, Some(timeout), |operation| unsafe {
            WriteFile(handle, Some(buf), None, Some(operation))
        })
        .map_err(|e| format!("写入管道失败: {e}"))?;
        if put == 0 {
            return Err("管道写入未取得进展".into());
        }
        buf = &buf[put as usize..];
    }
    Ok(())
}

/// 读取一条带长度前缀的消息体。
pub fn read_message(handle: HANDLE) -> Result<Vec<u8>, String> {
    read_message_limit(handle, wire::MAX_MESSAGE_BYTES)
}

pub(crate) fn read_message_limit(handle: HANDLE, max_len: usize) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + PIPE_IO_TIMEOUT;
    let mut len = [0u8; 4];
    read_exact(handle, &mut len, deadline)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > max_len {
        return Err(format!("消息长度非法: {len}"));
    }
    let mut body = vec![0u8; len];
    read_exact(handle, &mut body, deadline)?;
    Ok(body)
}

pub fn write_message(handle: HANDLE, body: &[u8]) -> Result<(), String> {
    write_all(handle, &frame_message(body))
}

// ---------------------------------------------------------------------------
// GUI 侧客户端
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Shared {
    /// 已完成握手并完成 SYSTEM 服务端校验。
    connected: AtomicBool,
    machine_update: AtomicBool,
    /// 桥接正在提供安全桌面画面（只在首帧到达后置位）。
    active: AtomicBool,
    /// SYSTEM 桥接附着 Default 桌面，输入不依赖安全桌面画面。
    normal: AtomicBool,
    epoch: AtomicU64,
    generation: AtomicU64,
    /// 当前安全桌面的种类（AtomicU8 编码，见 `SecureKind::to_wire`）。
    kind: AtomicU8,
    frame: Mutex<Option<Arc<SecureFrame>>>,
    writer: Mutex<Option<SyncSender<(u64, Vec<u8>)>>>,
}

impl Shared {
    fn set_desktop(&self, connection: u64, epoch: u32, kind: SecureKind, normal: bool) {
        // Revoke the old route before publishing any part of the new one.
        self.epoch.store(0, Ordering::Release);
        self.active.store(false, Ordering::Release);
        self.normal.store(normal, Ordering::Release);
        self.kind.store(kind.to_wire(), Ordering::Release);
        *self.frame.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if epoch != 0 {
            self.epoch.store(connection | u64::from(epoch), Ordering::Release);
        }
    }

    fn input_epoch(&self) -> Option<u64> {
        let epoch = self.epoch.load(Ordering::Acquire);
        let ready = self.active.load(Ordering::Acquire) || self.normal.load(Ordering::Acquire);
        (epoch != 0 && self.connected.load(Ordering::Acquire) && ready
            && self.epoch.load(Ordering::Acquire) == epoch).then_some(epoch)
    }

    fn publish_frame(&self, frame: SecureFrame) {
        let mut latest = self.frame.lock().unwrap_or_else(|e| e.into_inner());
        *latest = Some(Arc::new(frame));
        self.generation.fetch_add(1, Ordering::Release);
        self.active.store(true, Ordering::Release);
    }

    fn frame_since(&self, seen: &mut u64) -> Option<Arc<SecureFrame>> {
        // Keep the frame and its generation together. Each capture stream has
        // its own cursor, so another monitor or controller cannot consume it.
        let latest = self.frame.lock().unwrap_or_else(|e| e.into_inner());
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        let generation = self.generation.load(Ordering::Acquire);
        if generation == *seen {
            return None;
        }
        let frame = latest.clone()?;
        *seen = generation;
        Some(frame)
    }

    fn disconnect(&self) {
        self.connected.store(false, Ordering::Release);
        self.machine_update.store(false, Ordering::Release);
        self.active.store(false, Ordering::Release);
        self.normal.store(false, Ordering::Release);
        self.epoch.store(0, Ordering::Release);
        self.kind.store(0, Ordering::Release);
        *self.frame.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.writer.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
static THREAD: OnceLock<()> = OnceLock::new();
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);

fn shared() -> Option<&'static Shared> {
    SHARED.get().map(Arc::as_ref)
}

#[cfg(test)]
pub(crate) fn client_started() -> bool {
    THREAD.get().is_some()
}

/// 启动（仅一次）连接桥接的后台线程。服务未安装时线程会低频重试，几乎不占资源。
pub fn ensure_started() {
    THREAD.get_or_init(|| {
        let shared = SHARED
            .get_or_init(|| Arc::new(Shared::default()))
            .clone();
        let _ = std::thread::Builder::new()
            .name("secure-desktop-client".into())
            .spawn(move || connector(shared));
    });
}

fn log_throttled(message: String) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = LAST_LOG_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= LOG_INTERVAL_SECS
        && LAST_LOG_SECS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        rcremote::warn2!("{message}");
    }
}

fn connector(shared: Arc<Shared>) {
    let name = pipe_name(current_session_id());
    let mut retry = RETRY_MIN;
    loop {
        if rcremote::util::is_shutdown() {
            break;
        }
        match connect_once(&shared, &name) {
            Ok(()) => retry = RETRY_MIN,
            Err(ConnectError::Quiet) => {}
            Err(ConnectError::Loud(e)) => {
                log_throttled(format!("安全桌面桥接: {e}"));
                retry = (retry * 2).min(RETRY_MAX);
            }
        }
        shared.disconnect();
        let mut waited = Duration::ZERO;
        while waited < retry {
            if rcremote::util::is_shutdown() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
            waited += Duration::from_millis(100);
        }
    }
}

enum ConnectError {
    /// 服务未安装 / 管道暂忙：常态，不打日志。
    Quiet,
    Loud(String),
}

fn connect_once(shared: &Arc<Shared>, name: &str) -> Result<(), ConnectError> {
    let name = wide(name);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            PIPE_CLIENT_ACCESS,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL
                | FILE_FLAG_OVERLAPPED
                | SECURITY_SQOS_PRESENT
                | SECURITY_IDENTIFICATION,
            None,
        )
    }
    .map_err(|e| {
        let code = win32_code(&e);
        if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PIPE_BUSY.0 {
            ConnectError::Quiet
        } else {
            ConnectError::Loud(format!("打开管道失败: {e}"))
        }
    })?;
    let pipe = Pipe(handle);
    let mut server_pid = 0u32;
    unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) }
        .map_err(|e| ConnectError::Loud(format!("查询管道服务端失败: {e}")))?;
    if !system_owned_pipe(handle) {
        return Err(ConnectError::Loud(format!(
            "拒绝非 SYSTEM 的管道服务端（pid {server_pid}）"
        )));
    }
    // The ordinary user cannot open a SYSTEM process for ProcessIdToSessionId.
    // Query the peer's session through the already-open local pipe instead.
    validate_pipe_session(handle, current_session_id()).map_err(ConnectError::Loud)?;
    let key = read_key().map_err(ConnectError::Loud)?;
    write_message(
        handle,
        &encode(ToBridge::Hello {
            key: &key,
            pid: std::process::id(),
        }),
    )
    .map_err(|e| ConnectError::Loud(e))?;
    let first = read_message_limit(handle, 4096).map_err(ConnectError::Loud)?;
    let machine_update = match decode(&first) {
        Ok(ToClient::HelloAck { ok: true, reason }) => reason == MACHINE_UPDATE_CAPABILITY,
        Ok(ToClient::HelloAck { ok: false, reason }) => {
            return Err(ConnectError::Loud(format!("桥接拒绝握手: {reason}")));
        }
        Ok(other) => return Err(ConnectError::Loud(format!("握手应答异常: {other:?}"))),
        Err(e) => return Err(ConnectError::Loud(format!("握手应答解析失败: {e}"))),
    };
    rcremote::info!("安全桌面桥接已连接（服务端 pid {server_pid}）");
    let (sender, receiver) = mpsc::sync_channel::<(u64, Vec<u8>)>(64);
    *shared.writer.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
    shared.machine_update.store(machine_update, Ordering::Release);
    shared.connected.store(true, Ordering::Release);
    let pipe_address = pipe.0 .0 as usize;
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let handle = HANDLE(pipe_address as *mut core::ffi::c_void);
            while let Ok((epoch, body)) = receiver.recv() {
                if !shared.connected.load(Ordering::Acquire) {
                    break;
                }
                if (epoch == MAINTENANCE_ROUTE || shared.epoch.load(Ordering::Acquire) == epoch)
                    && write_message(handle, &body).is_err()
                {
                    shared.disconnect();
                    break;
                }
            }
        });
        let connection = NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed) << 32;
        let result = receive_frames(shared, handle, connection);
        shared.disconnect();
        result
    })
}

fn validate_pipe_session(handle: HANDLE, expected: u32) -> Result<(), String> {
    let mut session = 0;
    unsafe { GetNamedPipeServerSessionId(handle, &mut session) }
        .map_err(|error| format!("查询管道服务端会话失败: {error}"))?;
    if session != expected {
        return Err(format!("管道服务端会话不符: {session} != {expected}"));
    }
    Ok(())
}

fn receive_frames(shared: &Shared, handle: HANDLE, connection: u64) -> Result<(), ConnectError> {
    loop {
        if !shared.connected.load(Ordering::Acquire) {
            return Err(ConnectError::Quiet);
        }
        if !wait_for_message(handle).map_err(ConnectError::Loud)? {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let body = read_message(handle).map_err(ConnectError::Loud)?;
        match decode(&body) {
            Ok(ToClient::Frame(frame)) => {
                if shared.epoch.load(Ordering::Acquire) == 0 || shared.normal.load(Ordering::Acquire) {
                    return Err(ConnectError::Loud("未登记安全桌面代次".into()));
                }
                if !shared.active.load(Ordering::Acquire) {
                    rcremote::info!(
                        "secure_desktop_first_frame epoch={} width={} height={}",
                        shared.epoch.load(Ordering::Acquire), frame.width, frame.height
                    );
                }
                shared.publish_frame(frame);
            }
            Ok(ToClient::Desktop { epoch, kind }) => {
                rcremote::info!("secure_desktop_transition epoch={epoch} kind={kind:?}");
                shared.set_desktop(connection, epoch, kind, false);
            }
            Ok(ToClient::NormalDesktop { epoch }) => {
                rcremote::info!("desktop_input_bridge_ready epoch={epoch}");
                shared.set_desktop(connection, epoch, SecureKind::Unknown, true);
            }
            Ok(ToClient::Pong) | Ok(ToClient::HelloAck { .. }) => {}
            Err(e) => return Err(ConnectError::Loud(format!("桥接消息解析失败: {e}"))),
        }
    }
}

/// 已与桥接完成握手（不代表安全桌面当前可见）。
pub fn connected() -> bool {
    shared().is_some_and(|s| s.connected.load(Ordering::Acquire))
}

pub(crate) fn machine_update_ready() -> bool {
    shared().is_some_and(|s| s.machine_update.load(Ordering::Acquire) && connected())
}

pub(crate) fn request_machine_update(token: &str, version: &str) -> bool {
    let Some(state) = shared().filter(|_| machine_update_ready()) else { return false };
    let mut body = vec![wire::MACHINE_UPDATE];
    body.extend_from_slice(token.as_bytes());
    body.extend_from_slice(version.as_bytes());
    state.writer.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        .is_some_and(|writer| writer.try_send((MAINTENANCE_ROUTE, body)).is_ok())
}

pub fn normal_input_ready() -> bool {
    shared().is_some_and(|s| s.normal.load(Ordering::Acquire) && s.input_epoch().is_some())
}

/// 桥接正在提供 Winlogon 安全桌面的画面。
pub fn secure_active() -> bool {
    shared().is_some_and(|s| s.active.load(Ordering::Acquire))
}

/// 当前安全桌面的种类；桥接未回传画面时为 None。
pub fn secure_kind() -> Option<SecureKind> {
    let s = shared()?;
    s.active
        .load(Ordering::Acquire)
        .then(|| SecureKind::from_wire(s.kind.load(Ordering::Acquire)))
}

/// 取此采集流尚未消费的最新安全桌面帧。
pub(crate) fn take_frame(seen: &mut u64) -> Option<(u64, Arc<SecureFrame>)> {
    let state = shared()?;
    let epoch = active_secure_epoch()?;
    let mut generation = *seen;
    let frame = state.frame_since(&mut generation)?;
    if active_secure_epoch() != Some(epoch) {
        return None;
    }
    *seen = generation;
    Some((epoch, frame))
}

pub(crate) fn active_secure_epoch() -> Option<u64> {
    let state = shared()?;
    let epoch = state.input_epoch()?;
    (state.active.load(Ordering::Acquire) && state.epoch.load(Ordering::Acquire) == epoch)
        .then_some(epoch)
}

pub(crate) fn active_input_epoch() -> Option<u64> {
    shared()?.input_epoch()
}

fn send(epoch: u64, msg: ToBridge<'_>) -> bool {
    let Some(s) = shared() else {
        return false;
    };
    let mut body = encode(msg);
    body.extend_from_slice(&(epoch as u32).to_le_bytes());
    let queued = {
        let writer = s.writer.lock().unwrap_or_else(|e| e.into_inner());
        if active_input_epoch() != Some(epoch) {
            return false;
        }
        writer.as_ref().map(|sender| sender.try_send((epoch, body)))
    };
    match queued {
        Some(Ok(())) => true,
        Some(Err(TrySendError::Full(_))) if matches!(msg, ToBridge::Move { .. }) => true,
        Some(Err(TrySendError::Full(_))) => false,
        _ => {
            // Closing the pipe revokes pending input and releases delivered holds.
            s.disconnect();
            false
        }
    }
}

/// 转发到已公布的桌面代次；失败时不能再向另一个桌面重复注入。
pub(crate) fn inject_mouse(epoch: u64, msg: MouseMsg) -> bool {
    let msg = match msg {
        MouseMsg::Move { x, y, abs: _, w, h } => ToBridge::Move { x, y, w, h },
        MouseMsg::Button { button, down } => ToBridge::Button { button, down },
        MouseMsg::Wheel { delta, horizontal } => ToBridge::Wheel { delta, horizontal },
    };
    send(epoch, msg)
}

pub(crate) fn inject_unicode(epoch: u64, units: &[u16]) -> bool {
    send(epoch, ToBridge::Unicode(units))
}

pub(crate) fn inject_held(epoch: u64, input: HeldInput, down: bool) -> bool {
    let msg = match input {
        HeldInput::ScanCode { scancode, extended } => ToBridge::Key {
            vk: 0,
            scancode,
            extended,
            down,
        },
        HeldInput::Pause => ToBridge::Key {
            vk: windows::Win32::UI::Input::KeyboardAndMouse::VK_PAUSE.0,
            scancode: 0,
            extended: false,
            down,
        },
        HeldInput::Button(button) => ToBridge::Button { button, down },
    };
    send(epoch, msg)
}

// ---------------------------------------------------------------------------
// 服务状态 / 安装
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStatus {
    Unknown,
    NotInstalled,
    Starting,
    Stopped,
    Running,
}

struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

pub fn service_status() -> ServiceStatus {
    let service_name = wide(SERVICE_NAME);
    unsafe {
        let Ok(manager) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return ServiceStatus::Unknown;
        };
        let _manager = ScHandle(manager);
        let service = match OpenServiceW(manager, PCWSTR(service_name.as_ptr()), SERVICE_QUERY_STATUS) {
            Ok(service) => service,
            Err(error) if win32_code(&error) == windows::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST.0 => return ServiceStatus::NotInstalled,
            Err(_) => return ServiceStatus::Unknown,
        };
        let _service = ScHandle(service);
        let mut status = SERVICE_STATUS::default();
        if QueryServiceStatus(service, &mut status).is_err() {
            return ServiceStatus::Unknown;
        }
        if status.dwCurrentState == SERVICE_START_PENDING {
            ServiceStatus::Starting
        } else if status.dwCurrentState == SERVICE_RUNNING {
            ServiceStatus::Running
        } else {
            ServiceStatus::Stopped
        }
    }
}

pub fn enrolled_here() -> bool {
    let Some(sid) = current_user_sid() else { return false };
    Config::load().is_ok_and(|config| config.user_sid.as_deref() == Some(sid.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_input_does_not_publish_secure_video_and_transitions_revoke_epochs() {
        let shared = Shared::default();
        shared.connected.store(true, Ordering::Release);
        let connection = 7u64 << 32;
        shared.set_desktop(connection, 1, SecureKind::Unknown, true);
        assert_eq!(shared.input_epoch(), Some(connection | 1));
        assert!(!shared.active.load(Ordering::Acquire));
        assert!(shared.frame_since(&mut 0).is_none());

        shared.set_desktop(connection, 2, SecureKind::Consent, false);
        assert_eq!(shared.input_epoch(), None, "secure input waits for a visible frame");
        shared.publish_frame(SecureFrame {
            origin: (0, 0), width: 1, height: 1, stride: 4, pixels: vec![0; 4],
        });
        assert_eq!(shared.input_epoch(), Some(connection | 2));
        shared.set_desktop(connection, 3, SecureKind::Unknown, true);
        assert_eq!(shared.input_epoch(), Some(connection | 3));
        assert!(shared.frame_since(&mut 0).is_none(), "no stale UAC frame on Default");
        shared.disconnect();
        assert_eq!(shared.input_epoch(), None);
        shared.connected.store(true, Ordering::Release);
        shared.set_desktop(8u64 << 32, 1, SecureKind::Unknown, true);
        assert_ne!(shared.input_epoch(), Some(connection | 1), "reconnect cannot replay input");
        shared.set_desktop(8u64 << 32, 0, SecureKind::Unknown, false);
        assert_eq!(shared.input_epoch(), None);
    }

    #[test]
    fn normal_desktop_protocol_requires_nonzero_epoch_and_exact_payload() {
        assert_eq!(decode(&[wire::NORMAL_DESKTOP, 9, 0, 0, 0]),
            Ok(ToClient::NormalDesktop { epoch: 9 }));
        for body in [
            vec![wire::NORMAL_DESKTOP, 0, 0, 0, 0],
            vec![wire::NORMAL_DESKTOP, 9],
            vec![wire::NORMAL_DESKTOP, 9, 0, 0, 0, 1],
        ] {
            assert!(decode(&body).is_err());
        }
    }

    fn roundtrip(msg: ToBridge<'_>) {
        let body = encode(msg);
        let framed = frame_message(&body);
        assert_eq!(
            u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize,
            body.len()
        );
        assert_eq!(&framed[4..], body.as_slice());
    }

    #[test]
    fn client_messages_roundtrip_with_length_prefix() {
        roundtrip(ToBridge::Hello {
            key: &[7u8; KEY_LEN],
            pid: 42,
        });
        roundtrip(ToBridge::Move {
            x: -3,
            y: 9,
            w: 1920,
            h: 1080,
        });
        roundtrip(ToBridge::Button {
            button: 1,
            down: true,
        });
        roundtrip(ToBridge::Wheel {
            delta: -120,
            horizontal: false,
        });
        roundtrip(ToBridge::Key {
            vk: 65,
            scancode: 30,
            extended: false,
            down: true,
        });
        roundtrip(ToBridge::Unicode(&[0x4e2d, 0x6587]));
        roundtrip(ToBridge::Ping);
    }

    #[test]
    fn bridge_messages_decode_and_reject_truncation() {
        let mut body = vec![wire::HELLO_ACK, 1];
        body.extend_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice("ok".as_bytes());
        assert_eq!(
            decode(&body),
            Ok(ToClient::HelloAck {
                ok: true,
                reason: "ok".into()
            })
        );
        assert!(decode(&body[..body.len() - 1]).is_err());

        assert_eq!(
            decode(&[wire::DESKTOP, 1, 0, 0, 0, 2]),
            Ok(ToClient::Desktop {
                epoch: 1,
                kind: SecureKind::Logon
            })
        );
        // A v2 bridge sends no kind byte.
        assert_eq!(
            decode(&[wire::DESKTOP, 1, 0, 0, 0]),
            Ok(ToClient::Desktop {
                epoch: 1,
                kind: SecureKind::Unknown
            })
        );
        assert_eq!(
            decode(&[wire::DESKTOP, 0, 0, 0, 0, 0]),
            Ok(ToClient::Desktop {
                epoch: 0,
                kind: SecureKind::Unknown
            })
        );
        assert!(decode(&[wire::DESKTOP, 1]).is_err());
        assert!(decode(&[wire::DESKTOP, 1, 0, 0, 0, 2, 9]).is_err());
        assert_eq!(decode(&[wire::PONG]), Ok(ToClient::Pong));
        assert!(decode(&[0x7f]).is_err());

        let mut frame = vec![wire::FRAME];
        for v in [-1920i32, 0, 4, 2, 16] {
            frame.extend_from_slice(&v.to_le_bytes());
        }
        frame.extend_from_slice(&[0u8; 32]);
        let decoded = decode(&frame).unwrap();
        let ToClient::Frame(f) = decoded else {
            panic!("expected frame")
        };
        assert_eq!(
            (f.origin, f.width, f.height, f.stride),
            ((-1920, 0), 4, 2, 16)
        );
        assert_eq!(f.len(), 32);
        assert!(decode(&frame[..frame.len() - 1]).is_err());
        assert!(decode(&frame[..frame.len() - 5]).is_err());

        let mut bad = vec![wire::FRAME];
        for v in [0i32, 0, 4, 2, 8] {
            bad.extend_from_slice(&v.to_le_bytes());
        }
        assert!(decode(&bad).is_err());
    }

    #[test]
    fn json_string_field_parser_handles_escapes() {
        let json = r#"{"client_path": "C:\\Program Files\\RC\\rcr.exe", "user_sid": "S-1-5-21-1"}"#;
        assert_eq!(
            json_string(json, "client_path").as_deref(),
            Some(r"C:\Program Files\RC\rcr.exe")
        );
        assert_eq!(json_string(json, "user_sid").as_deref(), Some("S-1-5-21-1"));
        assert_eq!(json_string(json, "missing"), None);
    }

    #[test]
    fn same_path_ignores_case_and_verbatim_prefix() {
        let a = Path::new(r"C:\Users\A\rcr.exe");
        let b = Path::new(r"\\?\c:\users\a\rcr.exe");
        assert!(same_path(a, b));
        assert!(!same_path(a, Path::new(r"C:\Users\A\other.exe")));
    }

    #[test]
    fn pipe_name_is_session_scoped() {
        assert_eq!(pipe_name(3), r"\\.\pipe\RCRemoteSecureDesktop-3");
    }

    #[test]
    fn pipe_session_validation_accepts_its_session_and_rejects_another() {
        use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT};
        let name = wide(&format!(r"\\.\pipe\RCRemote-session-test-{}", std::process::id()));
        let server = unsafe {
            CreateNamedPipeW(PCWSTR(name.as_ptr()), PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT, 1, 4096, 4096, 0, None)
        };
        assert_ne!(server, INVALID_HANDLE_VALUE);
        let _server = Pipe(server);
        let client = Pipe(unsafe {
            CreateFileW(PCWSTR(name.as_ptr()), PIPE_CLIENT_ACCESS, FILE_SHARE_NONE,
                None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None)
        }.unwrap());
        let session = current_session_id();
        assert!(validate_pipe_session(client.0, session).is_ok());
        assert!(validate_pipe_session(client.0, session.wrapping_add(1)).is_err());
        assert_eq!(system_owned_pipe(client.0), current_user_sid().as_deref() == Some(SYSTEM_SID));
    }

    #[test]
    fn secure_frames_reach_each_controller_and_new_monitor_independently() {
        let shared = Shared::default();
        let frame = |value| SecureFrame {
            origin: (0, 0), width: 1, height: 1, stride: 4, pixels: vec![value; 4],
        };
        let (mut first, mut second, mut late_monitor) = (0, 0, 0);
        assert!(shared.frame_since(&mut first).is_none());
        shared.publish_frame(frame(1));
        let a = shared.frame_since(&mut first).unwrap();
        assert!(shared.frame_since(&mut first).is_none());
        let b = shared.frame_since(&mut second).unwrap();
        assert!(Arc::ptr_eq(&a, &b));

        shared.publish_frame(frame(2));
        shared.publish_frame(frame(3));
        for cursor in [&mut first, &mut second, &mut late_monitor] {
            assert_eq!(shared.frame_since(cursor).unwrap().pixels, vec![3; 4]);
            assert!(shared.frame_since(cursor).is_none());
        }
        shared.disconnect();
        assert!(shared.frame_since(&mut first).is_none());
        assert!(shared.frame_since(&mut 0).is_none());
        shared.publish_frame(frame(4));
        for cursor in [&mut first, &mut second, &mut late_monitor] {
            assert_eq!(shared.frame_since(cursor).unwrap().pixels, vec![4; 4]);
        }
    }
}
