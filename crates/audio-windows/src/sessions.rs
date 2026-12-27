use audio_core::{
    compute_chatmix_gains, effective_channel_gain, AudioSessionInfo, ChannelId, JimpeeConfig,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::OnceLock;

#[cfg(windows)]
use crate::com::ComGuard;
#[cfg(windows)]
use crate::devices::get_device_id;
#[cfg(windows)]
use windows::{
    core::{Interface, PCWSTR, PWSTR},
    Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER},
    Win32::Media::Audio::{
        eCapture, eRender, AudioSessionStateActive, AudioSessionStateExpired,
        Endpoints::IAudioMeterInformation, IAudioSessionControl2, IAudioSessionManager2,
        IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    },
    Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
    Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL},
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

const META_CACHE_MAX_ENTRIES: usize = 1024;
static META_CACHE: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();

/// Tracks process names whose Windows WASAPI session volume/mute JIMPEE actively modified
/// in direct session mode so we can restore them cleanly to `1.0` / unmuted when they move
/// onto a virtual DSP device or are unrouted.
static MANAGED_DIRECT_PROCESSES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

#[cfg(windows)]
unsafe fn read_u16_vec_unaligned(ptr: *const u8, count: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let word = std::ptr::read_unaligned(ptr.add(i * 2) as *const u16);
        out.push(word);
    }
    out
}

#[cfg(windows)]
fn query_version_string(buf: &[u32], lang_cp: &str, key: &str) -> Option<String> {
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
            let slice = read_u16_vec_unaligned(ptr as *const u8, len as usize);
            let trimmed: Vec<u16> = slice.into_iter().take_while(|&c| c != 0).collect();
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
        // Allocate as u32 vector for natural 4-byte alignment
        let mut buf = vec![0u32; (size as usize).div_ceil(4)];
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
            let pair = read_u16_vec_unaligned(ptr as *const u8, 2);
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

pub(crate) fn known_helper_info(proc_lower: &str, exe_path: &str) -> Option<(String, String)> {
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
        "obs64.exe" | "obs32.exe" => {
            Some(("OBS Studio".into(), "OBS Studio broadcast audio".into()))
        }
        "chrome.exe" => Some(("Google Chrome".into(), "Google Chrome web browser".into())),
        "msedge.exe" => Some(("Microsoft Edge".into(), "Microsoft Edge web browser".into())),
        "firefox.exe" => Some((
            "Mozilla Firefox".into(),
            "Mozilla Firefox web browser".into(),
        )),
        "brave.exe" => Some(("Brave Browser".into(), "Brave web browser".into())),
        "opera.exe" => Some(("Opera Browser".into(), "Opera web browser".into())),
        "vlc.exe" => Some((
            "VLC Media Player".into(),
            "VideoLAN VLC media player".into(),
        )),
        "msedgewebview2.exe" => Some((
            "WebView2 App".into(),
            "Embedded Microsoft Edge WebView2 audio component".into(),
        )),
        _ => {
            // Safely extract Windows Store app package name via Path::components() so Unicode
            // characters whose byte length changes under .to_lowercase() (e.g. 'İ') never panic.
            let mut comps = Path::new(exe_path).components();
            while let Some(c) = comps.next() {
                if let Component::Normal(seg) = c {
                    if seg.to_string_lossy().eq_ignore_ascii_case("WindowsApps") {
                        if let Some(Component::Normal(pkg_os)) = comps.next() {
                            let pkg = pkg_os.to_string_lossy();
                            let clean_pkg = pkg.split('_').next().unwrap_or(&pkg);
                            if !clean_pkg.is_empty() {
                                return Some((
                                    clean_pkg.to_string(),
                                    format!("Windows Store app ({clean_pkg})"),
                                ));
                            }
                        }
                        break;
                    }
                }
            }
            None
        }
    }
}

