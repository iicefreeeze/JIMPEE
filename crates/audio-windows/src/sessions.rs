use audio_core::{
    compute_chatmix_gains, effective_channel_gain, AudioSessionInfo, ChannelId, JimpeeConfig,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

#[cfg(windows)]
use crate::com::ComGuard;
#[cfg(windows)]
use crate::devices::get_device_id;
#[cfg(windows)]
use windows::{
    core::{Interface, PCWSTR, PWSTR},
    Win32::Foundation::CloseHandle,
    Win32::Media::Audio::{
        eCapture, eRender, Endpoints::IAudioMeterInformation, IAudioSessionControl2,
        IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
        DEVICE_STATE_ACTIVE,
    },
    Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
    Win32::System::Com::{CoCreateInstance, CLSCTX_ALL},
    Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    },
};

#[derive(Debug, Clone)]
struct ProcessDetails {
    process_name: String,
    display_name: String,
    friendly_app: String,
    description: String,
    exe_path: String,
}

static META_CACHE: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();

#[cfg(windows)]
fn query_version_string(buf: &[u8], lang_cp: &str, key: &str) -> Option<String> {
    let sub = format!("\\StringFileInfo\\{lang_cp}\\{key}\0");
    let wide: Vec<u16> = sub.encode_utf16().collect();
    let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut len: u32 = 0;
    unsafe {
        if VerQueryValueW(
            buf.as_ptr() as *const _,
            PCWSTR(wide.as_ptr()),
            &mut ptr,
            &mut len,
        )
        .as_bool()
            && !ptr.is_null()
            && len > 1
        {
            let slice = std::slice::from_raw_parts(ptr as *const u16, len as usize);
            let trimmed = slice
                .iter()
                .take_while(|&&c| c != 0)
                .copied()
                .collect::<Vec<u16>>();
            let s = String::from_utf16_lossy(&trimmed).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

#[cfg(windows)]
fn read_pe_metadata(exe_path: &str) -> (Option<String>, Option<String>, Option<String>) {
    let wide_path: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut handle = 0u32;
        let size = GetFileVersionInfoSizeW(PCWSTR(wide_path.as_ptr()), Some(&mut handle));
        if size == 0 {
            return (None, None, None);
        }
        let mut buf = vec![0u8; size as usize];
        if GetFileVersionInfoW(
            PCWSTR(wide_path.as_ptr()),
            0,
            size,
            buf.as_mut_ptr() as *mut _,
        )
        .is_err()
        {
            return (None, None, None);
        }

        // Determine translation table (lang + codepage)
        let mut lang_cp = "040904B0".to_string();
        let trans_query: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
        let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut len: u32 = 0;
        if VerQueryValueW(
            buf.as_ptr() as *const _,
            PCWSTR(trans_query.as_ptr()),
            &mut ptr,
            &mut len,
        )
        .as_bool()
            && !ptr.is_null()
            && len >= 4
        {
            let pair = std::slice::from_raw_parts(ptr as *const u16, 2);
            lang_cp = format!("{:04X}{:04X}", pair[0], pair[1]);
        }

        let product = query_version_string(&buf, &lang_cp, "ProductName")
            .or_else(|| query_version_string(&buf, "040904B0", "ProductName"))
            .or_else(|| query_version_string(&buf, "040904E4", "ProductName"));
        let desc = query_version_string(&buf, &lang_cp, "FileDescription")
            .or_else(|| query_version_string(&buf, "040904B0", "FileDescription"))
            .or_else(|| query_version_string(&buf, "040904E4", "FileDescription"));
        let company = query_version_string(&buf, &lang_cp, "CompanyName")
            .or_else(|| query_version_string(&buf, "040904B0", "CompanyName"))
            .or_else(|| query_version_string(&buf, "040904E4", "CompanyName"));

        (product, desc, company)
    }
}

fn known_helper_info(proc_lower: &str, exe_path: &str) -> Option<(String, String)> {
    match proc_lower {
        "amplibraryagent.exe" => Some((
            "Apple Music".into(),
            "Apple Music background audio playback agent (Apple Inc.)".into(),
        )),
        "applemusic.exe" => Some(("Apple Music".into(), "Apple Music desktop app".into())),
        "steamwebhelper.exe" => Some((
            "Steam".into(),
            "Steam embedded browser / store & chat audio helper (Valve)".into(),
        )),
        "steam.exe" => Some(("Steam".into(), "Steam gaming client (Valve)".into())),
        "discord.exe" => Some(("Discord".into(), "Discord voice & chat app".into())),
        "spotify.exe" => Some(("Spotify".into(), "Spotify music streaming client".into())),
        "obs64.exe" | "obs32.exe" => Some(("OBS Studio".into(), "OBS Studio broadcast audio".into())),
        "chrome.exe" => Some(("Google Chrome".into(), "Google Chrome web browser".into())),
        "msedge.exe" => Some(("Microsoft Edge".into(), "Microsoft Edge web browser".into())),
        "firefox.exe" => Some(("Mozilla Firefox".into(), "Mozilla Firefox web browser".into())),
        "brave.exe" => Some(("Brave Browser".into(), "Brave web browser".into())),
        "opera.exe" => Some(("Opera Browser".into(), "Opera web browser".into())),
        "vlc.exe" => Some(("VLC Media Player".into(), "VideoLAN VLC media player".into())),
        "msedgewebview2.exe" => Some((
            "WebView2 App".into(),
            "Embedded Microsoft Edge WebView2 audio component".into(),
        )),
        _ => {
            // Try extracting Windows Store app package name from WindowsApps path
            let lower_path = exe_path.to_lowercase();
            if let Some(pos) = lower_path.find("\\windowsapps\\") {
                let after = &exe_path[pos + "\\windowsapps\\".len()..];
                if let Some(pkg) = after.split('\\').next() {
                    let clean_pkg = pkg.split('_').next().unwrap_or(pkg);
                    return Some((
                        clean_pkg.to_string(),
                        format!("Windows Store app ({clean_pkg})"),
                    ));
                }
            }
            None
        }
    }
}

#[cfg(windows)]
fn resolve_process_details(pid: u32) -> ProcessDetails {
    if pid == 0 {
        return ProcessDetails {
            process_name: "system".to_string(),
            display_name: "System Sounds".to_string(),
            friendly_app: "Windows System Sounds".to_string(),
            description: "Windows OS notification and system sound effects".to_string(),
            exe_path: String::new(),
        };
    }

    let mut full_path = String::new();
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut buf = [0u16; 512];
            let mut size = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            );
            let _ = CloseHandle(handle);
            if ok.is_ok() && size > 0 {
                full_path = String::from_utf16_lossy(&buf[..size as usize]);
            }
        }
    }

    if full_path.is_empty() {
        return ProcessDetails {
            process_name: format!("pid_{pid}"),
            display_name: format!("APP #{pid}"),
            friendly_app: format!("Process #{pid}"),
            description: "Protected or exited Windows process".to_string(),
            exe_path: String::new(),
        };
    }

    let file_name = full_path.rsplit('\\').next().unwrap_or(&full_path);
    let proc_lower = file_name.to_lowercase();
    let display = file_name
        .strip_suffix(".exe")
        .or_else(|| file_name.strip_suffix(".EXE"))
        .unwrap_or(file_name)
        .to_uppercase();

    // Check cached PE metadata (drop lock BEFORE `if let` so `else` branch never deadlocks!)
    let cache = META_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cached_hit = { cache.lock().get(&full_path).cloned() };
    let (friendly_app, description) = if let Some(hit) = cached_hit {
        hit
    } else {
        let computed = if let Some(known) = known_helper_info(&proc_lower, &full_path) {
            known
        } else {
            let (product, desc, company) = read_pe_metadata(&full_path);
            let app = product
                .clone()
                .or_else(|| desc.clone())
                .unwrap_or_else(|| display.clone());
            let mut details = Vec::new();
            if let Some(d) = desc {
                if d != app {
                    details.push(d);
                }
            }
            if let Some(c) = company {
                details.push(format!("Publisher: {c}"));
            }
            let summary = if details.is_empty() {
                format!("Executable: {file_name}")
            } else {
                details.join(" - ")
            };
            (app, summary)
        };
        cache.lock().insert(full_path.clone(), computed.clone());
        computed
    };

    ProcessDetails {
        process_name: proc_lower,
        display_name: display,
        friendly_app,
        description,
        exe_path: full_path,
    }
}

