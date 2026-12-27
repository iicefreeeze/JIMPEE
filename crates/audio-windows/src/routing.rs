//! Pure audio routing decisions: which virtual cable serves which channel, which device each
//! channel plays on, and which apps must be moved.
//!
//! Nothing here touches Windows. The engine, the session worker and the UI all read the same
//! [`EnginePlan`], so what the mixer shows is what actually happens.

use crate::devices::{
    auto_map_into, default_physical_capture_device, default_physical_render_device,
};
use audio_core::{AudioDeviceInfo, AudioSessionInfo, ChannelId, DeviceFlow, JimpeeConfig};
use std::collections::{HashMap, HashSet};

/// Channels a virtual cable can serve, in the order explicit choices are honoured.
pub const CABLE_CHANNELS: [ChannelId; 5] = [
    ChannelId::Game,
    ChannelId::Chat,
    ChannelId::Media,
    ChannelId::Aux,
    ChannelId::Mic,
];

/// A physical endpoint, plus whether the stream follows the Windows default device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointTarget {
    pub id: String,
    pub follow_default: bool,
}

impl EndpointTarget {
    /// Streams that follow the Windows default rebind by themselves, so their current ID is irrelevant.
    fn same_as(&self, other: &Self) -> bool {
        self.follow_default == other.follow_default && (self.follow_default || self.id == other.id)
    }
}

/// Complete routing decision for one (config, devices, Direct Mic APO) state.
#[derive(Debug, Clone, Default)]
pub struct EnginePlan {
    /// Virtual cable serving each channel (EQ & effects are only possible on these channels).
    pub virtual_map: HashMap<ChannelId, String>,
    /// Channels with their own connected output device (absent = follows Master).
    pub channel_outputs: HashMap<ChannelId, String>,
    /// Master (headset) output.
    pub personal: Option<EndpointTarget>,
    /// Streamer Mode output.
    pub stream_out: Option<String>,
    /// Physical microphone input.
    pub mic_in: Option<EndpointTarget>,
}

impl EnginePlan {
    pub fn resolve(cfg: &JimpeeConfig, devices: &[AudioDeviceInfo], apo_installed: bool) -> Self {
        let personal = resolve_target(
            saved_device(cfg, ChannelId::Master),
            devices,
            DeviceFlow::Render,
        );
        let mic_in = resolve_target(
            saved_device(cfg, ChannelId::Mic),
            devices,
            DeviceFlow::Capture,
        );
        let stream_out = stream_device(cfg)
            .filter(|id| is_active(devices, id, DeviceFlow::Render))
            .filter(|id| personal.as_ref().map(|p| p.id.as_str()) != Some(*id))
            .map(String::from);

        let channel_outputs = ChannelId::PLAYBACK_CHANNELS
            .into_iter()
            .filter_map(|ch| {
                let id = saved_device(cfg, ch)?;
                devices
                    .iter()
                    .any(|d| d.id == id && d.flow == DeviceFlow::Render && !d.is_virtual)
                    .then(|| (ch, id.to_string()))
            })
            .collect();

        let virtual_map = resolve_virtual_endpoints(cfg, devices, apo_installed)
            .into_iter()
            .map(|(ch, dev)| (ch, dev.id))
            .collect();

        Self {
            virtual_map,
            channel_outputs,
            personal,
            stream_out,
            mic_in,
        }
    }

    /// True when switching from `other` to `self` would not change any audio stream.
    pub fn same_routing(&self, other: &Self) -> bool {
        fn same(a: &Option<EndpointTarget>, b: &Option<EndpointTarget>) -> bool {
            match (a, b) {
                (Some(a), Some(b)) => a.same_as(b),
                (None, None) => true,
                _ => false,
            }
        }
        self.virtual_map == other.virtual_map
            && self.channel_outputs == other.channel_outputs
            && self.stream_out == other.stream_out
            && same(&self.personal, &other.personal)
            && same(&self.mic_in, &other.mic_in)
    }
}

fn non_empty(id: Option<&String>) -> Option<&str> {
    id.map(|s| s.trim()).filter(|s| !s.is_empty())
}

fn saved_device(cfg: &JimpeeConfig, ch: ChannelId) -> Option<&str> {
    non_empty(cfg.channels.get(&ch).and_then(|c| c.device_id.as_ref()))
}

