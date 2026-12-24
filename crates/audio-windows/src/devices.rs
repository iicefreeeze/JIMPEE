use audio_core::{AudioDeviceInfo, ChannelId, DeviceFlow, JimpeeConfig};
use std::collections::HashMap;

#[cfg(windows)]
use crate::com::ComGuard;
#[cfg(windows)]
use windows::{
    core::PCWSTR,
    Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
    Win32::Media::Audio::{
        eCapture, eConsole, eRender, EDataFlow, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
        DEVICE_STATE_ACTIVE,
    },
    Win32::System::Com::{CoCreateInstance, CLSCTX_ALL, STGM_READ},
};

/// Classifies whether an endpoint name looks like a virtual audio device and suggests a JIMPEE channel.
pub fn classify_virtual_device(name: &str, flow: DeviceFlow) -> (bool, Option<ChannelId>) {
    let lower = name.to_lowercase();
    let is_virtual = lower.contains("jimpee")
        || lower.contains("vb-audio")
        || lower.contains("cable input")
        || lower.contains("cable output")
        || lower.contains("cable-a")
        || lower.contains("cable-b")
        || lower.contains("cable-c")
        || lower.contains("cable-d")
        || lower.contains("virtual audio")
        || lower.contains("sonar")
        || lower.contains("voicemeeter")
        || lower.contains("hi-fi cable");

    if !is_virtual {
        return (false, None);
    }

    let suggested = match flow {
        DeviceFlow::Render => {
            if lower.contains("game") || lower.contains("gaming") || lower.contains("cable-a input") {
                Some(ChannelId::Game)
            } else if lower.contains("chat") || lower.contains("cable-b input") {
                Some(ChannelId::Chat)
            } else if lower.contains("media") || lower.contains("cable-c input") {
                Some(ChannelId::Media)
            } else if lower.contains("aux") || lower.contains("cable-d input") {
                Some(ChannelId::Aux)
            } else if lower.contains("mic") || lower.contains("cable input") {
                // Processed Mic virtual render endpoint (feeds virtual capture mic)
                Some(ChannelId::Mic)
            } else {
                None
            }
        }
        DeviceFlow::Capture => {
            if lower.contains("mic") || lower.contains("cable output") {
                Some(ChannelId::Mic)
            } else {
                None
            }
        }
    };

    (true, suggested)
}

#[cfg(windows)]
pub(crate) unsafe fn get_device_id(device: &IMMDevice) -> String {
    match device.GetId() {
        Ok(pwstr) => {
            let s = pwstr.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as _));
            s
        }
        Err(_) => String::new(),
    }
}

#[cfg(windows)]
pub(crate) unsafe fn get_device_friendly_name(device: &IMMDevice) -> String {
    if let Ok(store) = device.OpenPropertyStore(STGM_READ) {
        if let Ok(prop) = store.GetValue(&PKEY_Device_FriendlyName) {
            let s = prop.to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    "Unknown Audio Device".to_string()
}

/// Enumerates all active Windows Render and Capture audio devices.
pub fn list_audio_devices() -> Vec<AudioDeviceInfo> {
    #[cfg(not(windows))]
    {
        Vec::new()
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        let mut results = Vec::new();
        unsafe {
            let Ok(enumerator) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return results;
            };

            for (data_flow, flow) in [(eRender, DeviceFlow::Render), (eCapture, DeviceFlow::Capture)]
            {
                let default_id = enumerator
                    .GetDefaultAudioEndpoint(data_flow, eConsole)
                    .ok()
                    .map(|d| get_device_id(&d))
                    .unwrap_or_default();

                let Ok(collection) = enumerator.EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE)
                else {
                    continue;
                };
                let count = collection.GetCount().unwrap_or(0);
                for i in 0..count {
                    let Ok(device) = collection.Item(i) else {
                        continue;
                    };
                    let id = get_device_id(&device);
                    let name = get_device_friendly_name(&device);
                    let (is_virtual, suggested_channel) = classify_virtual_device(&name, flow);
                    results.push(AudioDeviceInfo {
                        is_default: !default_id.is_empty() && id == default_id,
                        id,
                        name,
                        flow,
                        is_virtual,
                        suggested_channel,
                    });
                }
            }
        }
        results
    }
}

