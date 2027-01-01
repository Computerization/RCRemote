//! Display modes advertised by the host and applied to its selected monitor.

use rcremote::assembler::MAX_FRAME_PIXELS;
use rcremote::proto::{Reader, Writer};
#[cfg(windows)]
use std::collections::BTreeSet;
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::*;

#[cfg(windows)]
mod virtual_display;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Resolution(pub u16, pub u16);

impl Resolution {
    pub fn read(reader: &mut Reader<'_>) -> Result<Self, String> {
        let resolution = Self(reader.u16()?, reader.u16()?);
        resolution
            .valid()
            .then_some(resolution)
            .ok_or_else(|| "分辨率超出采集范围".into())
    }

    pub fn write(self, writer: &mut Writer) {
        writer.u16(self.0).u16(self.1);
    }

    fn valid(self) -> bool {
        let (w, h) = (usize::from(self.0), usize::from(self.1));
        w != 0 && h != 0 && w <= 16384 && h <= 16384 && w * h <= MAX_FRAME_PIXELS
    }

    #[cfg(windows)]
    fn of(mode: &DEVMODEW) -> Option<Self> {
        let resolution = Self(
            mode.dmPelsWidth.try_into().ok()?,
            mode.dmPelsHeight.try_into().ok()?,
        );
        resolution.valid().then_some(resolution)
    }
}

#[derive(Clone)]
pub struct DisplayModes {
    pub monitor: u8,
    pub modes: Vec<Resolution>,
}

impl DisplayModes {
    pub fn read(payload: &[u8]) -> Result<Self, String> {
        let mut reader = Reader::new(payload);
        let monitor = reader.u8()?;
        let count = usize::from(reader.u8()?);
        if reader.remaining() != count * 4 {
            return Err("远端分辨率列表格式错误".into());
        }
        let modes = (0..count)
            .map(|_| Resolution::read(&mut reader))
            .collect::<Result<_, _>>()?;
        Ok(Self { monitor, modes })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.u8(self.monitor).u8(self.modes.len() as u8);
        for mode in &self.modes {
            mode.write(&mut writer);
        }
        writer.finish()
    }

    #[cfg(windows)]
    pub fn enumerate(monitor: u8, monitors: &[crate::capture::MonitorInfo]) -> Self {
        let mut modes = BTreeSet::new();
        if monitor == rcremote::proto::ALL_MONITORS {
            return Self {
                monitor,
                modes: Vec::new(),
            };
        }
        if let Some(info) = monitors.get(usize::from(monitor)) {
            let device = device_name(&info.name);
            if let Some(active) = read_mode(&device, ENUM_CURRENT_SETTINGS) {
                for mode in candidates(&device, &active) {
                    modes.extend(Resolution::of(&mode));
                }
                modes.extend(Resolution::of(&active));
            }
        }
        Self {
            monitor,
            modes: modes.into_iter().rev().take(u8::MAX.into()).collect(),
        }
    }
}

#[cfg(windows)]
fn device_name(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(Some(0)).collect()
}

#[cfg(windows)]
fn read_mode(device: &[u16], index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe { EnumDisplaySettingsW(PCWSTR(device.as_ptr()), index, &mut mode) }
        .as_bool()
        .then_some(mode)
}

#[cfg(windows)]
fn candidates<'a>(device: &'a [u16], active: &'a DEVMODEW) -> impl Iterator<Item = DEVMODEW> + 'a {
    let orientation = unsafe { active.Anonymous1.Anonymous2.dmDisplayOrientation };
    (0..)
        .map_while(|index| read_mode(device, ENUM_DISPLAY_SETTINGS_MODE(index)))
        .filter(move |mode| {
            mode.dmBitsPerPel == active.dmBitsPerPel
                && unsafe { mode.Anonymous1.Anonymous2.dmDisplayOrientation } == orientation
        })
}

#[cfg(windows)]
fn change(device: &[u16], mut mode: DEVMODEW, flags: CDS_TYPE) -> DISP_CHANGE {
    mode.dmFields &= DM_PELSWIDTH
        | DM_PELSHEIGHT
        | DM_BITSPERPEL
        | DM_DISPLAYFREQUENCY
        | DM_DISPLAYORIENTATION
        | DM_DISPLAYFLAGS;
    unsafe { ChangeDisplaySettingsExW(PCWSTR(device.as_ptr()), Some(&mode), None, flags, None) }
}

