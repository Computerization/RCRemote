//! Resolves a GDI display source to its active DISPLAYCONFIG target adapters.

use std::mem::size_of;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID};

// Local Windows SDK bindings since the app does not enable Win32_Devices_Display.
const QDC_ONLY_ACTIVE_PATHS: u32 = 2;
const DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME: i32 = 1;
const DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME: i32 = 4;
const INSTANCE_PATH: &str = "SWD#RCRemote#VirtualDisplay";

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PathSourceInfo {
    adapter: LUID,
    id: u32,
    mode_index: u32,
    status_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PathTargetInfo {
    adapter: LUID,
    id: u32,
    mode_index: u32,
    output_technology: i32,
    rotation: i32,
    scaling: i32,
    refresh_numerator: u32,
    refresh_denominator: u32,
    scan_line_ordering: i32,
    target_available: i32,
    status_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PathInfo {
    source: PathSourceInfo,
    target: PathTargetInfo,
    flags: u32,
}

// QueryDisplayConfig also writes a mode array. Its header is 16 bytes and its
// largest union member is the 48-byte target mode, aligned to 8 bytes.
#[repr(C, align(8))]
#[derive(Clone, Copy, Default)]
struct ModeInfo([u64; 8]);

#[repr(C)]
struct DeviceInfo<T> {
    kind: i32,
    size: u32,
    adapter: LUID,
    id: u32,
    value: T,
}

#[link(name = "user32")]
extern "system" {
    fn GetDisplayConfigBufferSizes(flags: u32, paths: *mut u32, modes: *mut u32) -> i32;
    fn QueryDisplayConfig(
        flags: u32,
        path_count: *mut u32,
        paths: *mut PathInfo,
        mode_count: *mut u32,
        modes: *mut ModeInfo,
        topology: *mut i32,
    ) -> i32;
    fn DisplayConfigGetDeviceInfo(request: *mut DeviceInfo<()>) -> i32;
}

fn active_paths() -> Option<Vec<PathInfo>> {
    // A topology change between these two calls can invalidate the counts.
    for _ in 0..3 {
        let (mut path_count, mut mode_count) = (0, 0);
        let flags = QDC_ONLY_ACTIVE_PATHS;
        let result =
            unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if result as u32 != ERROR_SUCCESS.0 || path_count == 0 {
            return None;
        }
        let mut paths = vec![PathInfo::default(); path_count as usize];
        let mut modes = vec![ModeInfo::default(); mode_count as usize];
        let result = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        match result as u32 {
            result if result == ERROR_SUCCESS.0 => {
                paths.truncate(path_count as usize);
                return Some(paths);
            }
            result if result == ERROR_INSUFFICIENT_BUFFER.0 => {}
            _ => return None,
        }
    }
    None
}

fn device_info<const N: usize>(kind: i32, adapter: LUID, id: u32) -> Option<String> {
    let mut request = DeviceInfo {
        kind,
        size: size_of::<DeviceInfo<[u16; N]>>() as u32,
        adapter,
        id,
        value: [0; N],
    };
    let result = unsafe { DisplayConfigGetDeviceInfo(std::ptr::from_mut(&mut request).cast()) };
    if result as u32 != ERROR_SUCCESS.0 {
        return None;
    }
    let end = request.value.iter().position(|&unit| unit == 0)?;
    String::from_utf16(&request.value[..end]).ok()
}

fn matches_adapter_path(path: &str) -> bool {
    path.strip_prefix(r"\\?\")
        .and_then(|path| path.split_once("#{"))
        .is_some_and(|(instance, _)| instance.eq_ignore_ascii_case(INSTANCE_PATH))
}

pub(super) fn is_owned(device: &str) -> bool {
    let Some(paths) = active_paths() else {
        return false;
    };
    owns_source(
        device,
        &paths,
        |source| {
            device_info::<32>(
                DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                source.adapter,
                source.id,
            )
        },
        |adapter| {
            device_info::<128>(DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME, adapter, 0)
                .is_some_and(|path| matches_adapter_path(&path))
        },
    )
}

fn owns_source(
    device: &str,
    paths: &[PathInfo],
    source_name: impl Fn(&PathSourceInfo) -> Option<String>,
    owns_adapter: impl Fn(LUID) -> bool,
) -> bool {
    let mut found = false;
    for path in paths {
        let Some(source) = source_name(&path.source) else {
            return false;
        };
        if device.eq_ignore_ascii_case(&source) {
            // A cloned source can drive multiple targets. All must belong to RCRemote.
            if !owns_adapter(path.target.adapter) {
                return false;
            }
            found = true;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_the_rcremote_adapter_instance() {
        assert!(matches_adapter_path(
            r"\\?\swd#RCRemote#Virtualdisplay#{1ca05180-a699-450a-9a0c-de4fbe3ddd89}"
        ));
        for path in [
            r"\\?\ROOT#MttVDD#0000#{id}",
            r"\\?\SWD#OtherApp#VirtualDisplay#{id}",
            r"\\?\SWD#RCRemote#VirtualDisplay2#{id}",
            r"\\?\SWD#RCRemote#VirtualDisplay#Other#{id}",
            r"\\?\DISPLAY#SWD#RCRemote#VirtualDisplay#{id}",
            "Virtual Display Driver",
            "",
        ] {
            assert!(!matches_adapter_path(path), "{path}");
        }
    }

    #[test]
    fn requires_every_target_of_the_selected_source_to_be_owned() {
        let virtual_path = PathInfo {
            target: PathTargetInfo {
                adapter: LUID {
                    LowPart: 1,
                    HighPart: 0,
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let physical_path = PathInfo {
            source: PathSourceInfo {
                id: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let cloned_path = PathInfo::default();
        let source_name = |source: &PathSourceInfo| Some(format!(r"\\.\DISPLAY{}", source.id + 1));
        let owns_adapter = |adapter: LUID| adapter.LowPart == 1;
        let check =
            |device, paths: &[PathInfo]| owns_source(device, paths, source_name, owns_adapter);

        assert!(check(r"\\.\DISPLAY1", &[virtual_path]));
        assert!(check(r"\\.\DISPLAY1", &[virtual_path, physical_path]));
        assert!(!check(r"\\.\DISPLAY2", &[virtual_path, physical_path]));
        assert!(!check(r"\\.\DISPLAY1", &[virtual_path, cloned_path]));
        assert!(!check(r"\\.\DISPLAY1", &[]));
        assert!(!owns_source(
            r"\\.\DISPLAY1",
            &[virtual_path],
            |_| None,
            owns_adapter
        ));
    }
}
