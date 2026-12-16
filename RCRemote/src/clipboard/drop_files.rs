use std::ffi::{CStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use windows::core::PCSTR;
use windows::Win32::UI::Shell::SHAnsiToUnicode;

const HEADER_LEN: usize = 20;
pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
// Bound per-path allocations as well as the size of the native block.
const MAX_PATHS: usize = 16_384;

pub(super) fn encode(paths: &[PathBuf]) -> Option<Vec<u8>> {
    if paths.is_empty() || paths.len() > MAX_PATHS {
        return None;
    }

    let mut bytes = vec![0; HEADER_LEN];
    bytes[..4].copy_from_slice(&(HEADER_LEN as u32).to_le_bytes()); // pFiles
    bytes[16..20].copy_from_slice(&1u32.to_le_bytes()); // fWide
    for path in paths {
        if !path.is_absolute() {
            return None;
        }
        for unit in path.as_os_str().encode_wide() {
            // Leave room for both the filename and list terminators.
            if unit == 0 || bytes.len() >= MAX_BYTES - 4 {
                return None;
            }
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&[0; 2]);
    }
    bytes.extend_from_slice(&[0; 2]);
    Some(bytes)
}

pub(super) fn decode(bytes: &[u8]) -> Option<Vec<PathBuf>> {
    let header = bytes.get(..HEADER_LEN)?;
    let offset = u32::from_le_bytes(header[..4].try_into().ok()?) as usize;
    if offset < HEADER_LEN || bytes.len() > MAX_BYTES {
        return None;
    }
    let list = bytes.get(offset..)?;
    if header[16..20] == [0; 4] {
        return decode_paths(list.iter().copied(), ansi_path);
    }
    if offset % 2 != 0 {
        return None;
    }
    let units = list
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
    decode_paths(units, |terminated| {
        Some(OsString::from_wide(&terminated[..terminated.len() - 1]).into())
    })
}

fn decode_paths<T: Copy + Default + PartialEq>(
    units: impl Iterator<Item = T>,
    mut path_from_terminated: impl FnMut(&[T]) -> Option<PathBuf>,
) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut name = Vec::new();
    for unit in units {
        name.push(unit);
        if unit != T::default() {
            continue;
        }
        if name.len() == 1 {
            return (!paths.is_empty()).then_some(paths);
        }
        if paths.len() == MAX_PATHS {
            return None;
        }
        let path = path_from_terminated(&name)?;
        if !path.is_absolute() {
            return None;
        }
        paths.push(path);
        name.clear();
    }
    None
}

fn ansi_path(terminated: &[u8]) -> Option<PathBuf> {
    // Shell converts legacy DROPFILES strings from the system ANSI code page.
    let name = CStr::from_bytes_with_nul(terminated).ok()?;
    let mut wide = vec![0; terminated.len()];
    let written = unsafe { SHAnsiToUnicode(PCSTR(name.as_ptr().cast()), &mut wide) };
    let written = usize::try_from(written).ok()?;
    let name = wide.get(..written)?.strip_suffix(&[0])?;
    Some(OsString::from_wide(name).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::ClipboardMemory;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    #[test]
    fn unicode_file_list_round_trips_and_is_readable_by_the_shell() {
        let mut long_path: Vec<u16> = r"\\?\C:\folder\".encode_utf16().collect();
        long_path.extend(std::iter::repeat_n(u16::from(b'a'), 260));
        long_path.push(0xd800); // A Windows filename can contain a lone surrogate.
        let paths = [
            PathBuf::from(r"\\server\share\文件🦀.txt"),
            OsString::from_wide(&long_path).into(),
        ];
        let bytes = encode(&paths).unwrap();
        assert_eq!(decode(&bytes).as_deref(), Some(paths.as_slice()));

        // Query an owned test block without modifying the clipboard.
        unsafe {
            let memory = ClipboardMemory::new(&bytes).unwrap();
            let drop = HDROP(memory.0 .0);
            assert_eq!(DragQueryFileW(drop, u32::MAX, None), paths.len() as u32);
            for (index, path) in paths.iter().enumerate() {
                let expected: Vec<u16> = path.as_os_str().encode_wide().collect();
                let mut name = vec![0; expected.len() + 1];
                let len = DragQueryFileW(drop, index as u32, Some(&mut name)) as usize;
                assert_eq!(len, expected.len());
                assert_eq!(&name[..len], expected);
                assert_eq!(name[len], 0);
            }
        }
    }

    #[test]
    fn reads_legacy_ansi_paths_at_the_recorded_offset() {
        let mut bytes = vec![0; HEADER_LEN + 3];
        bytes[..4].copy_from_slice(&((HEADER_LEN + 3) as u32).to_le_bytes());
        bytes.extend_from_slice(b"C:\\file.txt\0D:\\folder\0\0padding");
        let expected = [PathBuf::from(r"C:\file.txt"), PathBuf::from(r"D:\folder")];
        assert_eq!(decode(&bytes).as_deref(), Some(expected.as_slice()));
    }

    #[test]
    fn rejects_truncated_and_invalid_native_lists() {
        let bytes = encode(&[PathBuf::from(r"C:\file.txt")]).unwrap();
        for len in 0..bytes.len() {
            assert!(decode(&bytes[..len]).is_none(), "accepted {len} bytes");
        }
        for offset in [0, HEADER_LEN as u32 - 1, HEADER_LEN as u32 + 1, u32::MAX] {
            let mut invalid = bytes.clone();
            invalid[..4].copy_from_slice(&offset.to_le_bytes());
            assert!(decode(&invalid).is_none(), "accepted offset {offset}");
        }
        let mut empty = bytes[..HEADER_LEN].to_vec();
        empty.extend_from_slice(&[0; 4]);
        assert!(decode(&empty).is_none());
    }

    #[test]
    fn rejects_invalid_write_paths_before_publication() {
        assert!(encode(&[]).is_none());
        assert!(encode(&[PathBuf::from(r"C:relative.txt")]).is_none());
        assert!(encode(&[PathBuf::from("C:\\bad\0name")]).is_none());
    }
}
