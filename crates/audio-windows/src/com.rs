use std::path::PathBuf;

#[cfg(windows)]
use windows::{
    core::{s, w, HRESULT, PCWSTR},
    Win32::Foundation::{FreeLibrary, HMODULE},
    Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
    Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
    Win32::System::SystemInformation::GetSystemDirectoryW,
};

/// RAII guard for COM initialization on a worker thread.
pub struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    pub fn init_mta() -> Self {
        #[cfg(windows)]
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            Self {
                initialized: hr.is_ok(),
            }
        }
        #[cfg(not(windows))]
        {
            Self { initialized: false }
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// RAII guard for a Win32 DLL loaded explicitly from System32.
#[cfg(windows)]
pub(crate) struct SystemModuleGuard {
    module: HMODULE,
}

#[cfg(windows)]
impl SystemModuleGuard {
    pub(crate) fn load(name: PCWSTR) -> Option<Self> {
        unsafe {
            LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32)
                .ok()
                .filter(|m| !m.is_invalid())
                .map(|module| Self { module })
        }
    }

    pub(crate) fn raw(&self) -> HMODULE {
        self.module
    }
}

#[cfg(windows)]
impl Drop for SystemModuleGuard {
    fn drop(&mut self) {
        if !self.module.is_invalid() {
            unsafe {
                let _ = FreeLibrary(self.module);
            }
        }
    }
}

/// RAII guard for Windows Runtime (`RoInitialize` / `RoUninitialize`) in MTA mode.
/// Dynamically resolves `combase.dll` so both MSVC and GNU toolchains link cleanly.
#[cfg(windows)]
pub(crate) struct RoGuard {
    module: Option<SystemModuleGuard>,
    initialized: bool,
}

#[cfg(windows)]
impl RoGuard {
    pub(crate) fn init_mta() -> Self {
        const RO_INIT_MULTITHREADED: i32 = 1;
        let Some(module) = SystemModuleGuard::load(w!("combase.dll")) else {
            return Self {
                module: None,
                initialized: false,
            };
        };
        let initialized = unsafe {
            if let Some(proc_addr) = GetProcAddress(module.raw(), s!("RoInitialize")) {
                type RoInitializeFn = unsafe extern "system" fn(i32) -> HRESULT;
                let ro_init: RoInitializeFn = std::mem::transmute(proc_addr);
                ro_init(RO_INIT_MULTITHREADED).is_ok()
            } else {
                false
            }
        };
        Self {
            module: Some(module),
            initialized,
        }
    }
}

#[cfg(windows)]
impl Drop for RoGuard {
    fn drop(&mut self) {
        if self.initialized {
            if let Some(module) = &self.module {
                unsafe {
                    if let Some(proc_addr) = GetProcAddress(module.raw(), s!("RoUninitialize")) {
                        type RoUninitializeFn = unsafe extern "system" fn();
                        let ro_uninit: RoUninitializeFn = std::mem::transmute(proc_addr);
                        ro_uninit();
                    }
                }
            }
        }
    }
}

/// Resolves a binary inside Windows' System32 directory via `GetSystemDirectoryW`
/// to prevent CWD / `PATH` binary hijacking.
pub(crate) fn system32_binary(rel_path: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let mut buf = [0u16; 260];
        let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if len > 0 && len < buf.len() {
            let sys_dir = String::from_utf16_lossy(&buf[..len]);
            return PathBuf::from(sys_dir).join(rel_path);
        }
        if let Ok(sys_root) = std::env::var("SystemRoot") {
            let trimmed = sys_root.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("System32").join(rel_path);
            }
        }
        PathBuf::from(r"C:\Windows\System32").join(rel_path)
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(rel_path)
    }
}

/// Resolves `%ProgramData%` dynamically (falls back to `C:\ProgramData`).
pub(crate) fn program_data_dir() -> PathBuf {
    std::env::var("ProgramData")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
}

/// Resolves `%ProgramFiles%` dynamically (falls back to `C:\Program Files`).
pub(crate) fn program_files_dir() -> PathBuf {
    std::env::var("ProgramFiles")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
}
