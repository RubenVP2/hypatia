//! Choosing a file for a Settings Vault export or import, on the player's click. Windows shows
//! its own Save / Open dialog (comdlg32); they block, so callers run them off the UI thread.
//! Elsewhere (development builds), an export goes to Hypatia's config folder and import is off.

use std::path::PathBuf;

/// The main window's handle, so the dialog opens over it. `None` when unavailable.
pub fn owner_of(window: &slint::Window) -> Option<isize> {
    imp::owner_of(window)
}

/// Asks where to write an export, suggesting `default_name`. `None` when cancelled.
pub fn save_path(owner: Option<isize>, title: &str, default_name: &str) -> Option<PathBuf> {
    imp::save_path(owner, title, default_name)
}

/// Asks which export file to import. `None` when cancelled or unsupported.
pub fn open_path(owner: Option<isize>, title: &str) -> Option<PathBuf> {
    imp::open_path(owner, title)
}

/// A file name made of letters, digits, `-` and `_` from `label`, for a suggested export name.
pub fn file_stem(label: &str) -> String {
    let stem: String = label
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    stem.chars().take(40).collect()
}

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    pub fn owner_of(window: &slint::Window) -> Option<isize> {
        let handle = window.window_handle();
        let raw = handle.window_handle().ok()?;
        match raw.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    fn run(owner: Option<isize>, title: &str, default_name: &str, save: bool) -> Option<PathBuf> {
        // Pairs of display name and pattern, each NUL-terminated, the list ending with one more.
        let filter: Vec<u16> = "Hypatia (*.json)\0*.json\0\0".encode_utf16().collect();
        let title = wide(title);
        let ext = wide("json");
        // Long enough for long paths; the suggested name stays well short of it.
        let mut file = vec![0u16; 32 * 1024];
        for (slot, unit) in file.iter_mut().zip(default_name.encode_utf16().take(1000)) {
            *slot = unit;
        }
        let mut ofn = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: owner.map_or(std::ptr::null_mut(), |h| h as HWND),
            lpstrFilter: filter.as_ptr(),
            lpstrFile: file.as_mut_ptr(),
            nMaxFile: file.len() as u32,
            lpstrTitle: title.as_ptr(),
            lpstrDefExt: ext.as_ptr(),
            Flags: OFN_EXPLORER
                | OFN_NOCHANGEDIR
                | OFN_PATHMUSTEXIST
                | if save {
                    OFN_OVERWRITEPROMPT
                } else {
                    OFN_FILEMUSTEXIST
                },
            ..Default::default()
        };
        // SAFETY: every pointer in `ofn` points into a buffer that outlives the call, and
        // `nMaxFile` is the length of `file`. The Explorer dialog hosts shell extensions that
        // expect a single-threaded COM apartment on this (dialog-only) thread.
        let ok = unsafe {
            let com = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            let ok = if save {
                GetSaveFileNameW(&mut ofn)
            } else {
                GetOpenFileNameW(&mut ofn)
            };
            if com >= 0 {
                CoUninitialize();
            }
            ok
        };
        if ok == 0 {
            return None;
        }
        let len = file.iter().position(|&c| c == 0).unwrap_or(file.len());
        Some(PathBuf::from(String::from_utf16_lossy(&file[..len])))
    }

    pub fn save_path(owner: Option<isize>, title: &str, default_name: &str) -> Option<PathBuf> {
        run(owner, title, default_name, true)
    }

    pub fn open_path(owner: Option<isize>, title: &str) -> Option<PathBuf> {
        run(owner, title, "", false)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::PathBuf;

    pub fn owner_of(_window: &slint::Window) -> Option<isize> {
        None
    }

    pub fn save_path(_owner: Option<isize>, _title: &str, default_name: &str) -> Option<PathBuf> {
        Some(
            hypatia_core::settings::default_config_dir()
                .join("exports")
                .join(default_name),
        )
    }

    pub fn open_path(_owner: Option<isize>, _title: &str) -> Option<PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::file_stem;

    #[test]
    fn suggested_names_are_plain() {
        assert_eq!(file_stem("Main Account#EUW"), "Main-Account-EUW");
        assert_eq!(file_stem("  ARAM / setup  "), "ARAM-setup");
        assert_eq!(file_stem("Été"), "Été");
        assert_eq!(file_stem(""), "");
    }
}