/// Streamer Mode output, only while Streamer Mode is on (toggling it restarts the engine).
fn stream_device(cfg: &JimpeeConfig) -> Option<&str> {
    if !cfg.streamer_mode.enabled {
        return None;
    }
    non_empty(cfg.streamer_mode.stream_device_id.as_ref())
}

fn is_active(devices: &[AudioDeviceInfo], id: &str, flow: DeviceFlow) -> bool {
    devices.iter().any(|d| d.id == id && d.flow == flow)
}

/// Uses the saved device while it is connected, otherwise the default physical device.
/// A virtual cable set as Windows default is never followed: JIMPEE would play into its own input.
fn resolve_target(
    saved: Option<&str>,
    devices: &[AudioDeviceInfo],
    flow: DeviceFlow,
) -> Option<EndpointTarget> {
    if let Some(id) = saved {
        if is_active(devices, id, flow) {
            return Some(EndpointTarget {
                id: id.to_string(),
                follow_default: false,
            });
        }
        log::warn!(
            "Saved {flow:?} device '{id}' is unavailable; using the default physical device"
        );
    }
    let fallback = match flow {
        DeviceFlow::Render => default_physical_render_device(devices),
        DeviceFlow::Capture => default_physical_capture_device(devices),
    }?;
    Some(EndpointTarget {
        follow_default: fallback.is_default,
        id: fallback.id,
    })
}

/// `CABLE Input` from the free VB-Audio driver: detected as Mic, but usable for any channel.
fn is_generic_cable(dev: &AudioDeviceInfo) -> bool {
    dev.suggested_channel == Some(ChannelId::Mic) && dev.name.to_lowercase().contains("cable input")
}

/// Decides which virtual cable serves each channel: the user's explicit choices first, then
/// detection by name. When the Direct Mic APO already handles the microphone, a generic cable is
/// more useful on a playback channel, so it goes to Chat (or the first free one).
pub fn resolve_virtual_endpoints(
    cfg: &JimpeeConfig,
    devices: &[AudioDeviceInfo],
    apo_installed: bool,
) -> HashMap<ChannelId, AudioDeviceInfo> {
    // Devices JIMPEE plays into can never double as a cable (instant feedback loop).
    let mut taken: HashSet<&str> = ChannelId::PLAYBACK_CHANNELS
        .into_iter()
        .chain([ChannelId::Master])
        .filter_map(|ch| saved_device(cfg, ch))
        .chain(stream_device(cfg))
        .collect();

    let cables: Vec<&AudioDeviceInfo> = devices
        .iter()
        .filter(|d| d.flow == DeviceFlow::Render && d.is_virtual)
        .collect();

    let mut mapped = HashMap::new();
    for ch in CABLE_CHANNELS {
        let bound = non_empty(
            cfg.channels
                .get(&ch)
                .and_then(|c| c.virtual_endpoint_id.as_ref()),
        );
        if let Some(dev) = bound.and_then(|id| cables.iter().find(|d| d.id == id)) {
            if taken.insert(dev.id.as_str()) {
                mapped.insert(ch, (*dev).clone());
            }
        }
    }

    let mut rest: Vec<AudioDeviceInfo> = cables
        .into_iter()
        .filter(|d| !taken.contains(d.id.as_str()))
        .cloned()
        .collect();

    if apo_installed {
        for i in 0..rest.len() {
            if !is_generic_cable(&rest[i]) {
                continue;
            }
            let free = [
                ChannelId::Chat,
                ChannelId::Game,
                ChannelId::Media,
                ChannelId::Aux,
            ]
            .into_iter()
            .find(|ch| {
                !mapped.contains_key(ch) && !rest.iter().any(|d| d.suggested_channel == Some(*ch))
            });
            if free.is_some() {
                rest[i].suggested_channel = free;
            }
        }
    }

    auto_map_into(&mut mapped, &rest);
    mapped
}

/// One render stream per distinct output device. Bus 0 is always the Master output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputBuses {
    /// Devices of buses 1.. (bus 0 is Master and is not listed).
    pub extra_devices: Vec<String>,
    by_channel: HashMap<ChannelId, usize>,
}

impl OutputBuses {
    pub fn bus_for(&self, ch: ChannelId) -> usize {
        self.by_channel.get(&ch).copied().unwrap_or(0)
    }
}