/// Auto-maps detected virtual playback endpoints (and processed mic output) to JIMPEE channels.
pub fn auto_map_virtual_endpoints(devices: &[AudioDeviceInfo]) -> HashMap<ChannelId, AudioDeviceInfo> {
    let mut mapped = HashMap::new();
    // Priority 1: explicitly named JIMPEE / Sonar / VB-Cable A-D endpoints
    for dev in devices.iter().filter(|d| d.flow == DeviceFlow::Render && d.is_virtual) {
        if let Some(ch) = dev.suggested_channel {
            mapped.entry(ch).or_insert_with(|| dev.clone());
        }
    }
    // Priority 2: any remaining unassigned virtual render endpoints
    let unassigned: Vec<&AudioDeviceInfo> = devices
        .iter()
        .filter(|d| d.flow == DeviceFlow::Render && d.is_virtual && d.suggested_channel.is_none())
        .collect();
    let mut idx = 0;
    for ch in [
        ChannelId::Game,
        ChannelId::Chat,
        ChannelId::Media,
        ChannelId::Aux,
        ChannelId::Mic,
    ] {
        if !mapped.contains_key(&ch) && idx < unassigned.len() {
            mapped.insert(ch, unassigned[idx].clone());
            idx += 1;
        }
    }
    mapped
}

/// Finds the best physical (non-virtual) default output device.
pub fn default_physical_render_device(devices: &[AudioDeviceInfo]) -> Option<AudioDeviceInfo> {
    devices
        .iter()
        .find(|d| d.flow == DeviceFlow::Render && !d.is_virtual && d.is_default)
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.flow == DeviceFlow::Render && !d.is_virtual)
        })
        .cloned()
}

/// Finds the best physical (non-virtual) default microphone input device.
pub fn default_physical_capture_device(devices: &[AudioDeviceInfo]) -> Option<AudioDeviceInfo> {
    devices
        .iter()
        .find(|d| d.flow == DeviceFlow::Capture && !d.is_virtual && d.is_default)
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.flow == DeviceFlow::Capture && !d.is_virtual)
        })
        .cloned()
}

/// Devices the engine should be using for a given configuration and set of connected devices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndpointPlan {
    /// Virtual playback endpoints captured per channel (and the processed mic output).
    pub virtual_endpoints: HashMap<ChannelId, String>,
    pub personal_out: Option<String>,
    pub stream_out: Option<String>,
    pub mic_in: Option<String>,
}

/// Picks the devices to use: the chosen ones when connected, otherwise the default physical ones.
/// The stream output has no fallback, so the stream mix never lands on another device.
pub fn resolve_endpoints(cfg: &JimpeeConfig, devices: &[AudioDeviceInfo]) -> EndpointPlan {
    let connected = |id: &Option<String>, flow: DeviceFlow| {
        id.clone()
            .filter(|id| devices.iter().any(|d| d.flow == flow && d.id == *id))
    };
    let chosen = |ch: ChannelId, flow: DeviceFlow| {
        cfg.channels
            .get(&ch)
            .and_then(|c| connected(&c.device_id, flow))
    };
    EndpointPlan {
        virtual_endpoints: auto_map_virtual_endpoints(devices)
            .into_iter()
            .map(|(ch, dev)| (ch, dev.id))
            .collect(),
        personal_out: chosen(ChannelId::Master, DeviceFlow::Render)
            .or_else(|| default_physical_render_device(devices).map(|d| d.id)),
        stream_out: connected(&cfg.streamer_mode.stream_device_id, DeviceFlow::Render),
        mic_in: chosen(ChannelId::Mic, DeviceFlow::Capture)
            .or_else(|| default_physical_capture_device(devices).map(|d| d.id)),
    }
}

/// Decides when a device change is settled enough to restart the engine.
#[derive(Default)]
pub struct PlanWatcher {
    candidate: Option<EndpointPlan>,
}

impl PlanWatcher {
    /// Returns true once the same new plan has been seen twice in a row
    /// (devices appear and vanish briefly while Windows sets them up).
    pub fn observe(&mut self, current: &EndpointPlan, seen: EndpointPlan) -> bool {
        if seen == *current {
            self.candidate = None;
            return false;
        }
        if self.candidate.as_ref() == Some(&seen) {
            self.candidate = None;
            return true;
        }
        self.candidate = Some(seen);
        false
    }
}

