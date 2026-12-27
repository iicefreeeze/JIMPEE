use crate::com::{program_data_dir, program_files_dir, system32_binary};
use crate::devices::list_audio_devices;
use crate::diagnostics::read_tail_lossy;
use crate::routing::{resolve_virtual_endpoints, CABLE_CHANNELS};
use audio_core::{
    AudioDeviceInfo, ChannelId, DeviceFlow, DriverStatus, JimpeeConfig, MicApoStatus,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

#[cfg(windows)]
const APO_CLSID_LOWER: &str = "{7e3a8b14-5c2d-4f9a-9e11-4a8f2d6b3c01}";

/// Spawns `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` with no console window
/// (`CREATE_NO_WINDOW`) so nothing flashes on screen and CWD/`PATH` hijacking is prevented.
#[cfg(windows)]
fn hidden_powershell() -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new(system32_binary(r"WindowsPowerShell\v1.0\powershell.exe"));
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Validates that a Windows MMDevice endpoint ID contains only safe expected characters
/// (e.g. `{0.0.1.00000000}.{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`) and cannot be misparsed
/// as a PowerShell switch or injection payload.
pub(crate) fn is_valid_audio_device_id(id: &str) -> bool {
    let s = id.trim();
    if s.is_empty() || s.len() > 128 || s.starts_with('-') {
        return false;
    }
    if !s.contains('{') || !s.contains('}') {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '{' | '}' | '.' | '-'))
}

/// Resolves a bundled driver script or DLL safely:
/// - In release builds, ONLY resolves next to `current_exe()` (never untrusted CWD paths).
/// - In debug builds, falls back to the workspace root derived from `CARGO_MANIFEST_DIR`.
#[cfg(windows)]
fn resolve_bundled_asset(exe_rel: &[&str], dev_workspace_rel: &[&str]) -> Option<PathBuf> {
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    {
        let mut p = exe_dir;
        for seg in exe_rel {
            p.push(seg);
        }
        if p.is_file() {
            return Some(p);
        }
    }

    #[cfg(debug_assertions)]
    {
        let mut ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        ws.pop(); // crates/audio-windows -> crates
        ws.pop(); // crates -> workspace root
        for seg in dev_workspace_rel {
            ws.push(seg);
        }
        if ws.is_file() {
            return Some(ws);
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = dev_workspace_rel;

    None
}

/// Reads the last several non-empty lines of `apo_install_diag.log` if it was written recently,
/// surfacing real elevated installer errors when self-elevation hides stderr.
#[cfg(windows)]
fn recent_apo_diag_tail() -> Option<String> {
    let diag_path = program_data_dir()
        .join("JIMPEE")
        .join("apo_install_diag.log");
    let meta = std::fs::metadata(&diag_path).ok()?;
    let modified = meta.modified().ok()?;
    if modified.elapsed().ok()? > std::time::Duration::from_secs(45) {
        return None;
    }
    let text = read_tail_lossy(&diag_path, 16 * 1024)?;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(6);
    Some(lines[start..].join(" | "))
}

/// Queries `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture\<guid>\FxProperties`
/// via dynamically-loaded `System32\advapi32.dll` (no admin needed for read) to verify whether
/// JIMPEE's APO CLSID is actually attached in Windows' registry (returns `None` if registry cannot
/// be queried so callers don't get false negatives on access issues).
#[cfg(windows)]
fn verify_apo_clsid_in_fx_properties(endpoint_guid: &str) -> Option<bool> {
    use crate::com::SystemModuleGuard;
    use windows::core::{s, w, PCWSTR};
    use windows::Win32::System::LibraryLoader::GetProcAddress;

    if !is_valid_audio_device_id(endpoint_guid) {
        return None;
    }
    let advapi = SystemModuleGuard::load(w!("advapi32.dll"))?;

    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as isize;
    const KEY_READ: u32 = 0x0002_0019;
    const KEY_WOW64_64KEY: u32 = 0x0100;
    const ERROR_SUCCESS: i32 = 0;

    type RegOpenKeyExWFn = unsafe extern "system" fn(
        hkey: isize,
        subkey: PCWSTR,
        options: u32,
        sam: u32,
        result: *mut isize,
    ) -> i32;
    type RegQueryValueExWFn = unsafe extern "system" fn(
        hkey: isize,
        value_name: PCWSTR,
        reserved: *mut u32,
        reg_type: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
    type RegCloseKeyFn = unsafe extern "system" fn(hkey: isize) -> i32;

    unsafe {
        let open_fn: RegOpenKeyExWFn =
            std::mem::transmute(GetProcAddress(advapi.raw(), s!("RegOpenKeyExW"))?);
        let query_fn: RegQueryValueExWFn =
            std::mem::transmute(GetProcAddress(advapi.raw(), s!("RegQueryValueExW"))?);
        let close_fn: RegCloseKeyFn =
            std::mem::transmute(GetProcAddress(advapi.raw(), s!("RegCloseKey"))?);

        let subkey = format!(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture\{endpoint_guid}\FxProperties"
        );
        let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
        let mut hkey: isize = 0;
        let status = open_fn(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut hkey,
        );
        if status != ERROR_SUCCESS || hkey == 0 {
            return None;
        }

        let prop_names = [
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},1",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},2",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},5",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},6",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},7",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},13",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},14",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},15",
        ];

        let mut found = false;
        let mut buf = vec![0u8; 4096];
        for prop in prop_names {
            let prop_w: Vec<u16> = prop.encode_utf16().chain(std::iter::once(0)).collect();
            let mut reg_type = 0u32;
            let mut data_len = buf.len() as u32;
            let q = query_fn(
                hkey,
                PCWSTR(prop_w.as_ptr()),
                std::ptr::null_mut(),
                &mut reg_type,
                buf.as_mut_ptr(),
                &mut data_len,
            );
            if q == ERROR_SUCCESS && data_len >= 2 {
                // REG_SZ (1) or REG_MULTI_SZ (7) stored as UTF-16LE
                let word_count = (data_len as usize) / 2;
                let mut words = Vec::with_capacity(word_count);
                for i in 0..word_count {
                    words.push(u16::from_le_bytes([buf[i * 2], buf[i * 2 + 1]]));
                }
                let text = String::from_utf16_lossy(&words).to_lowercase();
                if text.contains(APO_CLSID_LOWER) {
                    found = true;
                    break;
                }
            }
        }

        let _ = close_fn(hkey);
        Some(found)
    }
}

