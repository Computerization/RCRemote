//! Native menus and file selection for the remote console.

use crate::ui::AppState;
use crate::view::Action;
use std::path::PathBuf;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy)]
pub enum Command {
    Action(Action),
    Monitor(u8),
    Resolution(u8, crate::display::Resolution),
    Fps(u32),
    Bandwidth(u32),
    Bookmark,
    ConnectDevice(usize),
    RemoveDevice(usize),
    DiscoverDevice(usize),
    WakeDevice(usize),
    Download(usize),
}

pub struct Menu {
    handle: HMENU,
    commands: Vec<Command>,
}

impl Menu {
    pub fn new() -> Option<Self> {
        Some(Self {
            handle: unsafe { CreatePopupMenu().ok()? },
            commands: Vec::new(),
        })
    }

    pub fn item(&mut self, label: &str, selected: bool, enabled: bool, command: Command) {
        self.append(self.handle, label, selected, enabled, command);
    }

    fn append(
        &mut self,
        handle: HMENU,
        label: &str,
        selected: bool,
        enabled: bool,
        command: Command,
    ) {
        self.commands.push(command);
        let flags = MF_STRING
            | if selected { MF_CHECKED } else { MF_UNCHECKED }
            | if enabled { MF_ENABLED } else { MF_GRAYED };
        let label: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
        let result =
            unsafe { AppendMenuW(handle, flags, self.commands.len(), PCWSTR(label.as_ptr())) };
        if result.is_err() {
            self.commands.pop();
        }
    }

    pub fn group(&mut self, label: &str, items: &[(&str, bool, bool, Command)]) {
        unsafe {
            let Ok(child) = CreatePopupMenu() else {
                return;
            };
            let label: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
            if AppendMenuW(
                self.handle,
                MF_POPUP,
                child.0 as usize,
                PCWSTR(label.as_ptr()),
            )
            .is_err()
            {
                let _ = DestroyMenu(child);
                return;
            }
            for &(label, selected, enabled, command) in items {
                self.append(child, label, selected, enabled, command);
            }
        }
    }

    pub fn separator(&self) {
        unsafe {
            let _ = AppendMenuW(self.handle, MF_SEPARATOR, 0, PCWSTR::null());
        }
    }

    pub fn select(self, hwnd: HWND, mut point: POINT) -> Option<Command> {
        unsafe {
            let _ = ClientToScreen(hwnd, &mut point);
            let selected = TrackPopupMenu(
                self.handle,
                TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                hwnd,
                None,
            )
            .0 as usize;
            self.commands.get(selected.checked_sub(1)?).copied()
        }
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.handle);
        }
    }
}

