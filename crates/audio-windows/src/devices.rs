use audio_core::{AudioDeviceInfo, ChannelId, DeviceFlow};
use std::collections::HashMap;

#[cfg(windows)]
use crate::com::ComGuard;
#[cfg(windows)]
use windows::{
    Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
    Win32::Media::Audio::{
        eCapture, eConsole, eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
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
            if lower.contains("game") || lower.contains("gaming") || lower.contains("cable-a input")
            {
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

            for (data_flow, flow) in [
                (eRender, DeviceFlow::Render),
                (eCapture, DeviceFlow::Capture),
            ] {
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
pub fn auto_map_virtual_endpoints(
    devices: &[AudioDeviceInfo],
) -> HashMap<ChannelId, AudioDeviceInfo> {
    let mut mapped = HashMap::new();
    auto_map_into(&mut mapped, devices);
    mapped
}

/// Same as [`auto_map_virtual_endpoints`], keeping the channels already present in `mapped`.
pub(crate) fn auto_map_into(
    mapped: &mut HashMap<ChannelId, AudioDeviceInfo>,
    devices: &[AudioDeviceInfo],
) {
    // Priority 1: explicitly named JIMPEE / Sonar / VB-Cable A-D endpoints
    for dev in devices
        .iter()
        .filter(|d| d.flow == DeviceFlow::Render && d.is_virtual)
    {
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
