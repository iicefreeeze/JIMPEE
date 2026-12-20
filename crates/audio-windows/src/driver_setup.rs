use crate::devices::{auto_map_virtual_endpoints, list_audio_devices};
use audio_core::{ChannelId, DriverStatus, MicApoStatus};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

/// Spawns `powershell.exe` with no console window (CREATE_NO_WINDOW) so nothing flashes on screen.
#[cfg(windows)]
fn hidden_powershell() -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new("powershell.exe");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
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
pub fn check_driver_status() -> DriverStatus {
    let devices = list_audio_devices();
    let mapped = auto_map_virtual_endpoints(&devices);

    let mut mapped_endpoints = HashMap::new();
    let mut missing_channels = Vec::new();
    let mut family = String::from("None");

    for ch in [
        ChannelId::Game,
        ChannelId::Chat,
        ChannelId::Media,
        ChannelId::Aux,
        ChannelId::Mic,
    ] {
        if let Some(dev) = mapped.get(&ch) {
            mapped_endpoints.insert(ch, dev.name.clone());
            if family == "None" {
                let lower = dev.name.to_lowercase();
                if lower.contains("jimpee") {
                    family = "JIMPEE Virtual Audio Driver".into();
                } else if lower.contains("sonar") {
                    family = "Virtual Audio Device (Sonar-compatible)".into();
                } else if lower.contains("vb-audio") || lower.contains("cable") {
                    family = "VB-Audio Virtual Cable".into();
                } else {
                    family = "Windows Virtual Audio Adapter".into();
                }
            }
        } else {
            missing_channels.push(ch);
        }
    }

    let virtual_drivers_detected = !mapped_endpoints.is_empty();
    let message = if missing_channels.is_empty() {
        format!("All 5 virtual audio channels ready ({family}).")
    } else if virtual_drivers_detected {
        format!(
            "{} virtual channel(s) ready ({family}). {} channel(s) running in direct WASAPI session mode.",
            mapped_endpoints.len(),
            missing_channels.len()
        )
    } else {
        "No virtual audio driver detected yet. Click 'Install Virtual Drivers' for automatic setup, or use direct WASAPI mixer mode.".into()
    };

    DriverStatus {
        virtual_drivers_detected,
        detected_driver_family: family,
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
        let status = check_driver_status();
        if status.missing_channels.is_empty() {
            return Ok(status.message);
        }

        // Locate bundled installer script next to executable or workspace root
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_default();
        let candidates = [
            exe_dir.join("driver").join("install_virtual_drivers.ps1"),
            std::path::PathBuf::from("driver/install_virtual_drivers.ps1"),
            std::path::PathBuf::from("../driver/install_virtual_drivers.ps1"),
        ];

        if let Some(script) = candidates.into_iter().find(|p| p.exists()) {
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

/// Inspects whether the zero-cable JIMPEE Direct Mic APO (`jimpee_apo.dll`) is installed.
pub fn check_mic_apo_status(active_live: bool) -> MicApoStatus {
    let dll_installed = PathBuf::from(r"C:\Program Files\JIMPEE\jimpee_apo.dll").exists();
    let backup_path = PathBuf::from(r"C:\ProgramData\JIMPEE\apo_backup.json");
    let attached_device_id = std::fs::read_to_string(&backup_path)
        .ok()
        .and_then(|s| {
            let clean = s.trim_start_matches('\u{feff}');
            serde_json::from_str::<serde_json::Value>(clean).ok()
        })
        .and_then(|v| v.get("DeviceId").and_then(|x| x.as_str()).map(String::from));

    let installed = dll_installed && attached_device_id.is_some();
    let message = if installed && active_live {
        "Direct Mic APO active inside Windows Audio Engine (zero virtual cables).".into()
    } else if installed {
        "Direct Mic APO installed on your microphone (activates automatically whenever Discord/apps use your mic).".into()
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
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_default();

        let script = [
            exe_dir.join("driver").join("install_mic_apo.ps1"),
            PathBuf::from("driver/install_mic_apo.ps1"),
            PathBuf::from("../driver/install_mic_apo.ps1"),
        ]
        .into_iter()
        .find(|p| p.exists())
        .ok_or_else(|| "APO installer script (driver/install_mic_apo.ps1) not found.".to_string())?;

        let dll = [
            exe_dir.join("jimpee_apo.dll"),
            PathBuf::from("dist/jimpee_apo.dll"),
        ]
        .into_iter()
        .find(|p| p.exists())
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
                device_id,
                "-DllSourcePath",
                &dll.to_string_lossy(),
            ])
            .output()
            .map_err(|e| format!("Failed to launch APO installer: {e}"))?;

        if output.status.success() {
            Ok("Direct Mic APO installed! Restart Discord voice or reconnect your call to hear AI Noise Cancellation & Gate directly on your mic.".into())
        } else {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if err.is_empty() {
                "APO installation was cancelled or failed.".into()
            } else {
                err
            })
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
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_default();

        let script = [
            exe_dir.join("driver").join("uninstall_mic_apo.ps1"),
            PathBuf::from("driver/uninstall_mic_apo.ps1"),
            PathBuf::from("../driver/uninstall_mic_apo.ps1"),
        ]
        .into_iter()
        .find(|p| p.exists())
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
            Err(if err.is_empty() {
                "APO uninstallation was cancelled or failed.".into()
            } else {
                err
            })
        }
    }
}
