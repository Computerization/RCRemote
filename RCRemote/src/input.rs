//! 输入注入与采集（Windows 平台）
//!
//! 增强点：
//! * 使用 SendInput 而非 mouse_event（更可靠、支持多显示器绝对坐标）
//! * 支持 Unicode 文本直接注入（替代逐键扫描码，中文输入不再是难题）
//! * 支持按住/释放状态跟踪，防止修饰键卡住（常见远端"Ctrl 卡死"bug）

#[cfg(windows)]
use windows::Win32::UI::Input::KeyboardAndMouse::*;

#[derive(Debug, Clone, Copy)]
pub enum MouseMsg {
    Move { x: i32, y: i32, abs: bool, w: i32, h: i32 },
    Button { button: u8, down: bool },
    Wheel { delta: i16, horizontal: bool },
}

#[derive(Debug, Clone)]
pub enum KeyMsg {
    Down { vk: u16, scancode: u16, extended: bool },
    Up { vk: u16, scancode: u16, extended: bool },
    Unicode(Vec<u16>),
}

/// The Windows input identity used for matching a hold to its release.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HeldInput {
    ScanCode { scancode: u16, extended: bool },
    Pause,
    Button(u8),
}

#[cfg(windows)]
impl HeldInput {
    pub fn from_vk(vk: u16) -> Option<Self> {
        let (scancode, extended) = vk_to_scancode(vk);
        match scancode {
            0 if vk == VK_PAUSE.0 => Some(Self::Pause),
            0 => None,
            _ => Some(Self::ScanCode { scancode, extended }),
        }
    }
}

pub struct InputInjector {
    last_abs: (i32, i32),
}

impl Default for InputInjector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
thread_local! {
    static REJECTED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(windows)]
fn submit(inputs: &[INPUT]) -> bool {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    record_result(inputs.len() as u32, sent)
}

#[cfg(windows)]
fn record_result(expected: u32, sent: u32) -> bool {
    let missing = expected.saturating_sub(sent);
    if missing != 0 {
        REJECTED.with(|count| count.set(count.get().saturating_add(missing)));
    }
    missing == 0
}

#[cfg(all(test, windows))]
#[test]
fn rejected_input_counts_are_partial_and_thread_local() {
    assert!(record_result(1, 1));
    assert!(!record_result(2, 1));
    assert!(!record_result(1, 0));
    assert_eq!(std::thread::spawn(InputInjector::take_rejected).join().unwrap(), 0);
    assert_eq!(InputInjector::take_rejected(), 2);
    assert_eq!(InputInjector::take_rejected(), 0);
}

impl InputInjector {
    /// Counts only this dispatch thread. Windows does not report the cause of UIPI blocks.
    #[cfg(windows)]
    pub fn take_rejected() -> u32 {
        REJECTED.with(|count| count.replace(0))
    }

    pub fn new() -> Self {
        InputInjector { last_abs: (0, 0) }
    }

    #[cfg(windows)]
    pub fn inject_mouse(&mut self, m: MouseMsg) {
        {
            match m {
                MouseMsg::Move { x, y, abs, w, h } => {
                    if abs && w > 1 && h > 1 {
                        // 归一化到 0..65535，注意 65535 会溢出到边界，clamp 到 65534
                        let nx = ((x as i64 * 65535) / (w as i64 - 1)).clamp(0, 65534) as i32;
                        let ny = ((y as i64 * 65535) / (h as i64 - 1)).clamp(0, 65534) as i32;
                        let input = INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    dx: nx,
                                    dy: ny,
                                    mouseData: 0,
                                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        submit(&[input]);
                        self.last_abs = (nx, ny);
                    } else {
                        let input = INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    dx: x,
                                    dy: y,
                                    mouseData: 0,
                                    dwFlags: MOUSEEVENTF_MOVE,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        submit(&[input]);
                    }
                }
                MouseMsg::Button { button, down } => {
                    Self::inject_held(HeldInput::Button(button), down);
                }
                MouseMsg::Wheel { delta, horizontal } => {
                    let input = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: i32::from(delta) as u32,
                                dwFlags: if horizontal {
                                    MOUSEEVENTF_HWHEEL
                                } else {
                                    MOUSEEVENTF_WHEEL
                                },
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    submit(&[input]);
                }
            }
        }
    }

    #[cfg(not(windows))]
    pub fn inject_mouse(&mut self, _m: MouseMsg) {}

    /// Returns whether Windows accepted this single press or release.
    #[cfg(windows)]
    pub fn inject_held(held: HeldInput, down: bool) -> bool {
        let input = match held {
            HeldInput::ScanCode { scancode, extended } => keyboard_input(0, scancode, extended, down),
            HeldInput::Pause => keyboard_input(VK_PAUSE.0, 0, false, down),
            HeldInput::Button(button) => {
                let Some(input) = mouse_button_input(button, down) else {
                    return false;
                };
                input
            }
        };
        submit(&[input])
    }