/// Approximate Unix timestamp (seconds) of the current Windows boot, used to run the
/// automatic Direct Mic APO re-attach only once per boot.
pub fn windows_boot_unix_secs() -> u64 {
    #[cfg(windows)]
    {
        let uptime_ms = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        now.saturating_sub(uptime_ms / 1000)
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Checks currently installed Windows virtual audio endpoints and reports readiness.
pub fn check_driver_status(cfg: &JimpeeConfig) -> DriverStatus {
    driver_status_from(
        cfg,
        &list_audio_devices(),
        check_mic_apo_status(false).installed,
    )
}

/// Describes which channels are fed by a virtual cable (EQ & effects available) for a known device list.
pub fn driver_status_from(
    cfg: &JimpeeConfig,
    devices: &[AudioDeviceInfo],
    apo_installed: bool,
) -> DriverStatus {
    let mapped = resolve_virtual_endpoints(cfg, devices, apo_installed);

    let mut mapped_endpoints = HashMap::new();
    let mut missing_channels = Vec::new();
    for ch in CABLE_CHANNELS {
        match mapped.get(&ch) {
            Some(dev) => {
                mapped_endpoints.insert(ch, dev.name.clone());
            }
            None => missing_channels.push(ch),
        }
    }

    let first_cable = devices
        .iter()
        .find(|d| d.flow == DeviceFlow::Render && d.is_virtual);
    let family = match first_cable.map(|d| d.name.to_lowercase()) {
        None => "None",
        Some(n) if n.contains("jimpee") => "JIMPEE Virtual Audio Driver",
        Some(n) if n.contains("sonar") => "Virtual Audio Device (Sonar-compatible)",
        Some(n) if n.contains("vb-audio") || n.contains("cable") => "VB-Audio Virtual Cable",
        Some(_) => "Windows Virtual Audio Adapter",
    };

    let (with_fx, volume_only): (Vec<ChannelId>, Vec<ChannelId>) = ChannelId::PLAYBACK_CHANNELS
        .into_iter()
        .partition(|ch| mapped.contains_key(ch));
    let names = |chs: &[ChannelId]| {
        chs.iter()
            .map(|ch| ch.label())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let message = if first_cable.is_none() {
        "No virtual cable detected. Volume, mute and ChatMix work on every channel; EQ & effects on Game, Chat, Media and Aux need a virtual cable.".into()
    } else if with_fx.is_empty() {
        "Virtual cable detected, but no playback channel uses it yet. Assign it to a channel to enable EQ & effects there.".into()
    } else if volume_only.is_empty() {
        format!("EQ & effects available on every channel ({family}).")
    } else {
        format!(
            "EQ & effects available on: {} ({family}). Volume only: {}.",
            names(&with_fx),
            names(&volume_only)
        )
    };

    DriverStatus {
        virtual_drivers_detected: first_cable.is_some(),
        detected_driver_family: family.to_string(),
        mapped_endpoints,
        missing_channels,
        message,
    }
}

/// Runs the bundled zero-hassle virtual audio driver setup script (`driver/install_virtual_drivers.ps1`),
/// or downloads & installs signed VB-Audio Virtual Cable silently via elevated prompt if not yet present.
pub fn install_virtual_drivers() -> Result<String, String> {
    #[cfg(not(windows))]
    {
        Err("Virtual audio driver installation is only supported on Windows 11.".into())
    }

    #[cfg(windows)]
    {
        if let Some(script) = resolve_bundled_asset(
            &["driver", "install_virtual_drivers.ps1"],
            &["driver", "install_virtual_drivers.ps1"],
        ) {
            let output = hidden_powershell()
                .args([
                    "-NoProfile",
                    "-WindowStyle",
                    "Hidden",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    &script.to_string_lossy(),
                ])
                .output()
                .map_err(|e| format!("Failed to launch driver installer: {e}"))?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                return Ok(if stdout.is_empty() {
                    "Virtual audio drivers installed successfully. Refreshing endpoints...".into()
                } else {
                    stdout
                });
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(if stderr.is_empty() {
                    "Driver installation was cancelled or failed.".into()
                } else {
                    stderr
                });
            }
        }

        Err("Driver setup script not found alongside executable.".into())
    }
}

/// Inspects whether the zero-cable JIMPEE Direct Mic APO (`jimpee_apo.dll`) is installed
/// and still attached in the microphone's Windows Registry `FxProperties`.
pub fn check_mic_apo_status(active_live: bool) -> MicApoStatus {
    let dll_installed = program_files_dir()
        .join("JIMPEE")
        .join("jimpee_apo.dll")
        .exists();
    let backup_path = program_data_dir().join("JIMPEE").join("apo_backup.json");
    let backup_json = std::fs::read_to_string(&backup_path).ok().and_then(|s| {
        serde_json::from_str::<serde_json::Value>(s.trim_start_matches('\u{feff}')).ok()
    });

    let attached_device_id = backup_json
        .as_ref()
        .and_then(|v| v.get("DeviceId").and_then(|x| x.as_str()).map(String::from));

    let endpoint_guid = backup_json
        .as_ref()
        .and_then(|v| {
            v.get("EndpointGuid")
                .and_then(|x| x.as_str())
                .map(String::from)
        })
        .or_else(|| {
            attached_device_id.as_deref().and_then(|id| {
                let start = id.rfind('{')?;
                let end = id[start..].find('}')?;
                Some(id[start..=start + end].to_string())
            })
        });

    #[cfg(windows)]
    let fx_attached = if dll_installed && !active_live {
        endpoint_guid
            .as_deref()
            .and_then(verify_apo_clsid_in_fx_properties)
    } else {
        None
    };
    #[cfg(not(windows))]
    let fx_attached: Option<bool> = {
        let _ = endpoint_guid;
        None
    };

    let files_present = dll_installed && attached_device_id.is_some();
    let installed = active_live || (files_present && fx_attached.unwrap_or(true));
    let message = if installed && active_live {
        "Direct Mic APO active inside Windows Audio Engine (zero virtual cables).".into()
    } else if installed {
        "Direct Mic APO installed on your microphone (activates automatically whenever Discord/apps use your mic).".into()
    } else if files_present && fx_attached == Some(false) {
        "Direct Mic APO files found, but Windows reset audio FxProperties (e.g. after a Windows Update). Click Enable Direct Mic APO to re-attach.".into()
    } else {
        "Not installed. Enable Direct Mic APO to apply AI Noise Cancellation, Noise Gate & Soundboard straight onto your hardware microphone with zero virtual cables.".into()
    };

    MicApoStatus {
        installed,
        attached_device_id,
        active_live,
        message,
    }
}

/// Runs the 1-click elevated installer to attach `jimpee_apo.dll` directly onto `device_id`.
pub fn install_mic_apo(device_id: &str) -> Result<String, String> {
    #[cfg(not(windows))]
    {
        let _ = device_id;
        Err("Direct Mic APO is only supported on Windows 11.".into())
    }

    #[cfg(windows)]
    {
        if !is_valid_audio_device_id(device_id) {
            return Err("Invalid microphone device ID for Direct Mic APO installation.".into());
        }

        let script = resolve_bundled_asset(
            &["driver", "install_mic_apo.ps1"],
            &["driver", "install_mic_apo.ps1"],
        )
        .ok_or_else(|| {
            "APO installer script (driver/install_mic_apo.ps1) not found.".to_string()
        })?;

        let dll = resolve_bundled_asset(&["jimpee_apo.dll"], &["dist", "jimpee_apo.dll"])
            .ok_or_else(|| "jimpee_apo.dll not found next to jimpee.exe.".to_string())?;

        let output = hidden_powershell()
            .args([
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &script.to_string_lossy(),
                "-DeviceId",
                device_id.trim(),
                "-DllSourcePath",
                &dll.to_string_lossy(),
            ])
            .output()
            .map_err(|e| format!("Failed to launch APO installer: {e}"))?;

        if output.status.success() {
            Ok("Direct Mic APO installed! Restart Discord voice or reconnect your call to hear AI Noise Cancellation & Gate directly on your mic.".into())
        } else {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !err.is_empty() {
                Err(err)
            } else if let Some(diag) = recent_apo_diag_tail() {
                Err(format!("APO installation failed: {diag}"))
            } else {
                Err("APO installation was cancelled or failed.".into())
            }
        }
    }
}

/// Runs the 1-click elevated uninstaller to cleanly restore the microphone's original Windows properties.
pub fn uninstall_mic_apo() -> Result<String, String> {
    #[cfg(not(windows))]
    {
        Err("Direct Mic APO is only supported on Windows 11.".into())
    }

    #[cfg(windows)]
    {
        let script = resolve_bundled_asset(
            &["driver", "uninstall_mic_apo.ps1"],
            &["driver", "uninstall_mic_apo.ps1"],
        )
        .ok_or_else(|| "APO uninstaller script not found.".to_string())?;

        let output = hidden_powershell()
            .args([
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &script.to_string_lossy(),
            ])
            .output()
            .map_err(|e| format!("Failed to launch APO uninstaller: {e}"))?;

        if output.status.success() {
            Ok("Direct Mic APO removed cleanly and original microphone settings restored.".into())
        } else {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !err.is_empty() {
                Err(err)
            } else if let Some(diag) = recent_apo_diag_tail() {
                Err(format!("APO uninstallation failed: {diag}"))
            } else {
                Err("APO uninstallation was cancelled or failed.".into())
            }
        }
    }
}
