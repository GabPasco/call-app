//! Native file dialogs. Windows wants them on a single-threaded COM apartment that pumps
//! messages, so each runs on a thread of its own while the caller waits.

use std::path::PathBuf;

use anyhow::Result;

/// Ask for files to attach; empty when cancelled.
pub(super) fn open() -> Result<Vec<PathBuf>> {
    #[cfg(windows)]
    {
        win::on_dialog_thread(win::open)
    }
    #[cfg(not(windows))]
    anyhow::bail!("Choosing files isn't supported on this platform yet. Drop them on the window instead")
}

/// Ask where to save a file with one of `extensions` (none: it has no extension); `None`
/// when cancelled.
pub(super) fn save(name: &str, extensions: &[String]) -> Result<Option<PathBuf>> {
    #[cfg(windows)]
    {
        let (name, extensions) = (name.to_string(), extensions.to_vec());
        win::on_dialog_thread(move || win::save(&name, &extensions))
    }
    #[cfg(not(windows))]
    {
        let _ = (name, extensions);
        anyhow::bail!("Saving files isn't supported on this platform yet")
    }
}

#[cfg(windows)]
mod win {
    use std::path::PathBuf;

    use anyhow::{Result, anyhow};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FileOpenDialog, FileSaveDialog,
        IFileDialog, IFileOpenDialog, IFileSaveDialog, IShellItem, SIGDN_FILESYSPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    use windows::core::{HSTRING, Interface, PCWSTR};

    use crate::attach::{IMAGE_EXTENSIONS, VIDEO_EXTENSIONS};

    pub(super) fn on_dialog_thread<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
        std::thread::Builder::new()
            .name("file-dialog".into())
            .spawn(move || {
                // SAFETY: a fresh thread joins a single-threaded apartment, and leaves it
                // after `f` has dropped every COM object it made.
                let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
                let result = f();
                if com.is_ok() {
                    // SAFETY: balances the successful CoInitializeEx above.
                    unsafe { CoUninitialize() };
                }
                result
            })?
            .join()
            .map_err(|_| anyhow!("The file dialog failed"))?
            .map_err(|e| {
                tracing::warn!("file dialog: {e:#}");
                anyhow!("The file dialog couldn't be opened")
            })
    }

    /// Our window, if the user is in it: the dialog then stays on top of it.
    fn owner() -> Option<HWND> {
        // SAFETY: plain queries with a valid out-parameter.
        unsafe {
            let window = GetForegroundWindow();
            let mut process = 0;
            GetWindowThreadProcessId(window, Some(&mut process));
            (process == std::process::id()).then_some(window)
        }
    }

    fn patterns<S: std::fmt::Display>(extensions: &[S]) -> HSTRING {
        extensions.iter().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(";").into()
    }

    /// Show the dialog; `false` when cancelled.
    fn show(dialog: &IFileDialog, filters: &[(HSTRING, HSTRING)]) -> Result<bool> {
        let specs: Vec<_> = filters
            .iter()
            .map(|(name, spec)| COMDLG_FILTERSPEC { pszName: PCWSTR(name.as_ptr()), pszSpec: PCWSTR(spec.as_ptr()) })
            .collect();
        // SAFETY: COM calls on a live dialog; the strings in `specs` outlive the call.
        unsafe {
            dialog.SetFileTypes(&specs)?;
            match dialog.Show(owner()) {
                Ok(()) => Ok(true),
                Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Ok(false),
                Err(e) => Err(e.into()),
            }
        }
    }

    fn path_of(item: &IShellItem) -> Result<PathBuf> {
        // SAFETY: the returned string is NUL-terminated and ours to free, once.
        unsafe {
            let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = PathBuf::from(HSTRING::from_wide(name.as_wide()).to_os_string());
            CoTaskMemFree(Some(name.as_ptr().cast()));
            Ok(path)
        }
    }

    pub(super) fn open() -> Result<Vec<PathBuf>> {
        // SAFETY: COM calls on objects made here, on an initialized thread.
        unsafe {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(
                dialog.GetOptions()? | FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR,
            )?;
            dialog.SetTitle(&HSTRING::from("Send files"))?;
            let filters = [
                ("All files".into(), "*.*".into()),
                ("Images and videos".into(), patterns(&[IMAGE_EXTENSIONS, VIDEO_EXTENSIONS].concat())),
            ];
            if !show(&dialog.cast()?, &filters)? {
                return Ok(Vec::new());
            }
            let items = dialog.GetResults()?;
            (0..items.GetCount()?).map(|i| path_of(&items.GetItemAt(i)?)).collect()
        }
    }

    pub(super) fn save(name: &str, extensions: &[String]) -> Result<Option<PathBuf>> {
        // SAFETY: COM calls on objects made here, on an initialized thread.
        unsafe {
            let dialog: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR)?;
            dialog.SetFileName(&HSTRING::from(name))?;
            let mut filters = Vec::new();
            if let Some(usual) = extensions.first() {
                dialog.SetDefaultExtension(&HSTRING::from(usual))?;
                filters.push((HSTRING::from(format!("{} file", usual.to_uppercase())), patterns(extensions)));
            }
            filters.push(("All files".into(), "*.*".into()));
            if !show(&dialog.cast()?, &filters)? {
                return Ok(None);
            }
            Ok(Some(path_of(&dialog.GetResult()?)?))
        }
    }
}