pub fn session_menu(action: Action, state: &AppState) -> Option<Menu> {
    use Action::*;
    let mut menu = Menu::new()?;
    match action {
        Monitor => {
            if state.monitors > 1 {
                let all = rcremote::proto::ALL_MONITORS;
                menu.item(
                    "全部屏幕",
                    state.monitor == all,
                    true,
                    Command::Monitor(all),
                );
                menu.separator();
            }
            for i in 0..state.monitors {
                menu.item(
                    &format!("显示器 {}", i + 1),
                    i == state.monitor as usize,
                    true,
                    Command::Monitor(i as u8),
                );
            }
        }
        Picture => {
            menu.item(
                "真彩画面（完整 RGB 色彩）",
                state.true_color,
                true,
                Command::Action(TrueColor),
            );
            menu.item("刷新画面", false, true, Command::Action(Refresh));
            if let Some(display) = state.display_modes.as_ref().filter(|m| !m.modes.is_empty()) {
                let labels: Vec<_> = display
                    .modes
                    .iter()
                    .map(|mode| format!("{} × {}", mode.0, mode.1))
                    .collect();
                let items: Vec<_> = labels
                    .iter()
                    .zip(&display.modes)
                    .map(|(label, &mode)| {
                        let current = state.remote_size == (u32::from(mode.0), u32::from(mode.1));
                        let enabled = !current && !state.view_only && !state.switching_display;
                        (
                            label.as_str(),
                            current,
                            enabled,
                            Command::Resolution(display.monitor, mode),
                        )
                    })
                    .collect();
                menu.group("远端分辨率", &items);
            } else {
                let label = if state.monitor == rcremote::proto::ALL_MONITORS {
                    "远端分辨率（请选择单个屏幕）"
                } else if state.display_modes.is_some() {
                    "远端分辨率（无可用选项）"
                } else {
                    "远端分辨率（需要新版被控端）"
                };
                menu.item(label, false, false, Command::Action(Picture));
            }
            menu.separator();
            for fps in [24, 30, 45, 60, 90, 120, 144] {
                menu.item(
                    &format!("{fps} FPS"),
                    state.target_fps == fps,
                    true,
                    Command::Fps(fps),
                );
            }
            menu.separator();
            for &kbps in rcremote::rate::BITRATE_PRESETS_KBPS
                .iter()
                .skip(1)
                .chain(Some(&0))
            {
                menu.item(
                    &format!("码率上限 / {}", rcremote::rate::preset_label(kbps)),
                    state.bitrate_kbps == kbps,
                    true,
                    Command::Bandwidth(kbps),
                );
            }
        }
        Operations => {
            menu.item(
                "自动同步文本剪贴板",
                state.clipboard_sync,
                !state.view_only,
                Command::Action(ClipboardSync),
            );
            menu.item("播放远端声音", state.audio, true, Command::Action(Audio));
            menu.item("仅观看", state.view_only, true, Command::Action(ViewOnly));
            menu.item(
                "断开时锁定被控端",
                state.lock_after_disconnect,
                true,
                Command::Action(LockAfterDisconnect),
            );
        }
        Files => {
            let busy = state
                .handle
                .as_ref()
                .is_some_and(|handle| handle.transferring());
            menu.item(
                "选择文件发送到远端…",
                false,
                !busy && !state.view_only,
                Command::Action(SendFiles),
            );
            if let Some(files) = &state.shared_files {
                if !files.is_empty() {
                    let labels: Vec<_> = files
                        .iter()
                        .map(|(name, size)| {
                            let mut label: String = name.chars().take(48).collect();
                            if name.chars().count() > 48 {
                                label.push('…');
                            }
                            format!("{}  /  {size} B", label.replace('&', "&&"))
                        })
                        .collect();
                    let items: Vec<_> = labels
                        .iter()
                        .enumerate()
                        .map(|(i, label)| {
                            (
                                label.as_str(),
                                false,
                                !busy && !state.view_only,
                                Command::Download(i),
                            )
                        })
                        .collect();
                    menu.group("下载远端共享文件", &items);
                }
            }
            menu.item(
                "刷新远端共享文件",
                false,
                !state.view_only && state.shared_files.is_some(),
                Command::Action(RefreshFiles),
            );
            menu.item("取消当前传输", false, busy, Command::Action(CancelFiles));
            menu.item(
                "打开本机接收文件夹",
                false,
                true,
                Command::Action(ReceivedFolder),
            );
        }
        _ => return None,
    }
    Some(menu)
}

pub fn pick_files(owner: HWND) -> Vec<PathBuf> {
    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }

    unsafe {
        (|| -> windows::core::Result<Vec<PathBuf>> {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let _com = Com;
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetTitle(w!("选择要发送到远端的文件"))?;
            dialog.SetOptions(
                FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR,
            )?;
            dialog.Show(owner)?;
            let results = dialog.GetResults()?;
            let mut paths = Vec::new();
            for i in 0..results.GetCount()? {
                let path = results.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
                let owned = path.to_string();
                CoTaskMemFree(Some(path.0.cast()));
                paths.push(owned?.into());
            }
            Ok(paths)
        })()
        .unwrap_or_default()
    }
}

pub fn dropped_files(drop: HDROP) -> Vec<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    unsafe {
        let count = DragQueryFileW(drop, u32::MAX, None);
        let mut paths = Vec::new();
        for i in 0..count {
            let n = DragQueryFileW(drop, i, None);
            let mut path = vec![0u16; n as usize + 1];
            let copied = DragQueryFileW(drop, i, Some(&mut path));
            if copied != 0 {
                paths.push(OsString::from_wide(&path[..copied as usize]).into());
            }
        }
        DragFinish(drop);
        paths
    }
}