/// Enumerates active WASAPI audio sessions across active render and capture endpoints.
pub fn list_audio_sessions(
    app_routes: &HashMap<String, ChannelId>,
    virtual_endpoint_map: &HashMap<ChannelId, String>,
) -> Vec<AudioSessionInfo> {
    #[cfg(not(windows))]
    {
        let _ = (app_routes, virtual_endpoint_map);
        Vec::new()
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        let mut sessions = Vec::new();
        let mut seen_keys: HashSet<(String, bool)> = HashSet::new();

        let dev_to_channel: HashMap<&str, ChannelId> = virtual_endpoint_map
            .iter()
            .map(|(ch, id)| (id.as_str(), *ch))
            .collect();

        unsafe {
            let Ok(enumerator) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return sessions;
            };

            for (flow, is_capture) in [(eRender, false), (eCapture, true)] {
                let Ok(collection) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
                else {
                    continue;
                };
                let dev_count = collection.GetCount().unwrap_or(0);
                for d_idx in 0..dev_count {
                    let Ok(device) = collection.Item(d_idx) else {
                        continue;
                    };
                    let device_id = get_device_id(&device);
                    let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                        continue;
                    };
                    let Ok(session_enum) = mgr.GetSessionEnumerator() else {
                        continue;
                    };
                    let count = session_enum.GetCount().unwrap_or(0);

                    for s_idx in 0..count {
                        let Ok(ctrl) = session_enum.GetSession(s_idx) else {
                            continue;
                        };
                        let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                            continue;
                        };
                        let pid = ctrl2.GetProcessId().unwrap_or(0);
                        if pid == 0 || pid == std::process::id() {
                            continue;
                        }
                        let details = resolve_process_details(pid);
                        if details.process_name.contains("jimpee") {
                            continue;
                        }
                        if !seen_keys.insert((details.process_name.clone(), is_capture)) {
                            continue;
                        }

                        let (volume, muted) = match ctrl.cast::<ISimpleAudioVolume>() {
                            Ok(vol) => (
                                vol.GetMasterVolume().unwrap_or(1.0),
                                vol.GetMute().map(|b| b.as_bool()).unwrap_or(false),
                            ),
                            Err(_) => (1.0, false),
                        };

                        let peak = ctrl
                            .cast::<IAudioMeterInformation>()
                            .and_then(|m| m.GetPeakValue())
                            .unwrap_or(0.0);

                        let assigned_channel = if is_capture {
                            Some(ChannelId::Mic)
                        } else {
                            app_routes
                                .get(&details.process_name)
                                .copied()
                                .or_else(|| dev_to_channel.get(device_id.as_str()).copied())
                        };

                        sessions.push(AudioSessionInfo {
                            pid,
                            process_name: details.process_name,
                            display_name: details.display_name,
                            friendly_app: details.friendly_app,
                            description: details.description,
                            exe_path: details.exe_path,
                            device_id: device_id.clone(),
                            assigned_channel,
                            is_capture,
                            volume,
                            muted,
                            peak,
                        });
                    }
                }
            }
        }
        sessions.sort_by(|a, b| a.friendly_app.cmp(&b.friendly_app));
        sessions
    }
}