    #[cfg(windows)]
    pub fn inject_key(&mut self, k: KeyMsg) {
        {
            match k {
                KeyMsg::Down { vk, scancode, extended } | KeyMsg::Up { vk, scancode, extended } => {
                    let down = matches!(k, KeyMsg::Down { .. });
                    let input = keyboard_input(vk, scancode, extended, down);
                    submit(&[input]);
                }
                KeyMsg::Unicode(units) => {
                    for u in units {
                        let down = INPUT {
                            r#type: INPUT_KEYBOARD,
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: VIRTUAL_KEY(0),
                                    wScan: u,
                                    dwFlags: KEYEVENTF_UNICODE,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        let up = INPUT {
                            r#type: INPUT_KEYBOARD,
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: VIRTUAL_KEY(0),
                                    wScan: u,
                                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        if !submit(&[down, up]) { break; }
                    }
                }
            }
        }
    }

    #[cfg(not(windows))]
    pub fn inject_key(&mut self, _k: KeyMsg) {}
}

#[cfg(windows)]
fn mouse_button_input(button: u8, down: bool) -> Option<INPUT> {
    let flags = match (button, down) {
        (0, true) => MOUSEEVENTF_LEFTDOWN,
        (0, false) => MOUSEEVENTF_LEFTUP,
        (1, true) => MOUSEEVENTF_RIGHTDOWN,
        (1, false) => MOUSEEVENTF_RIGHTUP,
        (2, true) => MOUSEEVENTF_MIDDLEDOWN,
        (2, false) => MOUSEEVENTF_MIDDLEUP,
        (3, true) => MOUSEEVENTF_XDOWN,
        (3, false) => MOUSEEVENTF_XUP,
        _ => return None,
    };
    Some(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: u32::from(button == 3),
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    })
}

#[cfg(windows)]
fn keyboard_input(vk: u16, scancode: u16, extended: bool, down: bool) -> INPUT {
    let mut flags = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    let virtual_key = if vk == VK_PAUSE.0 && scancode == 0 {
        // Pause uses an E1 prefix. KEYEVENTF_EXTENDEDKEY encodes E0.
        VK_PAUSE
    } else {
        flags |= KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        VIRTUAL_KEY(0)
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: virtual_key,
                wScan: scancode,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 常见 VK -> scancode 映射（部分，兜底用 MapVirtualKey）
#[cfg(windows)]
pub fn vk_to_scancode(vk: u16) -> (u16, bool) {
    unsafe {
        let sc = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16;
        // 扩展键判断
        let ext = matches!(
            vk,
            0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5
        );
        (sc, ext)
    }
}

#[cfg(not(windows))]
pub fn vk_to_scancode(_vk: u16) -> (u16, bool) {
    (0, false)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn x_button_release_matches_the_button_used_on_press() {
        for (down, flags) in [(true, MOUSEEVENTF_XDOWN), (false, MOUSEEVENTF_XUP)] {
            let input = mouse_button_input(3, down).unwrap();
            assert_eq!(input.r#type, INPUT_MOUSE);
            let mouse = unsafe { input.Anonymous.mi };
            assert_eq!(mouse.dwFlags, flags);
            assert_eq!(mouse.mouseData, 1);
        }
        assert!(mouse_button_input(4, true).is_none());
    }

    #[test]
    fn windows_keys_use_extended_scan_codes_on_press_and_release() {
        let scan_flags = KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY;
        for (vk, expected_scan) in [(VK_LWIN, 0x5B), (VK_RWIN, 0x5C)] {
            let (scancode, extended) = vk_to_scancode(vk.0);
            for (down, flags) in [(true, scan_flags), (false, scan_flags | KEYEVENTF_KEYUP)] {
                let input = keyboard_input(vk.0, scancode, extended, down);
                assert_eq!(input.r#type, INPUT_KEYBOARD);
                let key = unsafe { input.Anonymous.ki };
                assert_eq!(key.wVk, VIRTUAL_KEY(0));
                assert_eq!(key.wScan, expected_scan);
                assert_eq!(key.dwFlags, flags);
            }
        }
    }

    #[test]
    fn pause_without_a_scan_code_uses_the_virtual_key_on_press_and_release() {
        for (down, flags) in [(true, KEYBD_EVENT_FLAGS(0)), (false, KEYEVENTF_KEYUP)] {
            let input = keyboard_input(VK_PAUSE.0, 0, false, down);
            assert_eq!(input.r#type, INPUT_KEYBOARD);
            let key = unsafe { input.Anonymous.ki };
            assert_eq!(key.wVk, VK_PAUSE);
            assert_eq!(key.wScan, 0);
            assert_eq!(key.dwFlags, flags);
        }
    }
}
