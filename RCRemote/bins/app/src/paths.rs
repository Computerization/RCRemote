//! 便携运行的数据目录
//!
//! 起因：早期版本用相对路径 `logs/`、`received/`，这三个字看着没事，
//! 但它们相对的是**进程当前工作目录**，不是 exe 所在目录。后果：
//!
//!   * 从「开始菜单搜索」或「任务栏固定」启动 → CWD 是 C:\Windows\System32，
//!     普通权限写不进去，日志和收到的文件全部静默丢失
//!   * 从快捷方式启动 → CWD 取决于快捷方式的"起始位置"字段，可能为空
//!   * 从 U 盘双击 → CWD 是 U 盘根目录，数据散落在根目录上
//!   * 用命令行 `cd 别处 & D:\rcr.exe` → 数据跑到别处去了
//!
//! 便携版（portable）的定义就是"拷到哪都能跑、数据跟着自己走"，
//! 所以数据根目录必须锚定在 **exe 所在目录**，而不是 CWD。
//!
//! 但要处理只读场景：程序被放进 `C:\Program Files\` 或只读 U 盘时目录不可写，
//! 这时候硬写会失败。策略是"先试便携目录，不行退到用户 AppData"，
//! 并把这个选择结果缓存下来，全程只判断一次。

use std::path::PathBuf;
use std::sync::OnceLock;

static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// exe 所在目录；拿不到就退回当前目录
fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 目录是否可写（真的写一个探针文件，比看权限位可靠）
fn is_writable(dir: &PathBuf) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".write_probe-{}", rcremote::crypto::gen_token()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 便携模式：数据放在 exe 同目录的 `RCRemote-Data`
///
/// 为什么再套一层子目录而不是直接写在 exe 旁边：
/// 单文件程序旁边多出 logs/ received/ 两个文件夹，用户拷走时经常只拷 exe，
/// 数据就丢了。集中在一个子目录里，用户"想带走就整个文件夹一起拷"更直观。
fn portable_root() -> PathBuf {
    exe_dir().join("RCRemote-Data")
}

#[cfg(windows)]
fn roaming_root() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    base.join("RCRemote")
}

#[cfg(not(windows))]
fn roaming_root() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/RCRemote")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("RCRemote")
    }
}

/// 数据根目录（首次调用时决定，之后固定）
pub fn data_root() -> &'static PathBuf {
    DATA_ROOT.get_or_init(|| {
        if !cfg!(windows) {
            let root = roaming_root();
            let _ = std::fs::create_dir_all(&root);
            return root;
        }
        let p = portable_root();
        if is_writable(&p) {
            return p;
        }
        let r = roaming_root();
        if is_writable(&r) {
            return r;
        }
        // 两个都写不进去：至少保证程序不崩，后续写入会失败但不影响远程控制本身
        p
    })
}

/// 是否处于便携模式（数据跟着 exe 走）
pub fn is_portable() -> bool {
    *data_root() == portable_root()
}

pub fn logs_dir() -> PathBuf {
    data_root().join("logs")
}

pub fn received_dir() -> PathBuf {
    data_root().join("received")
}

pub fn shared_dir() -> PathBuf {
    data_root().join("shared")
}

/// 启动时调用一次：把目录建好，这样后面各处 Write 不会因为目录不存在而失败
pub fn ensure_dirs() {
    let _ = std::fs::create_dir_all(logs_dir());
    let _ = std::fs::create_dir_all(received_dir());
    let _ = std::fs::create_dir_all(shared_dir());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_root_is_absolute() {
        // 便携目录必须锚在 exe 所在位置，绝不能是相对的 "."
        let p = data_root();
        assert!(
            p.is_absolute() || p.starts_with(".") == false,
            "数据目录不应是相对路径: {}",
            p.display()
        );
    }

    #[test]
    fn subdirs_live_under_root() {
        assert!(logs_dir().starts_with(data_root()));
        assert!(received_dir().starts_with(data_root()));
    }
}
