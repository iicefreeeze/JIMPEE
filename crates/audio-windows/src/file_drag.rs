//! Native Windows OLE File Drag-and-Drop (`DoDragDrop` via Shell `IDataObject`)
//! and `CF_HDROP` Clipboard Copy so users can drag (or Ctrl+V) exported `.mp4` clips
//! straight from JIMPEE into Discord without ever opening Windows Explorer.

#[cfg(windows)]
use std::path::Path;

/// Strips the Windows extended-length path prefix (`\\?\`) while converting canonicalized
/// UNC paths (`\\?\UNC\server\share`) properly back to `\\server\share`.
pub(crate) fn strip_extended_path_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

#[cfg(windows)]
#[windows::core::implement(windows::Win32::System::Ole::IDropSource)]
struct SimpleDropSource;

#[cfg(windows)]
impl windows::Win32::System::Ole::IDropSource_Impl for SimpleDropSource_Impl {
    fn QueryContinueDrag(
        &self,
        fescapepressed: windows::Win32::Foundation::BOOL,
        grfkeystate: windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS,
    ) -> windows::core::HRESULT {
        use windows::Win32::Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, S_OK};
        use windows::Win32::System::SystemServices::MK_LBUTTON;

        if fescapepressed.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
            return DRAGDROP_S_DROP;
        }
        S_OK
    }

    fn GiveFeedback(
        &self,
        _dweffect: windows::Win32::System::Ole::DROPEFFECT,
    ) -> windows::core::HRESULT {
        windows::Win32::Foundation::DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// RAII guard for an `HGLOBAL` allocation; frees the handle unless ownership is transferred
/// to the Windows Clipboard via a successful `SetClipboardData`.
#[cfg(windows)]
struct GlobalMemGuard {
    hmem: Option<windows::Win32::Foundation::HGLOBAL>,
}

#[cfg(windows)]
impl GlobalMemGuard {
    fn new(hmem: windows::Win32::Foundation::HGLOBAL) -> Self {
        Self { hmem: Some(hmem) }
    }

    fn raw(&self) -> windows::Win32::Foundation::HGLOBAL {
        self.hmem.expect("HGLOBAL already disarmed")
    }

    fn disarm(&mut self) {
        self.hmem = None;
    }
}

#[cfg(windows)]
impl Drop for GlobalMemGuard {
    fn drop(&mut self) {
        if let Some(hmem) = self.hmem.take() {
            unsafe {
                let _ = windows::Win32::Foundation::GlobalFree(hmem);
            }
        }
    }
}

/// Builds a native Windows Shell `IDataObject` for a file path (identical to dragging from Explorer).
#[cfg(windows)]
pub(crate) fn create_shell_file_data_object(
    path: &str,
) -> Result<windows::Win32::System::Com::IDataObject, String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoTaskMemFree, IDataObject};
    use windows::Win32::UI::Shell::{IShellFolder, SHBindToParent, SHParseDisplayName};

    let canonical = std::fs::canonicalize(path)
        .map_err(|e| format!("File not found for drag-and-drop: {e}"))?;
    let clean_str = strip_extended_path_prefix(&canonical.to_string_lossy());
    let wide: Vec<u16> = clean_str.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        let mut pidl = std::ptr::null_mut();
        SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut pidl, 0, None)
            .map_err(|e| format!("SHParseDisplayName failed: {e}"))?;

        let mut child_pidl = std::ptr::null_mut();
        let parent_res: windows::core::Result<IShellFolder> =
            SHBindToParent(pidl, Some(&mut child_pidl));

        let data_obj_res: windows::core::Result<IDataObject> = parent_res.and_then(|folder| {
            let children = [child_pidl as *const _];
            folder.GetUIObjectOf(HWND(std::ptr::null_mut()), &children, None)
        });

        CoTaskMemFree(Some(pidl as *const _));

        data_obj_res.map_err(|e| format!("Shell IDataObject creation failed: {e}"))
    }
}