/// Applies JIMPEE mixer volumes, mutes, and ChatMix directly to active WASAPI render sessions.
pub fn sync_session_volumes(
    cfg: &JimpeeConfig,
    virtual_endpoint_map: &HashMap<ChannelId, String>,
) {
    #[cfg(not(windows))]
    {
        let _ = (cfg, virtual_endpoint_map);
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        let master = cfg.channels.get(&ChannelId::Master).cloned().unwrap_or_default();
        let (cm_game, cm_chat) = compute_chatmix_gains(cfg.chatmix);

        let dev_to_channel: HashMap<&str, ChannelId> = virtual_endpoint_map
            .iter()
            .map(|(ch, id)| (id.as_str(), *ch))
            .collect();

        unsafe {
            let Ok(enumerator) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return;
            };
            let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            else {
                return;
            };
            let dev_count = collection.GetCount().unwrap_or(0);
            for d_idx in 0..dev_count {
                let Ok(device) = collection.Item(d_idx) else {
                    continue;
                };
                let device_id = get_device_id(&device);
                let is_dsp_virtual_dev = dev_to_channel.contains_key(device_id.as_str());

                let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                    continue;
                };
                let Ok(session_enum) = mgr.GetSessionEnumerator() else {
                    continue;
                };
                let count = session_enum.GetCount().unwrap_or(0);

                for s_idx in 0..count {
                    let Ok(ctrl) = session_enum.GetSession(s_idx) else {
                        continue;
                    };
                    let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                        continue;
                    };
                    let pid = ctrl2.GetProcessId().unwrap_or(0);
                    if pid == 0 || pid == std::process::id() {
                        continue;
                    }
                    let details = resolve_process_details(pid);
                    let channel = cfg
                        .app_routes
                        .get(&details.process_name)
                        .copied()
                        .or_else(|| dev_to_channel.get(device_id.as_str()).copied());

                    if let Some(ch) = channel {
                        if ch == ChannelId::Mic || ch == ChannelId::Master || is_dsp_virtual_dev {
                            continue;
                        }
                        let ch_state = cfg.channels.get(&ch).cloned().unwrap_or_default();
                        let cm = match ch {
                            ChannelId::Game => cm_game,
                            ChannelId::Chat => cm_chat,
                            _ => 1.0,
                        };
                        let target_vol = effective_channel_gain(
                            master.volume,
                            master.muted,
                            ch_state.volume,
                            ch_state.muted,
                            cm,
                        );
                        if let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>() {
                            let _ = vol.SetMasterVolume(target_vol, std::ptr::null());
                            let _ = vol.SetMute(master.muted || ch_state.muted, std::ptr::null());
                        }
                    }
                }
            }
        }
    }
}