/// Opens `device_id`, or the Windows default device when it is not set or not connected.
#[cfg(windows)]
pub(crate) unsafe fn activate_or_default(
    device_id: Option<&str>,
    flow: EDataFlow,
) -> Option<IAudioClient> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
    let chosen = device_id.and_then(|id| {
        let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
        // Windows still returns unplugged devices here; only activation tells them apart.
        let device = enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok()?;
        device.Activate::<IAudioClient>(CLSCTX_ALL, None).ok()
    });
    chosen.or_else(|| {
        enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .and_then(|d| d.Activate::<IAudioClient>(CLSCTX_ALL, None))
            .ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, name: &str, flow: DeviceFlow, is_default: bool) -> AudioDeviceInfo {
        let (is_virtual, suggested_channel) = classify_virtual_device(name, flow);
        AudioDeviceInfo {
            id: id.into(),
            name: name.into(),
            flow,
            is_default,
            is_virtual,
            suggested_channel,
        }
    }

    fn connected() -> Vec<AudioDeviceInfo> {
        vec![
            device("speakers", "Speakers (Realtek)", DeviceFlow::Render, true),
            device("headset", "Headset (USB)", DeviceFlow::Render, false),
            device("game", "Sonar - Gaming", DeviceFlow::Render, false),
            device("stream", "Capture Card", DeviceFlow::Render, false),
            device("webcam", "Webcam Mic", DeviceFlow::Capture, true),
            device("headset-mic", "Headset Mic (USB)", DeviceFlow::Capture, false),
        ]
    }

    fn config() -> JimpeeConfig {
        let mut cfg = JimpeeConfig::default();
        cfg.channels.get_mut(&ChannelId::Master).unwrap().device_id = Some("headset".into());
        cfg.channels.get_mut(&ChannelId::Mic).unwrap().device_id = Some("headset-mic".into());
        cfg.streamer_mode.stream_device_id = Some("stream".into());
        cfg
    }

    fn without(ids: &[&str]) -> Vec<AudioDeviceInfo> {
        let mut devices = connected();
        devices.retain(|d| !ids.contains(&d.id.as_str()));
        devices
    }

    #[test]
    fn unplugged_headset_falls_back_then_comes_back() {
        let cfg = config();
        let normal = resolve_endpoints(&cfg, &connected());
        assert_eq!(normal.personal_out.as_deref(), Some("headset"));
        assert_eq!(normal.mic_in.as_deref(), Some("headset-mic"));
        assert_eq!(normal.virtual_endpoints[&ChannelId::Game], "game");

        let unplugged = resolve_endpoints(&cfg, &without(&["headset", "headset-mic"]));
        assert_eq!(unplugged.personal_out.as_deref(), Some("speakers"));
        assert_eq!(unplugged.mic_in.as_deref(), Some("webcam"));

        assert_eq!(resolve_endpoints(&cfg, &connected()), normal);
    }

    #[test]
    fn stream_mix_is_never_sent_to_another_device() {
        let plan = resolve_endpoints(&config(), &without(&["stream"]));
        assert_eq!(plan.stream_out, None);
    }

    #[test]
    fn default_output_is_followed_but_never_a_virtual_one() {
        let cfg = JimpeeConfig::default();
        let mut devices = connected();
        devices[0].is_default = false;
        devices[1].is_default = true;
        assert_eq!(resolve_endpoints(&cfg, &devices).personal_out.as_deref(), Some("headset"));
        devices[1].is_default = false;
        devices[2].is_default = true;
        assert_eq!(resolve_endpoints(&cfg, &devices).personal_out.as_deref(), Some("speakers"));
    }

    #[test]
    fn no_device_at_all_is_not_an_error() {
        assert_eq!(resolve_endpoints(&config(), &[]), EndpointPlan::default());
    }

    #[test]
    fn engine_restarts_once_and_only_for_a_settled_change() {
        let cfg = config();
        let current = resolve_endpoints(&cfg, &connected());
        let unplugged = resolve_endpoints(&cfg, &without(&["headset"]));
        let mut watcher = PlanWatcher::default();

        assert!(!watcher.observe(&current, current.clone()));
        assert!(!watcher.observe(&current, unplugged.clone()));
        assert!(!watcher.observe(&current, current.clone()), "a brief dropout is ignored");
        assert!(!watcher.observe(&current, unplugged.clone()));
        assert!(watcher.observe(&current, unplugged.clone()));
        assert!(!watcher.observe(&unplugged, unplugged.clone()));
    }
}
