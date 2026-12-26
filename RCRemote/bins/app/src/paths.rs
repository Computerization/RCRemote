use std::path::PathBuf;
use std::sync::OnceLock;

static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(windows)]
fn is_writable(dir: &std::path::Path) -> bool {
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

fn portable_root() -> PathBuf {
    exe_dir().join("RCRemote-Data")
}

#[cfg(windows)]
fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    known_folder_for(id, windows::Win32::Foundation::HANDLE::default())
}

#[cfg(windows)]
fn known_folder_for(
    id: &windows::core::GUID,
    token: windows::Win32::Foundation::HANDLE,
) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    let folder = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, token).ok()? };
    let path = unsafe { folder.to_string().ok().map(PathBuf::from) };
    unsafe { CoTaskMemFree(Some(folder.0.cast())) };
    path
}

#[cfg(windows)]
#[path = "../../windows_install.rs"]
pub(crate) mod windows_install;

#[cfg(windows)]
pub(crate) fn machine_exe() -> Option<PathBuf> {
    windows_install::machine_exe().ok()
}

#[cfg(windows)]
pub(crate) fn is_machine_install() -> bool {
    machine_exe().is_some_and(|installed| {
        std::env::current_exe()
            .is_ok_and(|running| crate::secure_desktop::same_path(&installed, &running))
    })
}

#[cfg(windows)]
pub(crate) fn legacy_migration_pending() -> bool {
    !is_machine_install() && exe_dir().join("rcr-machine-migration").is_file()
}

#[cfg(windows)]
fn local_app_data() -> PathBuf {
    use windows::Win32::UI::Shell::FOLDERID_LocalAppData;
    known_folder(&FOLDERID_LocalAppData)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(windows)]
pub(crate) fn windows_profile() -> PathBuf {
    local_app_data().join("RCRemote")
}

#[cfg(windows)]
pub(crate) fn windows_profile_for(token: windows::Win32::Foundation::HANDLE) -> Option<PathBuf> {
    use windows::Win32::UI::Shell::FOLDERID_LocalAppData;
    known_folder_for(&FOLDERID_LocalAppData, token).map(|path| path.join("RCRemote"))
}

#[cfg(windows)]
pub(crate) fn remember_legacy_profile(exe: &std::path::Path) -> std::io::Result<()> {
    let profile = windows_profile();
    migration::write_source_record(&profile, exe)
}

#[cfg(windows)]
fn windows_root() -> PathBuf {
    let base = local_app_data();
    let profile = base.join("RCRemote");
    if is_machine_install() {
        let committed = std::env::var_os("RCR_MACHINE_CANDIDATE").is_none();
        if let Err(error) = migration::run(&base, &profile, committed) {
            rcremote::warn2!(
                "[install] legacy profile migration incomplete: {:?}",
                error.kind()
            );
            if !committed {
                std::process::exit(1);
            }
        }
        return profile;
    }
    let portable = portable_root();
    if is_writable(&portable) {
        return portable;
    }
    profile
}

#[cfg(not(windows))]
fn platform_root() -> PathBuf {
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

pub fn data_root() -> &'static PathBuf {
    DATA_ROOT.get_or_init(|| {
        #[cfg(windows)]
        let root = windows_root();
        #[cfg(not(windows))]
        let root = platform_root();
        let _ = std::fs::create_dir_all(&root);
        root
    })
}

pub fn is_portable() -> bool {
    *data_root() == portable_root()
}

pub fn logs_dir() -> PathBuf {
    data_root().join("logs")
}

pub fn received_dir() -> PathBuf {
    data_root().join("received")
}

pub fn direct_dir() -> PathBuf {
    #[cfg(windows)]
    let desktop = known_folder(&windows::Win32::UI::Shell::FOLDERID_Desktop);
    #[cfg(not(windows))]
    let desktop = std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Desktop"));
    desktop.filter(|dir| dir.is_dir()).unwrap_or_else(received_dir)
}

pub fn shared_dir() -> PathBuf {
    data_root().join("shared")
}

pub fn ensure_dirs() {
    #[cfg(windows)]
    redirect_migrated_install();
    let _ = std::fs::create_dir_all(logs_dir());
    let _ = std::fs::create_dir_all(received_dir());
    let _ = std::fs::create_dir_all(shared_dir());
}

