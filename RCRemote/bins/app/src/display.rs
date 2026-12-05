//! Display modes advertised by the host and applied to its selected monitor.

use rcremote::assembler::MAX_FRAME_PIXELS;
use rcremote::proto::{Reader, Writer};
#[cfg(windows)]
use std::collections::BTreeSet;
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::*;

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
pub struct DisplayChange {
    device: Vec<u16>,
    original: Option<DEVMODEW>,
    pub target: Resolution,
}

#[cfg(windows)]
impl DisplayChange {
    pub fn apply(monitor: u8, target: Resolution) -> Result<Option<Self>, String> {
        if monitor == rcremote::proto::ALL_MONITORS {
            return Err("请先选择要调整的远端屏幕".into());
        }
        let monitors = crate::capture::enumerate_monitor_infos();
        let info = monitors
            .get(usize::from(monitor))
            .ok_or("找不到要切换的远端显示器")?;
        let device = device_name(&info.name);
        let original = read_mode(&device, ENUM_CURRENT_SETTINGS).ok_or("无法读取远端显示模式")?;
        if Resolution::of(&original) == Some(target) {
            return Ok(None);
        }
        let mut modes: Vec<_> = candidates(&device, &original)
            .filter(|mode| Resolution::of(mode) == Some(target))
            .collect();
        modes.sort_by_key(|mode| {
            let interlaced = unsafe { mode.Anonymous2.dmDisplayFlags } & DM_INTERLACED.0 != 0;
            (
                interlaced,
                mode.dmDisplayFrequency
                    .abs_diff(original.dmDisplayFrequency),
            )
        });
        let mode = modes
            .into_iter()
            .find(|mode| change(&device, *mode, CDS_TEST) == DISP_CHANGE_SUCCESSFUL)
            .ok_or("远端显示器不支持该分辨率")?;
        let result = change(&device, mode, CDS_TYPE(0));
        if result != DISP_CHANGE_SUCCESSFUL {
            return Err(format!("切换远端分辨率失败（Windows {}）", result.0));
        }
        Ok(Some(Self {
            device,
            original: Some(original),
            target,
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
        if read_mode(&self.device, ENUM_CURRENT_SETTINGS)
            .as_ref()
            .and_then(Resolution::of)
            != Some(self.target)
        {
            return false;
        }
        change(&self.device, original, CDS_TYPE(0)) == DISP_CHANGE_SUCCESSFUL
    }
}

#[cfg(windows)]
impl Drop for DisplayChange {
    fn drop(&mut self) {
        self.restore_original();
    }
}