#[cfg(windows)]
fn mode_priority(mode: &DEVMODEW, preferred_hz: u32) -> (bool, bool, u32, std::cmp::Reverse<u32>) {
    let hz = mode.dmDisplayFrequency;
    let interlaced = unsafe { mode.Anonymous2.dmDisplayFlags } & DM_INTERLACED.0 != 0;
    // Windows can report 59.94 Hz as 59 Hz. Keep that mode eligible for 60 FPS.
    (interlaced, hz.saturating_add(1) < preferred_hz, hz.abs_diff(preferred_hz), std::cmp::Reverse(hz))
}

#[cfg(windows)]
fn ranked_modes(
    active: &DEVMODEW,
    target: Resolution,
    target_fps: u32,
    virtual_display: bool,
    available: impl Iterator<Item = DEVMODEW>,
) -> Vec<DEVMODEW> {
    let same_size = Resolution::of(active) == Some(target);
    let current_hz = active.dmDisplayFrequency;
    let mut modes: Vec<_> = (virtual_display && same_size)
        .then_some(*active)
        .into_iter()
        .chain(available)
        .filter(|mode| Resolution::of(mode) == Some(target))
        .filter(|mode| {
            if virtual_display {
                mode.dmDisplayFrequency > 1
            } else {
                !same_size || mode.dmDisplayFrequency > current_hz
            }
        })
        .collect();
    if virtual_display {
        modes.sort_by_key(|mode| {
            let (interlaced, _, distance, higher) = mode_priority(mode, target_fps);
            (distance, interlaced, higher)
        });
    } else {
        modes.sort_by_key(|mode| mode_priority(mode, current_hz.max(target_fps)));
    }
    modes
}

#[cfg(windows)]
pub(crate) fn refresh_hz(monitor: usize) -> Option<u32> {
    let monitors = crate::capture::enumerate_monitor_infos();
    let info = monitors.get(monitor)?;
    let mode = read_mode(&device_name(&info.name), ENUM_CURRENT_SETTINGS)?;
    (mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency)
}

#[cfg(windows)]
pub struct DisplayChange {
    device: String,
    original: Option<DEVMODEW>,
    pub target: Resolution,
    pub refresh_hz: u32,
    pub(crate) virtual_display: bool,
}

#[cfg(windows)]
impl DisplayChange {
    pub fn apply(monitor: u8, target: Resolution, target_fps: u32) -> Result<Option<Self>, String> {
        if monitor == rcremote::proto::ALL_MONITORS {
            return Err("请先选择要调整的远端屏幕".into());
        }
        let monitors = crate::capture::enumerate_monitor_infos();
        let info = monitors
            .get(usize::from(monitor))
            .ok_or("找不到要切换的远端显示器")?;
        Self::apply_mode(
            &info.name,
            Some(target),
            target_fps,
            virtual_display::is_owned(&info.name),
        )
    }

    pub(crate) fn apply_virtual_refresh(
        monitor: usize,
        target_fps: u32,
    ) -> Result<Option<Self>, String> {
        let monitors = crate::capture::enumerate_monitor_infos();
        let Some(info) = monitors.get(monitor) else {
            return Ok(None);
        };
        if monitor == usize::from(rcremote::proto::ALL_MONITORS)
            || !virtual_display::is_owned(&info.name)
        {
            return Ok(None);
        }
        Self::apply_mode(&info.name, None, target_fps, true)
    }

