//! The Windows download-folder picker: the shell's folder dialog (IFileOpenDialog).

use std::path::{Path, PathBuf};

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM,
    FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, SetForegroundWindow, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::download::FolderPickerError;

/// Shows the folder dialog and blocks until it closes; `Ok(None)` when cancelled. Runs COM on
/// its own thread, since the dialog needs a single-threaded apartment.
pub fn pick_folder(initial_dir: &Path) -> Result<Option<PathBuf>, FolderPickerError> {
    let initial = initial_dir.to_path_buf();
    std::thread::spawn(move || unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .map_err(failed)?;
        let result = show(&initial);
        CoUninitialize();
        result
    })
    .join()
    .map_err(|_| FolderPickerError::Failed("the folder dialog thread panicked".into()))?
}

unsafe fn show(initial: &Path) -> Result<Option<PathBuf>, FolderPickerError> {
    let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(failed)?;
    let options = dialog.GetOptions().map_err(failed)?;
    dialog
        .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
        .map_err(failed)?;
    dialog.SetTitle(w!("Choose Cider Lossless Download Folder")).map_err(failed)?;
    let initial = HSTRING::from(initial.as_os_str());
    if let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(&initial, None) {
        let _ = dialog.SetFolder(&folder);
    }

    // The engine runs in the background, so Windows won't bring a window it opens to the front.
    // A topmost owner keeps the dialog above Cider instead of behind it.
    let owner = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        w!("STATIC"),
        w!(""),
        WS_POPUP,
        0,
        0,
        0,
        0,
        None,
        None,
        None,
        None,
    )
    .ok();
    if let Some(owner) = owner {
        let _ = SetForegroundWindow(owner);
    }
    let shown = dialog.Show(owner.or(Some(HWND::default())));
    if let Some(owner) = owner {
        let _ = DestroyWindow(owner);
    }
    match shown {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
        Err(e) => return Err(failed(e)),
    }

    let path = dialog.GetResult().and_then(|item| item.GetDisplayName(SIGDN_FILESYSPATH)).map_err(failed)?;
    let chosen = path.to_string();
    CoTaskMemFree(Some(path.0 as _));
    chosen.map(|p| Some(PathBuf::from(p))).map_err(|e| FolderPickerError::Failed(e.to_string()))
}

fn failed(e: windows::core::Error) -> FolderPickerError {
    FolderPickerError::Failed(e.message())
}