#[cfg(windows)]
fn query_process_image_path(pid: u32) -> String {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut cap = 512usize;
        let mut result = String::new();
        while cap <= 4096 {
            let mut buf = vec![0u16; cap];
            let mut size = buf.len() as u32;
            match QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            ) {
                Ok(()) if size > 0 => {
                    result = String::from_utf16_lossy(&buf[..size as usize]);
                    break;
                }
                Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {
                    cap *= 2;
                }
                _ => break,
            }
        }
        let _ = CloseHandle(handle);
        result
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

    let full_path = query_process_image_path(pid);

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

    // Check cached PE metadata (drop lock BEFORE `if let` so `else` branch never deadlocks)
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
        let mut guard = cache.lock();
        if guard.len() >= META_CACHE_MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(full_path.clone(), computed.clone());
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
/// Skips `AudioSessionStateExpired` zombies and when multiple sessions share `(process_name, is_capture)`,
/// prefers `AudioSessionStateActive` and highest peak level so multi-process apps (Discord, browsers)
/// report their live audio PID and meters.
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
        let mut best_by_key: HashMap<(String, bool), (bool, AudioSessionInfo)> = HashMap::new();

        let dev_to_channel: HashMap<&str, ChannelId> = virtual_endpoint_map
            .iter()
            .map(|(ch, id)| (id.as_str(), *ch))
            .collect();

        unsafe {
            let Ok(enumerator) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return Vec::new();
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
                        let state = ctrl.GetState().ok();
                        if state == Some(AudioSessionStateExpired) {
                            continue;
                        }
                        let is_active = state == Some(AudioSessionStateActive);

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

                        let key = (details.process_name.clone(), is_capture);
                        let candidate = AudioSessionInfo {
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
                        };

                        match best_by_key.get_mut(&key) {
                            None => {
                                best_by_key.insert(key, (is_active, candidate));
                            }
                            Some((prev_active, prev_info)) => {
                                let replace = (is_active && !*prev_active)
                                    || (is_active == *prev_active
                                        && candidate.peak > prev_info.peak);
                                if replace {
                                    *prev_active = is_active;
                                    *prev_info = candidate;
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut sessions: Vec<AudioSessionInfo> =
            best_by_key.into_values().map(|(_, info)| info).collect();
        sessions.sort_by(|a, b| a.friendly_app.cmp(&b.friendly_app));
        sessions
    }
}

/// Applies JIMPEE mixer volumes, mutes, and ChatMix directly to active WASAPI render sessions.
/// Skips redundant COM writes when values already match, and restores sessions back to `1.0` /
/// unmuted when transitioning onto a virtual DSP device or becoming unassigned.
pub fn sync_session_volumes(cfg: &JimpeeConfig, virtual_endpoint_map: &HashMap<ChannelId, String>) {
    apply_session_volumes(cfg, virtual_endpoint_map, None);
}

/// Audio sessions already given their channel's volume by [`sync_new_session_volumes`].
#[derive(Debug, Default)]
pub struct KnownSessions(HashSet<String>);

impl KnownSessions {
    /// Records the sessions seen in one pass and forgets the ones that ended.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn finish_pass(&mut self, seen: HashSet<String>) {
        self.0 = seen;
    }
}

/// Gives sessions opened since the last call their channel's volume. Each session is handled once,
/// so a volume the user then changes in the Windows mixer is not fought over.
pub fn sync_new_session_volumes(
    cfg: &JimpeeConfig,
    virtual_endpoint_map: &HashMap<ChannelId, String>,
    known: &mut KnownSessions,
) {
    apply_session_volumes(cfg, virtual_endpoint_map, Some(known));
}

/// Stable identifier of one audio session (an app may open several, on several devices).
#[cfg(windows)]
unsafe fn session_instance_id(ctrl: &IAudioSessionControl2) -> Option<String> {
    let raw = ctrl.GetSessionInstanceIdentifier().ok()?;
    let id = raw.to_string().ok();
    CoTaskMemFree(Some(raw.0 as _));
    id.filter(|s| !s.is_empty())
}

fn apply_session_volumes(
    cfg: &JimpeeConfig,
    virtual_endpoint_map: &HashMap<ChannelId, String>,
    mut only_new: Option<&mut KnownSessions>,
) {
    #[cfg(not(windows))]
    {
        let _ = (cfg, virtual_endpoint_map, only_new.take());
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        let master = cfg
            .channels
            .get(&ChannelId::Master)
            .cloned()
            .unwrap_or_default();
        let (cm_game, cm_chat) = compute_chatmix_gains(cfg.chatmix);

        let dev_to_channel: HashMap<&str, ChannelId> = virtual_endpoint_map
            .iter()
            .map(|(ch, id)| (id.as_str(), *ch))
            .collect();

        let managed = MANAGED_DIRECT_PROCESSES.get_or_init(|| Mutex::new(HashSet::new()));
        let mut seen = HashSet::new();

        unsafe {
            let Ok(enumerator) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return;
            };
            let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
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
                    if ctrl.GetState().ok() == Some(AudioSessionStateExpired) {
                        continue;
                    }
                    let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                        continue;
                    };
                    let pid = ctrl2.GetProcessId().unwrap_or(0);
                    if pid == 0 || pid == std::process::id() {
                        continue;
                    }
                    if let Some(known) = only_new.as_deref() {
                        let id = session_instance_id(&ctrl2)
                            .unwrap_or_else(|| format!("{pid}|{device_id}"));
                        let already_known = known.0.contains(&id);
                        seen.insert(id);
                        if already_known {
                            continue;
                        }
                    }
                    let details = resolve_process_details(pid);
                    let channel = cfg
                        .app_routes
                        .get(&details.process_name)
                        .copied()
                        .or_else(|| dev_to_channel.get(device_id.as_str()).copied());

                    let direct_apply = match channel {
                        Some(ch)
                            if ch != ChannelId::Mic
                                && ch != ChannelId::Master
                                && !is_dsp_virtual_dev =>
                        {
                            Some(ch)
                        }
                        _ => None,
                    };

                    if let Some(ch) = direct_apply {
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
                        let target_mute = master.muted || ch_state.muted;

                        if let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>() {
                            let cur_vol = vol.GetMasterVolume().unwrap_or(-1.0);
                            if (cur_vol - target_vol).abs() > 0.005 {
                                let _ = vol.SetMasterVolume(target_vol, std::ptr::null());
                            }
                            let cur_mute =
                                vol.GetMute().map(|b| b.as_bool()).unwrap_or(!target_mute);
                            if cur_mute != target_mute {
                                let _ = vol.SetMute(target_mute, std::ptr::null());
                            }
                        }
                        managed.lock().insert(details.process_name);
                    } else {
                        // If JIMPEE previously managed this process in direct mode and it has now
                        // moved onto a virtual DSP device or been unrouted, restore unity volume once.
                        let was_managed = managed.lock().remove(&details.process_name);
                        if was_managed {
                            if let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>() {
                                let cur_vol = vol.GetMasterVolume().unwrap_or(1.0);
                                if (cur_vol - 1.0).abs() > 0.005 {
                                    let _ = vol.SetMasterVolume(1.0, std::ptr::null());
                                }
                                if vol.GetMute().map(|b| b.as_bool()).unwrap_or(false) {
                                    let _ = vol.SetMute(false, std::ptr::null());
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(known) = only_new.take() {
            known.finish_pass(seen);
        }
    }
}