/// Groups cable-fed channels by output device so channels sharing a device share one stream.
/// Channels without a cable never reach the engine: Windows plays their apps directly.
pub fn assign_output_buses(plan: &EnginePlan) -> OutputBuses {
    let mut buses = OutputBuses::default();
    let master = plan.personal.as_ref().map(|p| p.id.as_str());
    for ch in ChannelId::PLAYBACK_CHANNELS {
        if !plan.virtual_map.contains_key(&ch) {
            continue;
        }
        let Some(dev) = plan.channel_outputs.get(&ch) else {
            continue;
        };
        if master == Some(dev.as_str()) {
            continue;
        }
        let idx = match buses.extra_devices.iter().position(|d| d == dev) {
            Some(i) => i,
            None => {
                buses.extra_devices.push(dev.clone());
                buses.extra_devices.len() - 1
            }
        };
        buses.by_channel.insert(ch, idx + 1);
    }
    buses
}

/// A per-app output change to request from Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRouteAction {
    pub pid: u32,
    pub process_name: String,
    /// Endpoint to move the app to, or `None` to give it back to the Windows default output.
    pub endpoint: Option<String>,
}

/// Keeps every app on the output its channel asks for, trying each move only once per process so
/// an app that refuses (or that the user moved elsewhere in Windows) is left alone.
#[derive(Debug, Default)]
pub struct AppRouter {
    /// Output each live process was last sent to, or was found on.
    handled: HashMap<u32, Option<String>>,
}

impl AppRouter {
    pub fn plan(
        &mut self,
        sessions: &[AudioSessionInfo],
        cfg: &JimpeeConfig,
        plan: &EnginePlan,
    ) -> Vec<AppRouteAction> {
        let alive: HashSet<u32> = sessions.iter().map(|s| s.pid).collect();
        self.handled.retain(|pid, _| alive.contains(pid));

        let mut actions = Vec::new();
        for s in sessions.iter().filter(|s| !s.is_capture) {
            let target = cfg
                .app_routes
                .get(&s.process_name)
                .filter(|ch| ChannelId::PLAYBACK_CHANNELS.contains(ch))
                .and_then(|ch| {
                    plan.virtual_map
                        .get(ch)
                        .or_else(|| plan.channel_outputs.get(ch))
                });
            let pinned = cfg.app_output_pins.get(&s.process_name);
            let wanted = match target {
                Some(ep) => s.device_id != *ep || pinned != Some(ep),
                None => pinned.is_some(),
            };
            let already_handled = self.handled.get(&s.pid) == Some(&target.cloned());
            self.handled.insert(s.pid, target.cloned());
            if wanted && !already_handled {
                actions.push(AppRouteAction {
                    pid: s.pid,
                    process_name: s.process_name.clone(),
                    endpoint: target.cloned(),
                });
            }
        }
        actions
    }
}

/// Apps JIMPEE placed on one of its cables. They would be silent once JIMPEE stops, so they are
/// handed back to Windows on quit (and moved again on the next launch).
pub fn apps_on_cables(
    sessions: &[AudioSessionInfo],
    cfg: &JimpeeConfig,
    plan: &EnginePlan,
) -> Vec<AppRouteAction> {
    let cables: HashSet<&str> = plan.virtual_map.values().map(String::as_str).collect();
    sessions
        .iter()
        .filter(|s| !s.is_capture)
        .filter(|s| {
            cfg.app_output_pins
                .get(&s.process_name)
                .is_some_and(|ep| cables.contains(ep.as_str()))
        })
        .map(|s| AppRouteAction {
            pid: s.pid,
            process_name: s.process_name.clone(),
            endpoint: None,
        })
        .collect()
}