    fn apply_mode(
        name: &str,
        requested_size: Option<Resolution>,
        target_fps: u32,
        virtual_display: bool,
    ) -> Result<Option<Self>, String> {
        let device = device_name(name);
        let original = read_mode(&device, ENUM_CURRENT_SETTINGS).ok_or("无法读取远端显示模式")?;
        let original_size = Resolution::of(&original);
        let target = requested_size.or(original_size).ok_or("分辨率超出采集范围")?;
        let same_size = original_size == Some(target);
        let current_hz = original.dmDisplayFrequency;
        let refresh_satisfied = if virtual_display {
            current_hz > 1 && current_hz == target_fps
        } else {
            current_hz.saturating_add(1) >= target_fps
        };
        if same_size && refresh_satisfied {
            return Ok(None);
        }
        let unchanged = |mode: &DEVMODEW| same_size && mode.dmDisplayFrequency == current_hz;
        let modes = ranked_modes(
            &original,
            target,
            target_fps,
            virtual_display,
            candidates(&device, &original),
        );
        let Some(mode) = modes.into_iter().find(|mode| {
            unchanged(mode) || change(&device, *mode, CDS_TEST) == DISP_CHANGE_SUCCESSFUL
        }) else {
            return if same_size { Ok(None) } else { Err("远端显示器不支持该分辨率".into()) };
        };
        if unchanged(&mode) {
            return Ok(None);
        }
        if virtual_display
            && (!virtual_display::is_owned(name)
                || !read_mode(&device, ENUM_CURRENT_SETTINGS).is_some_and(|mode| {
                    mode.dmPelsWidth == original.dmPelsWidth
                        && mode.dmPelsHeight == original.dmPelsHeight
                        && mode.dmDisplayFrequency == current_hz
                }))
        {
            return Err("远端虚拟显示器已变更，请重新选择".into());
        }
        let result = change(&device, mode, CDS_TYPE(0));
        if result != DISP_CHANGE_SUCCESSFUL {
            let setting = if virtual_display { "显示模式" } else { "分辨率" };
            return Err(format!("切换远端{setting}失败（Windows {}）", result.0));
        }
        Ok(Some(Self {
            device: name.to_owned(),
            original: Some(original),
            target,
            refresh_hz: mode.dmDisplayFrequency,
            virtual_display,
        }))
    }

    pub fn confirm(mut self) {
        self.original = None;
    }

    pub fn restore(mut self) -> bool {
        self.restore_original()
    }

    fn restore_original(&mut self) -> bool {
        let Some(original) = self.original.take() else {
            return false;
        };
        let device = device_name(&self.device);
        if !read_mode(&device, ENUM_CURRENT_SETTINGS).is_some_and(|mode| {
            Resolution::of(&mode) == Some(self.target)
                && mode.dmDisplayFrequency == self.refresh_hz
        }) || (self.virtual_display && !virtual_display::is_owned(&self.device)) {
            return false;
        }
        change(&device, original, CDS_TYPE(0)) == DISP_CHANGE_SUCCESSFUL
    }
}

#[cfg(all(test, windows))]
#[test]
fn mode_priority_recovers_from_low_refresh_and_preserves_faster_displays() {
    let mode = |hz| DEVMODEW { dmDisplayFrequency: hz, ..Default::default() };
    assert!(mode_priority(&mode(60), 60) < mode_priority(&mode(17), 60));
    assert!(mode_priority(&mode(59), 60) < mode_priority(&mode(30), 60));
    assert!(mode_priority(&mode(60), 144) < mode_priority(&mode(30), 144));
    assert!(mode_priority(&mode(144), 144) < mode_priority(&mode(60), 144));
    assert!(mode_priority(&mode(60), 60) < mode_priority(&mode(144), 60));
}

#[cfg(all(test, windows))]
#[test]
fn virtual_refresh_matches_the_user_target_in_either_direction() {
    let size = Resolution(1920, 1080);
    let large = Resolution(2560, 1440);
    let mode = |size: Resolution, hz| DEVMODEW {
        dmPelsWidth: size.0.into(),
        dmPelsHeight: size.1.into(),
        dmDisplayFrequency: hz,
        ..Default::default()
    };
    let available = [
        mode(size, 1),
        mode(size, 48),
        mode(size, 60),
        mode(size, 120),
        mode(large, 47),
        mode(large, 60),
        mode(large, 120),
    ];
    let ranked = |active, target, fps, virtual_display| {
        ranked_modes(&mode(size, active), target, fps, virtual_display, available.into_iter())
            .into_iter()
            .map(|mode| mode.dmDisplayFrequency)
            .collect::<Vec<_>>()
    };
    assert_eq!(ranked(120, size, 60, true)[0], 60);
    assert_eq!(ranked(48, size, 120, true)[0], 120);
    assert_eq!(ranked(120, large, 48, true), [47, 60, 120]);
    assert_eq!(ranked(120, size, 55, true)[0], 60);
    assert_eq!(ranked(90, size, 85, true)[0], 90);
    assert_eq!(ranked(1, size, 1, true), [48, 60, 120]);
    assert_eq!(ranked(120, large, 48, false), [120, 60, 47]);
    assert!(ranked(120, size, 60, false).is_empty());
}

#[cfg(windows)]
impl Drop for DisplayChange {
    fn drop(&mut self) {
        self.restore_original();
    }
}
