//! Windows-native multi-file picker for the clickable DROP / Import control.
//!
//! The picker is the standard `IFileOpenDialog`; no third-party GUI runtime or
//! `rfd` helper is bundled. Cancel is a normal empty result, never an error
//! banner.

use std::ffi::c_void;
use std::path::PathBuf;

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
    FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, SIGDN_FILESYSPATH,
};

use super::decode::ENABLE_PROPRIETARY_PREVIEW;

/// Shows the native multi-select open dialog owned by `owner` (a raw Win32
/// HWND when available). Returns selected file-system paths, or an empty Vec
/// when the user cancels.
pub fn pick_files(owner: Option<isize>) -> Result<Vec<PathBuf>, String> {
    // The UI thread is normally already STA. S_OK/S_FALSE both require a
    // matching CoUninitialize; an already-initialised apartment with another
    // model can still show the dialog, so only uninitialise our own call.
    let should_uninitialise = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let result = show_open_dialog(owner);
    if should_uninitialise {
        // SAFETY: balances the successful CoInitializeEx above on the same
        // UI thread after every dialog COM reference has been released.
        unsafe { CoUninitialize() };
    }
    result
}

fn show_open_dialog(owner: Option<isize>) -> Result<Vec<PathBuf>, String> {
    // SAFETY: FileOpenDialog is the documented CLSID for the native shell
    // open dialog and the UI thread owns the resulting STA objects.
    let dialog: IFileOpenDialog = unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL) }
        .map_err(|error| format!("Could not create the Windows file picker: {error}"))?;

    let all_types = if ENABLE_PROPRIETARY_PREVIEW {
        w!("*.png;*.jpg;*.jpeg;*.pdf;*.sai2;*.psb;*.psd")
    } else {
        w!("*.png;*.jpg;*.jpeg;*.pdf")
    };
    let filters = [
        COMDLG_FILTERSPEC {
            pszName: w!("Images, PDF and supported projects"),
            pszSpec: all_types,
        },
        COMDLG_FILTERSPEC {
            pszName: w!("PNG / JPG images"),
            pszSpec: w!("*.png;*.jpg;*.jpeg"),
        },
        COMDLG_FILTERSPEC {
            pszName: w!("All files"),
            pszSpec: w!("*.*"),
        },
    ];

    // SAFETY: every method below is a COM call on the live dialog created in
    // this function; the filter array and title outlive the calls.
    unsafe {
        dialog
            .SetTitle(&HSTRING::from("Import reference into Value Lens"))
            .map_err(|error| format!("Could not configure the file picker title: {error}"))?;
        dialog
            .SetFileTypes(&filters)
            .map_err(|error| format!("Could not configure the file picker filters: {error}"))?;
        let options = dialog
            .GetOptions()
            .map_err(|error| format!("Could not read the file picker options: {error}"))?
            | FOS_FILEMUSTEXIST
            | FOS_PATHMUSTEXIST
            | FOS_FORCEFILESYSTEM
            | FOS_NOCHANGEDIR
            | FOS_ALLOWMULTISELECT;
        dialog
            .SetOptions(options)
            .map_err(|error| format!("Could not configure the file picker options: {error}"))?;
    }

    let owner_window = owner
        .map(|raw| HWND(raw as *mut c_void))
        .unwrap_or(HWND(std::ptr::null_mut()));
    if let Err(error) = unsafe { dialog.Show(owner_window) } {
        if error.code() == windows::core::HRESULT::from_win32(ERROR_CANCELLED.0) {
            return Ok(Vec::new());
        }
        return Err(format!("The Windows file picker failed: {error}"));
    }

    let results = unsafe { dialog.GetResults() }
        .map_err(|error| format!("Could not read the selected files: {error}"))?;
    let count = unsafe { results.GetCount() }
        .map_err(|error| format!("Could not count the selected files: {error}"))?;
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        let item = unsafe { results.GetItemAt(index) }
            .map_err(|error| format!("Could not read selected file {index}: {error}"))?;
        let path = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
            .map_err(|error| format!("Could not resolve selected file {index}: {error}"))?;
        // SAFETY: the shell owns this PWSTR until `path` is dropped; to_string
        // copies it into a Rust String immediately.
        let path = unsafe { path.to_string() }
            .map_err(|error| format!("Selected path is not valid UTF-16: {error}"))?;
        paths.push(PathBuf::from(path));
    }
    Ok(paths)
}