/// Where an app handed back by JIMPEE should play: the Windows default (`None`), unless that
/// default is itself a virtual cable nobody would hear, in which case the Master output.
pub fn release_endpoint(plan: &EnginePlan, devices: &[AudioDeviceInfo]) -> Option<String> {
    let default_is_cable = devices
        .iter()
        .any(|d| d.flow == DeviceFlow::Render && d.is_default && d.is_virtual);
    default_is_cable
        .then(|| plan.personal.as_ref().map(|p| p.id.clone()))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CABLE: &str = "CABLE Input (VB-Audio Virtual Cable)";

    fn dev(id: &str, name: &str, flow: DeviceFlow, is_default: bool) -> AudioDeviceInfo {
        let (is_virtual, suggested_channel) = crate::devices::classify_virtual_device(name, flow);
        AudioDeviceInfo {
            id: id.into(),
            name: name.into(),
            flow,
            is_default,
            is_virtual,
            suggested_channel,
        }
    }

    fn out(id: &str, name: &str) -> AudioDeviceInfo {
        dev(id, name, DeviceFlow::Render, false)
    }

    fn default_out(id: &str, name: &str) -> AudioDeviceInfo {
        dev(id, name, DeviceFlow::Render, true)
    }

    fn set_device(cfg: &mut JimpeeConfig, ch: ChannelId, id: &str) {
        cfg.channels.get_mut(&ch).unwrap().device_id = Some(id.into());
    }

    fn session(pid: u32, process: &str, device_id: &str) -> AudioSessionInfo {
        AudioSessionInfo {
            pid,
            process_name: process.into(),
            display_name: process.into(),
            friendly_app: process.into(),
            description: String::new(),
            exe_path: String::new(),
            device_id: device_id.into(),
            assigned_channel: None,
            is_capture: false,
            volume: 1.0,
            muted: false,
            peak: 0.0,
        }
    }

    #[test]
    fn single_cable_serves_mic_without_apo_and_chat_with_apo() {
        let cfg = JimpeeConfig::default();
        let devices = [default_out("spk", "Speakers"), out("cable", CABLE)];
        let without = EnginePlan::resolve(&cfg, &devices, false);
        assert_eq!(
            without.virtual_map,
            HashMap::from([(ChannelId::Mic, "cable".into())])
        );
        let with = EnginePlan::resolve(&cfg, &devices, true);
        assert_eq!(
            with.virtual_map,
            HashMap::from([(ChannelId::Chat, "cable".into())])
        );
    }

    #[test]
    fn apo_rule_keeps_named_cables_and_real_virtual_mics_in_place() {
        let cfg = JimpeeConfig::default();
        let devices = [
            default_out("spk", "Speakers"),
            out("b", "CABLE-B Input (VB-Audio Cable B)"),
            out("cable", CABLE),
            out("sonar-mic", "SteelSeries Sonar - Microphone"),
        ];
        let map = EnginePlan::resolve(&cfg, &devices, true).virtual_map;
        assert_eq!(map[&ChannelId::Chat], "b");
        assert_eq!(map[&ChannelId::Game], "cable");
        assert_eq!(map[&ChannelId::Mic], "sonar-mic");
    }

    #[test]
    fn explicit_cable_choice_wins_and_a_cable_serves_one_channel() {
        let mut cfg = JimpeeConfig::default();
        let devices = [default_out("spk", "Speakers"), out("cable", CABLE)];
        cfg.bind_virtual_endpoint("cable", Some(ChannelId::Game));
        cfg.bind_virtual_endpoint("cable", Some(ChannelId::Media));
        for apo in [false, true] {
            assert_eq!(
                EnginePlan::resolve(&cfg, &devices, apo).virtual_map,
                HashMap::from([(ChannelId::Media, "cable".into())])
            );
        }
        cfg.bind_virtual_endpoint("cable", None);
        assert!(EnginePlan::resolve(&cfg, &devices, true)
            .virtual_map
            .contains_key(&ChannelId::Chat));

        // A choice for an unplugged cable is ignored, not applied to another one.
        cfg.bind_virtual_endpoint("gone", Some(ChannelId::Aux));
        assert!(!EnginePlan::resolve(&cfg, &devices, true)
            .virtual_map
            .contains_key(&ChannelId::Aux));
    }

    #[test]
    fn devices_jimpee_plays_into_are_never_used_as_cables() {
        let mut cfg = JimpeeConfig::default();
        let devices = [default_out("spk", "Speakers"), out("cable", CABLE)];
        cfg.streamer_mode.stream_device_id = Some("cable".into());

        let off = EnginePlan::resolve(&cfg, &devices, false);
        assert!(off.virtual_map.contains_key(&ChannelId::Mic));
        assert_eq!(off.stream_out, None);

        cfg.streamer_mode.enabled = true;
        cfg.bind_virtual_endpoint("cable", Some(ChannelId::Chat));
        let on = EnginePlan::resolve(&cfg, &devices, false);
        assert!(on.virtual_map.is_empty());
        assert_eq!(on.stream_out.as_deref(), Some("cable"));
    }

    #[test]
    fn saved_headset_falls_back_when_missing_and_returns_when_reconnected() {
        let mut cfg = JimpeeConfig::default();
        set_device(&mut cfg, ChannelId::Master, "headset");
        set_device(&mut cfg, ChannelId::Game, "headset");
        let without = [default_out("spk", "Speakers")];
        let with = [default_out("spk", "Speakers"), out("headset", "Arctis")];

        let missing = EnginePlan::resolve(&cfg, &without, false);
        assert_eq!(
            missing.personal,
            Some(EndpointTarget {
                id: "spk".into(),
                follow_default: true
            })
        );
        assert!(missing.channel_outputs.is_empty());

        let back = EnginePlan::resolve(&cfg, &with, false);
        assert_eq!(
            back.personal,
            Some(EndpointTarget {
                id: "headset".into(),
                follow_default: false
            })
        );
        assert_eq!(back.channel_outputs[&ChannelId::Game], "headset");
        assert!(!back.same_routing(&missing));
    }

    #[test]
    fn virtual_windows_default_is_never_followed() {
        let cfg = JimpeeConfig::default();
        let devices = [
            default_out("cable", CABLE),
            out("spk", "Speakers"),
            dev(
                "cable-out",
                "CABLE Output (VB-Audio Virtual Cable)",
                DeviceFlow::Capture,
                true,
            ),
            dev("mic", "Focusrite USB", DeviceFlow::Capture, false),
        ];
        let plan = EnginePlan::resolve(&cfg, &devices, false);
        let fixed = |id: &str| {
            Some(EndpointTarget {
                id: id.into(),
                follow_default: false,
            })
        };
        assert_eq!(plan.personal, fixed("spk"));
        assert_eq!(plan.mic_in, fixed("mic"));
        assert_eq!(release_endpoint(&plan, &devices).as_deref(), Some("spk"));
        assert_eq!(
            release_endpoint(&plan, &[default_out("spk", "Speakers")]),
            None
        );
    }

    #[test]
    fn unrelated_device_changes_do_not_require_a_restart() {
        let cfg = JimpeeConfig::default();
        let a = EnginePlan::resolve(&cfg, &[default_out("spk", "Speakers")], false);
        let b = EnginePlan::resolve(
            &cfg,
            &[out("spk", "Speakers"), default_out("hdmi", "TV")],
            false,
        );
        assert!(a.same_routing(&b), "default-following streams rebind alone");
        let c = EnginePlan::resolve(
            &cfg,
            &[default_out("spk", "Speakers"), out("cable", CABLE)],
            false,
        );
        assert!(!a.same_routing(&c));
    }

    #[test]
    fn channels_sharing_a_device_share_one_bus_and_master_is_not_duplicated() {
        let mut cfg = JimpeeConfig::default();
        set_device(&mut cfg, ChannelId::Master, "headset");
        set_device(&mut cfg, ChannelId::Game, "spk");
        set_device(&mut cfg, ChannelId::Chat, "headset");
        set_device(&mut cfg, ChannelId::Media, "spk");
        set_device(&mut cfg, ChannelId::Aux, "tv");
        let devices = [
            default_out("spk", "Speakers"),
            out("headset", "Arctis"),
            out("tv", "HDMI"),
            out("a", "CABLE-A Input (VB-Audio)"),
            out("b", "CABLE-B Input (VB-Audio)"),
            out("c", "CABLE-C Input (VB-Audio)"),
        ];
        let buses = assign_output_buses(&EnginePlan::resolve(&cfg, &devices, false));
        assert_eq!(buses.extra_devices, vec!["spk".to_string()]);
        assert_eq!(buses.bus_for(ChannelId::Game), 1);
        assert_eq!(buses.bus_for(ChannelId::Media), 1);
        assert_eq!(buses.bus_for(ChannelId::Chat), 0, "same device as Master");
        assert_eq!(buses.bus_for(ChannelId::Aux), 0, "no cable: not mixed here");
    }

    #[test]
    fn apps_move_to_their_channel_output_once_then_are_left_alone() {
        let mut cfg = JimpeeConfig::default();
        cfg.app_routes.insert("game.exe".into(), ChannelId::Game);
        set_device(&mut cfg, ChannelId::Game, "tv");
        let devices = [default_out("spk", "Speakers"), out("tv", "HDMI")];
        let plan = EnginePlan::resolve(&cfg, &devices, false);
        let mut router = AppRouter::default();
        let sessions = [
            session(10, "game.exe", "spk"),
            session(11, "other.exe", "spk"),
        ];

        let first = router.plan(&sessions, &cfg, &plan);
        assert_eq!(
            first,
            vec![AppRouteAction {
                pid: 10,
                process_name: "game.exe".into(),
                endpoint: Some("tv".into()),
            }]
        );
        assert!(
            router.plan(&sessions, &cfg, &plan).is_empty(),
            "no retry loop when the app refuses to move"
        );

        // Changing the channel's device, then changing it back, asks again each time.
        set_device(&mut cfg, ChannelId::Game, "spk");
        let to_spk = EnginePlan::resolve(&cfg, &devices, false);
        assert_eq!(router.plan(&sessions, &cfg, &to_spk).len(), 1);
        assert_eq!(router.plan(&sessions, &cfg, &plan).len(), 1);

        // The app restarts: a new process gets its own attempt.
        let relaunched = [session(20, "game.exe", "spk")];
        assert_eq!(router.plan(&relaunched, &cfg, &plan).len(), 1);

        // Settled on the right device.
        cfg.app_output_pins.insert("game.exe".into(), "tv".into());
        assert!(router
            .plan(&[session(20, "game.exe", "tv")], &cfg, &plan)
            .is_empty());

        // The user then moves it in the Windows mixer: their choice is respected.
        assert!(router
            .plan(&[session(20, "game.exe", "spk")], &cfg, &plan)
            .is_empty());
    }

    #[test]
    fn cable_takes_precedence_over_the_channel_device_for_apps() {
        let mut cfg = JimpeeConfig::default();
        cfg.app_routes.insert("discord.exe".into(), ChannelId::Chat);
        set_device(&mut cfg, ChannelId::Chat, "tv");
        let devices = [
            default_out("spk", "Speakers"),
            out("tv", "HDMI"),
            out("cable", CABLE),
        ];
        let plan = EnginePlan::resolve(&cfg, &devices, true);
        let actions = AppRouter::default().plan(&[session(1, "discord.exe", "spk")], &cfg, &plan);
        assert_eq!(actions[0].endpoint.as_deref(), Some("cable"));
    }

    #[test]
    fn only_outputs_set_by_jimpee_are_released() {
        let mut cfg = JimpeeConfig::default();
        cfg.app_routes.insert("game.exe".into(), ChannelId::Game);
        let devices = [default_out("spk", "Speakers"), out("tv", "HDMI")];
        let plan = EnginePlan::resolve(&cfg, &devices, false);
        let sessions = [
            session(1, "game.exe", "tv"),
            session(2, "chosen-in-windows.exe", "tv"),
        ];
        assert!(AppRouter::default().plan(&sessions, &cfg, &plan).is_empty());

        // Next launch, with an output JIMPEE set earlier for a channel that no longer has one.
        cfg.app_output_pins.insert("game.exe".into(), "tv".into());
        let mut router = AppRouter::default();
        let released = router.plan(&sessions, &cfg, &plan);
        assert_eq!(released.len(), 1);
        assert_eq!((released[0].pid, &released[0].endpoint), (1, &None));
        assert!(router.plan(&sessions, &cfg, &plan).is_empty());
    }

    #[test]
    fn driver_status_says_which_channels_have_effects() {
        let cfg = JimpeeConfig::default();
        let spk = default_out("spk", "Speakers");
        let none = crate::driver_status_from(&cfg, std::slice::from_ref(&spk), true);
        assert!(!none.virtual_drivers_detected);
        assert!(none.message.contains("need a virtual cable"));

        let devices = [spk, out("cable", CABLE)];
        let mic_only = crate::driver_status_from(&cfg, &devices, false);
        assert!(mic_only.virtual_drivers_detected);
        assert!(mic_only.message.contains("no playback channel uses it"));

        let chat = crate::driver_status_from(&cfg, &devices, true);
        assert_eq!(chat.mapped_endpoints[&ChannelId::Chat], CABLE);
        assert!(chat.message.contains("available on: CHAT"));
        assert!(chat.message.contains("Volume only: GAME, MEDIA, AUX"));
    }

    #[test]
    fn quitting_hands_back_only_apps_left_on_a_cable() {
        let mut cfg = JimpeeConfig::default();
        cfg.app_output_pins
            .insert("discord.exe".into(), "cable".into());
        cfg.app_output_pins.insert("game.exe".into(), "tv".into());
        let devices = [default_out("spk", "Speakers"), out("cable", CABLE)];
        let plan = EnginePlan::resolve(&cfg, &devices, true);
        let sessions = [
            session(1, "discord.exe", "cable"),
            session(2, "game.exe", "tv"),
            session(3, "spotify.exe", "spk"),
        ];
        let actions = apps_on_cables(&sessions, &cfg, &plan);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].process_name, "discord.exe");
    }
}
