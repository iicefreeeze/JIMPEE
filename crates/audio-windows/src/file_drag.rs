//! Native Windows OLE File Drag-and-Drop (`DoDragDrop` via Shell `IDataObject`)
//! and `CF_HDROP` Clipboard Copy so users can drag (or Ctrl+V) exported `.mp4` clips
//! straight from JIMPEE into Discord without ever opening Windows Explorer.

#[cfg(windows)]
use std::path::Path;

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
    // Strip Windows extended-length prefix \\?\ which confuses some Shell APIs
    let clean_str = canonical.to_string_lossy().to_string();
    let clean_str = clean_str.strip_prefix(r"\\?\").unwrap_or(&clean_str);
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
        use windows::Win32::Foundation::DRAGDROP_S_DROP;
        use windows::Win32::System::Ole::{
            DoDragDrop, IDropSource, OleInitialize, OleUninitialize, DROPEFFECT, DROPEFFECT_COPY,
        };

        if !Path::new(path).exists() {
            return Err("Exported clip file does not exist.".into());
        }

        unsafe {
            let ole_hr = OleInitialize(None);
            let need_uninit = ole_hr.is_ok();

            let res = (|| -> Result<bool, String> {
                let data_obj = create_shell_file_data_object(path)?;
                let drop_source: IDropSource = SimpleDropSource.into();
                let mut effect = DROPEFFECT(0);
                let hr = DoDragDrop(&data_obj, &drop_source, DROPEFFECT_COPY, &mut effect);
                Ok(hr == DRAGDROP_S_DROP && (effect.0 & DROPEFFECT_COPY.0) != 0)
            })();

            if need_uninit {
                OleUninitialize();
            }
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
        let clean_str = canonical.to_string_lossy().to_string();
        let clean_str = clean_str.strip_prefix(r"\\?\").unwrap_or(&clean_str);
        // Double-null-terminated UTF-16 path list
        let wide: Vec<u16> = clean_str.encode_utf16().chain([0u16, 0u16]).collect();

        let header_size = std::mem::size_of::<DROPFILES>();
        let total_bytes = header_size + wide.len() * 2;

        const CF_HDROP: u32 = 15;

        unsafe {
            let hmem = GlobalAlloc(GHND, total_bytes)
                .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
            let ptr = GlobalLock(hmem) as *mut u8;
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
            let _ = GlobalUnlock(hmem);

            OpenClipboard(HWND(std::ptr::null_mut()))
                .map_err(|e| format!("Could not open Windows clipboard: {e}"))?;
            let _ = EmptyClipboard();
            let set_res = SetClipboardData(CF_HDROP, HANDLE(hmem.0));
            let _ = CloseClipboard();

            set_res
                .map(|_| ())
                .map_err(|e| format!("SetClipboardData(CF_HDROP) failed: {e}"))
        }
    }
}
