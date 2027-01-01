use crate::tr;
use std::path::PathBuf;
use windows::core::HSTRING;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::*;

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
            let title = HSTRING::from(tr!(
                "选择要发送到远端的文件",
                "Choose Files to Send to the Remote Device"
            ));
            let send = HSTRING::from(tr!("发送文件", "Send Files"));
            dialog.SetTitle(&title)?;
            dialog.SetOkButtonLabel(&send)?;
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
