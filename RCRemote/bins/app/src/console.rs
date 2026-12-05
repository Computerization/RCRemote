//! 控制台输出（GUI 子系统专用）
//!
//! 问题：以 `windows` 子系统构建的 exe 没有自己的控制台。Rust 的 `println!`
//! 在启动时就把 stdout 绑成了 `GetStdHandle(STD_OUTPUT_HANDLE)` 拿到的句柄，
//! 而 GUI 子系统下它一开始是 NULL，之后即使 `AttachConsole` 成功、
//! `freopen("CONOUT$")` 也做了，Rust 缓存的仍然是那个 NULL —— 输出全丢。
//!
//! 解法：不走 Rust 的 stdout，自己 `CreateFileW("CONOUT$")` 拿真句柄直接 `WriteFile`。
//!
//! 但是只写 CONOUT$ 有个副作用：**重定向失效**。
//!   `rcr.exe --diag > out.txt` 时，cmd/PowerShell 给子进程准备的是管道句柄，
//!   而 CONOUT$ 直通屏幕缓冲区，完全绕过管道，文件里啥也没有。
//!
//! 所以这里做**双写**：
//!   1. 先看 `STD_OUTPUT_HANDLE` 是否有效（被重定向时有效）→ 写它，重定向就能用
//!   2. 再看 CONOUT$ 是否打开（在真实控制台里）→ 也写它，屏幕上能看见
//!   两个都拿不到就静默丢弃（从资源管理器双击 GUI 的情况，本来也没地方显示）。

#![cfg(windows)]

use std::sync::OnceLock;
use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::Console::{
    AttachConsole, GetConsoleMode, GetStdHandle, SetConsoleOutputCP, ATTACH_PARENT_PROCESS,
    STD_OUTPUT_HANDLE,
};

/// 包一层让句柄能进 static：句柄本身是内核对象引用，跨线程共享是安全的
struct OutHandle(HANDLE);
unsafe impl Send for OutHandle {}
unsafe impl Sync for OutHandle {}

struct Target {
    /// 控制台屏幕句柄（CONOUT$），只有真的挂上控制台才有
    conout: Option<OutHandle>,
    /// 标准输出句柄，被重定向到文件/管道时有效
    std_out: Option<OutHandle>,
}

static OUT: OnceLock<Target> = OnceLock::new();

fn valid(h: HANDLE) -> bool {
    !h.is_invalid() && h != INVALID_HANDLE_VALUE
}

/// 句柄是否可以真的写入（控制台句柄要能查到 mode，管道/文件按文件类型判断）
unsafe fn writable(h: HANDLE) -> bool {
    if !valid(h) {
        return false;
    }
    let mut mode = windows::Win32::System::Console::CONSOLE_MODE(0);
    if GetConsoleMode(h, &mut mode).is_ok() {
        return true; // 是控制台且有写权限
    }
    // 不是控制台 → 文件/管道
    use windows::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_UNKNOWN};
    GetFileType(h) != FILE_TYPE_UNKNOWN
        || windows::Win32::Foundation::GetLastError()
            == windows::Win32::Foundation::ERROR_SUCCESS
}

/// 挂到父进程的控制台并准备好输出通道。返回是否有任何可用通道。
pub fn attach() -> bool {
    let t = OUT.get_or_init(|| unsafe {
        // 已经被重定向到文件/管道时，标准句柄是有效的，优先用它
        let std_out = match GetStdHandle(STD_OUTPUT_HANDLE) {
            Ok(h) if writable(h) => Some(OutHandle(h)),
            _ => None,
        };

        // 再尝试挂父控制台，拿 CONOUT$
        let conout = if AttachConsole(ATTACH_PARENT_PROCESS).is_ok() {
            let _ = SetConsoleOutputCP(65001); // UTF-8，否则中文乱码
            let name = HSTRING::from("CONOUT$");
            match CreateFileW(
                &name,
                FILE_GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            ) {
                Ok(h) if valid(h) => Some(OutHandle(h)),
                _ => None,
            }
        } else {
            None
        };

        Target { conout, std_out }
    });
    t.conout.is_some() || t.std_out.is_some()
}

pub fn is_attached() -> bool {
    OUT.get().map(|t| t.conout.is_some() || t.std_out.is_some()).unwrap_or(false)
}

fn write_handle(h: HANDLE, bytes: &[u8]) {
    let mut written: u32 = 0;
    unsafe {
        let _ = windows::Win32::Storage::FileSystem::WriteFile(
            h,
            Some(bytes),
            Some(&mut written as *mut u32),
            None,
        );
    }
}

/// 写一段文本（无可用通道时静默忽略）
///
/// 编码处理：重定向到文件时，cmd/PowerShell 按**当前控制台代码页**（简中系统是
/// GBK/936）解释字节，而我们写的是 UTF-8，于是"网络诊断"变成"缃戠粶璇婃柇"。
/// 两条通道分开处理：
///   * 控制台（CONOUT$）→ 先 SetConsoleOutputCP(65001)，直接写 UTF-8
///   * 已被重定向的 stdout → 转成系统 ANSI 代码页再写，文件用记事本打开才正常
pub fn write(s: &str) {
    let Some(t) = OUT.get() else { return };

    if let Some(h) = &t.conout {
        write_handle(h.0, s.as_bytes());
    }
    if let Some(h) = &t.std_out {
        write_handle(h.0, &to_ansi(s));
    }
}

/// UTF-8 → 系统 ANSI 代码页（简中 Windows 即 GBK）
fn to_ansi(s: &str) -> Vec<u8> {
    use windows::Win32::Globalization::{GetACP, WideCharToMultiByte, WC_NO_BEST_FIT_CHARS};
    let wide: Vec<u16> = s.encode_utf16().collect();
    if wide.is_empty() {
        return Vec::new();
    }
    unsafe {
        let cp = GetACP();
        let need = WideCharToMultiByte(cp, WC_NO_BEST_FIT_CHARS, &wide, None, None, None);
        if need <= 0 {
            return s.as_bytes().to_vec();
        }
        let mut out = vec![0u8; need as usize];
        let n = WideCharToMultiByte(cp, WC_NO_BEST_FIT_CHARS, &wide, Some(&mut out), None, None);
        if n <= 0 {
            return s.as_bytes().to_vec();
        }
        out.truncate(n as usize);
        out
    }
}

/// 等价于 println!，但走真实句柄，在 GUI 子系统下也能真的显示
#[macro_export]
macro_rules! cprintln {
    () => { $crate::console::write("\n") };
    ($($arg:tt)*) => {
        $crate::console::write(&format!("{}\n", format_args!($($arg)*)))
    };
}

/// 等价于 print!
#[macro_export]
macro_rules! cprint {
    ($($arg:tt)*) => {
        $crate::console::write(&format!("{}", format_args!($($arg)*)))
    };
}

/// 关闭句柄（程序退出前调用，让 cmd 立刻回到提示符）
pub fn detach() {
    if let Some(t) = OUT.get() {
        if let Some(h) = &t.conout {
            unsafe {
                let _ = CloseHandle(h.0);
            }
        }
    }
}
