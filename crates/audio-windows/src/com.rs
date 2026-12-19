#[cfg(windows)]
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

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