#[cfg(windows)]
fn redirect_migrated_install() {
    if !legacy_migration_pending() || !exe_dir().join("rcr-machine-migrated").is_file() {
        return;
    }
    let Some(exe) = machine_exe() else { return };
    // The installed launcher independently refuses an elevated token.
    let launcher = exe.with_file_name("rcr-updater.exe");
    if launcher.is_file() && exe.is_file() {
        if std::process::Command::new(launcher)
            .arg("--launch-installed")
            .args(std::env::args_os().skip(1))
            .status()
            .is_ok_and(|status| status.success())
        {
            std::process::exit(0);
        }
    }
}

#[cfg(windows)]
mod migration {
    use std::fs::{self, Metadata, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Component, Path, PathBuf, Prefix};
    use windows::Win32::Storage::FileSystem::{
        GetDriveTypeW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    const REPARSE_POINT: u32 = 0x400;
    const SOURCE_RECORD: &str = ".machine-profile-source";

    pub(super) fn write_source_record(profile: &Path, exe: &Path) -> io::Result<()> {
        let legacy = exe.to_str().ok_or(io::ErrorKind::InvalidData)?;
        let _legacy = pin_legacy_source(exe)?;
        fs::create_dir_all(profile)?;
        let _profile = pin(profile, true)?;
        let pending = profile.join(format!(".profile-source-{}", rcremote::crypto::gen_token()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        let written = file
            .write_all(legacy.as_bytes())
            .and_then(|_| file.sync_all());
        drop(file);
        let result = written.and_then(|_| fs::rename(&pending, profile.join(SOURCE_RECORD)));
        if result.is_err() {
            let _ = fs::remove_file(&pending);
        }
        result
    }

    fn plain_dir(path: &Path) -> io::Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(info) => Ok(is_plain(&info) && info.is_dir()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn is_plain(info: &Metadata) -> bool {
        info.file_attributes() & REPARSE_POINT == 0
    }

    fn pin(path: &Path, directory: bool) -> io::Result<fs::File> {
        let flags = FILE_FLAG_OPEN_REPARSE_POINT.0
            | if directory {
                FILE_FLAG_BACKUP_SEMANTICS.0
            } else {
                0
            };
        let file = OpenOptions::new()
            .read(true)
            .share_mode(if directory { 1 | 2 } else { 1 })
            .custom_flags(flags)
            .open(path)?;
        let metadata = file.metadata()?;
        if !is_plain(&metadata)
            || (directory && !metadata.is_dir())
            || (!directory && !metadata.is_file())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(file)
    }

    fn pin_legacy_source(exe: &Path) -> io::Result<Vec<fs::File>> {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        let mut components = exe.components();
        let prefix = components.next();
        if !matches!(prefix, Some(Component::Prefix(p)) if
            matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
            || components.next() != Some(Component::RootDir)
            || !components.all(|part| {
                matches!(part, Component::Normal(name)
                if !name.to_string_lossy().contains(':'))
            })
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut parents: Vec<_> = exe.ancestors().skip(1).filter(|p| p.has_root()).collect();
        parents.reverse();
        let root = parents.first().ok_or(io::ErrorKind::InvalidData)?;
        let root: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != 3 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut pins = parents
            .into_iter()
            .map(|p| pin(p, true))
            .collect::<io::Result<Vec<_>>>()?;
        pins.push(pin(exe, false)?);
        Ok(pins)
    }

    pub(super) fn run(base: &Path, profile: &Path, committed: bool) -> io::Result<()> {
        let source_record = profile.join(SOURCE_RECORD);
        let marker = profile.join(".machine-profile-migrated");
        if marker.is_file() && !source_record.is_file() {
            return Ok(());
        }
        fs::create_dir_all(profile)?;
        let _profile = pin(profile, true)?;
        let lock = profile.join(".machine-profile-migration.lock");
        let _lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(0x00200000) // FILE_FLAG_OPEN_REPARSE_POINT
            .open(lock)?;
        if marker.is_file() && !source_record.is_file() {
            return Ok(());
        }
        let legacy = match pin(&source_record, false).and_then(|file| {
            let mut value = String::new();
            file.take(131073).read_to_string(&mut value)?;
            if value.len() > 131072 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(value)
        }) {
            Ok(path) => {
                let path = PathBuf::from(path);
                if !path.is_absolute()
                    || !path
                        .file_name()
                        .is_some_and(|name| name.eq_ignore_ascii_case("rcr.exe"))
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                path
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                base.join("Programs").join("RCRemote").join("rcr.exe")
            }
            Err(error) => return Err(error),
        };
        let source = legacy.with_file_name("RCRemote-Data");
        match pin_legacy_source(&legacy) {
            Ok(_legacy_pins) => match pin(&source, true) {
                Ok(_source_pin) => merge_missing(&source, profile)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound && !source_record.is_file() => {}
            Err(e) => return Err(e),
        }
        if committed {
            retarget_startup(&legacy)?;
            if !marker.is_file() {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(marker)?;
            }
            if source_record.is_file() {
                fs::remove_file(source_record)?;
            }
        }
        Ok(())
    }

    fn merge_missing(source: &Path, target: &Path) -> io::Result<()> {
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let from = entry.path();
            let to = target.join(entry.file_name());
            let info = fs::symlink_metadata(&from)?;
            if !is_plain(&info) {
                continue;
            }
            if info.is_dir() {
                match fs::create_dir(&to) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                if plain_dir(&to)? {
                    let _source_pin = pin(&from, true)?;
                    merge_missing(&from, &to)?;
                }
            } else if info.is_file() {
                // Hard-link publication is atomic and never overwrites an existing
                // preference. The temporary copy and destination share a volume.
                if fs::symlink_metadata(&to).is_ok() {
                    continue;
                }
                let pending =
                    target.join(format!(".profile-copy-{}", rcremote::crypto::gen_token()));
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&pending)?;
                let result = (|| {
                    let mut input = pin(&from, false)?;
                    io::copy(&mut input, &mut output)?;
                    output.sync_all()?;
                    drop(output);
                    match fs::hard_link(&pending, &to) {
                        Ok(()) => Ok(()),
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                        Err(e) => Err(e),
                    }
                })();
                let _ = fs::remove_file(pending);
                result?;
            }
        }
        Ok(())
    }

    fn retarget_startup(legacy: &Path) -> io::Result<()> {
        use std::os::windows::ffi::OsStringExt;
        use windows::core::w;
        use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

        // Only the old Inno default installation's Run entry belongs to this migration.
        let mut text = vec![0u16; 32768];
        let mut bytes = (text.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
                w!("RCRemote"),
                RRF_RT_REG_SZ,
                None,
                Some(text.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status.0 as i32));
        }
        let end = (bytes as usize / 2).saturating_sub(1);
        let value = std::ffi::OsString::from_wide(&text[..end]);
        let value = value.to_string_lossy();
        if let Some(path) = value
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'))
        {
            if crate::secure_desktop::same_path(Path::new(path), legacy) {
                crate::preferences::set_startup(true).map_err(io::Error::other)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn imports_nested_bytes_resumes_and_keeps_existing_preferences() {
            let base =
                std::env::temp_dir().join(format!("rcr-profile-{}", rcremote::crypto::gen_token()));
            let source = base.join("old");
            let profile = base.join("new");
            fs::create_dir_all(source.join("received")).unwrap();
            fs::create_dir_all(&profile).unwrap();
            fs::write(source.join("received").join("file"), b"attachment").unwrap();
            let secret = b"sample fixture protected by this Windows account";
            let protected = crate::dpapi::protected(secret, true).unwrap();
            fs::write(source.join("relay-v2.dpapi"), &protected).unwrap();
            fs::write(source.join("appearance"), b"old").unwrap();
            fs::write(profile.join("appearance"), b"current").unwrap();
            merge_missing(&source, &profile).unwrap();
            merge_missing(&source, &profile).unwrap();
            assert_eq!(
                fs::read(profile.join("received").join("file")).unwrap(),
                b"attachment"
            );
            let imported = fs::read(profile.join("relay-v2.dpapi")).unwrap();
            assert_eq!(imported, protected);
            assert_eq!(crate::dpapi::protected(&imported, false).unwrap(), secret);
            assert_eq!(fs::read(profile.join("appearance")).unwrap(), b"current");
            assert!(source.join("relay-v2.dpapi").exists());
            fs::remove_dir_all(base).unwrap();
        }

        #[test]
        fn rejects_unc_legacy_sources_before_opening_them() {
            assert!(matches!(
                pin_legacy_source(Path::new(r"\\example.invalid\share\rcr.exe")),
                Err(error) if error.kind() == io::ErrorKind::InvalidData
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_root_is_absolute() {
        let p = data_root();
        assert!(p.is_absolute() || !p.starts_with("."));
    }

    #[test]
    fn subdirs_live_under_root() {
        assert!(logs_dir().starts_with(data_root()));
        assert!(received_dir().starts_with(data_root()));
    }
}