/// Starts a real OS-level Windows file drag-and-drop operation (`DoDragDrop`).
/// Dragging out of JIMPEE over Discord lights up Discord's native "Drop to upload" overlay!
/// Returns `Ok(true)` if the file was dropped onto a target, `Ok(false)` if cancelled.
pub fn start_native_file_drag(path: &str) -> Result<bool, String> {
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("Native file drag-and-drop is only supported on Windows.".into())
    }

    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, RPC_E_CHANGED_MODE};
        use windows::Win32::System::Ole::{
            DoDragDrop, IDropSource, OleInitialize, OleUninitialize, DROPEFFECT, DROPEFFECT_COPY,
        };

        if !Path::new(path).exists() {
            return Err("Exported clip file does not exist.".into());
        }

        unsafe {
            if let Err(e) = OleInitialize(None) {
                if e.code() == RPC_E_CHANGED_MODE {
                    return Err(
                        "Native drag-and-drop requires an OLE STA thread (RPC_E_CHANGED_MODE)."
                            .into(),
                    );
                }
                return Err(format!("OleInitialize failed: {e}"));
            }

            let res = (|| -> Result<bool, String> {
                let data_obj = create_shell_file_data_object(path)?;
                let drop_source: IDropSource = SimpleDropSource.into();
                let mut effect = DROPEFFECT(0);
                let hr = DoDragDrop(&data_obj, &drop_source, DROPEFFECT_COPY, &mut effect);
                if hr == DRAGDROP_S_DROP {
                    Ok((effect.0 & DROPEFFECT_COPY.0) != 0)
                } else if hr == DRAGDROP_S_CANCEL {
                    Ok(false)
                } else if hr.is_err() {
                    Err(format!("DoDragDrop failed: 0x{:08X}", hr.0 as u32))
                } else {
                    Ok(false)
                }
            })();

            OleUninitialize();
            res
        }
    }
}

/// Copies the actual file (`CF_HDROP`) onto the Windows Clipboard so the user can also just press
/// `Ctrl+V` directly inside Discord to attach & send the clip!
pub fn copy_file_to_clipboard(path: &str) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("Clipboard file copy is only supported on Windows.".into())
    }

    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{BOOL, HANDLE, HWND, POINT};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GHND};
        use windows::Win32::UI::Shell::DROPFILES;

        let canonical =
            std::fs::canonicalize(path).map_err(|e| format!("Clip file not found: {e}"))?;
        let clean_str = strip_extended_path_prefix(&canonical.to_string_lossy());
        // Double-null-terminated UTF-16 path list
        let wide: Vec<u16> = clean_str.encode_utf16().chain([0u16, 0u16]).collect();

        let header_size = std::mem::size_of::<DROPFILES>();
        let total_bytes = header_size + wide.len() * 2;

        const CF_HDROP: u32 = 15;

        unsafe {
            let hmem =
                GlobalAlloc(GHND, total_bytes).map_err(|e| format!("GlobalAlloc failed: {e}"))?;
            let mut mem_guard = GlobalMemGuard::new(hmem);

            let ptr = GlobalLock(mem_guard.raw()) as *mut u8;
            if ptr.is_null() {
                return Err("GlobalLock failed.".into());
            }

            let df = DROPFILES {
                pFiles: header_size as u32,
                pt: POINT { x: 0, y: 0 },
                fNC: BOOL(0),
                fWide: BOOL(1),
            };
            std::ptr::write(ptr as *mut DROPFILES, df);
            std::ptr::copy_nonoverlapping(
                wide.as_ptr() as *const u8,
                ptr.add(header_size),
                wide.len() * 2,
            );
            let _ = GlobalUnlock(mem_guard.raw());

            // Retry OpenClipboard briefly to handle transient locks by Discord / clipboard managers
            let mut opened = false;
            let mut last_open_err = None;
            for attempt in 0..4 {
                match OpenClipboard(HWND(std::ptr::null_mut())) {
                    Ok(()) => {
                        opened = true;
                        break;
                    }
                    Err(e) => {
                        last_open_err = Some(e);
                        if attempt < 3 {
                            std::thread::sleep(std::time::Duration::from_millis(15));
                        }
                    }
                }
            }
            if !opened {
                return Err(format!(
                    "Could not open Windows clipboard: {}",
                    last_open_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "busy".into())
                ));
            }

            let empty_res = EmptyClipboard();
            if let Err(e) = empty_res {
                let _ = CloseClipboard();
                return Err(format!("EmptyClipboard failed: {e}"));
            }

            let set_res = SetClipboardData(CF_HDROP, HANDLE(mem_guard.raw().0));
            let _ = CloseClipboard();

            match set_res {
                Ok(_) => {
                    // Ownership transferred to the Windows clipboard — do not GlobalFree.
                    mem_guard.disarm();
                    Ok(())
                }
                Err(e) => Err(format!("SetClipboardData(CF_HDROP) failed: {e}")),
            }
        }
    }
}
