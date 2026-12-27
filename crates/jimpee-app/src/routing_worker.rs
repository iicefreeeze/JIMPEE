//! Background worker that keeps Windows in line with the mixer: it follows device changes, moves
//! apps to their channel's output, and gives newly opened apps their channel's volume.

use crate::{save_config_serialized, wake_ui_if_visible};
use audio_core::{AudioDeviceInfo, AudioSessionInfo, DriverStatus, JimpeeConfig};
use audio_windows::{
    apps_on_cables, check_mic_apo_status, clear_process_audio_endpoint, driver_status_from,
    list_audio_devices, list_audio_sessions, release_endpoint, set_process_audio_endpoint,
    sync_new_session_volumes, AppRouteAction, AppRouter, AudioEngine, EnginePlan, KnownSessions,
};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(125);
/// Session scan period, in ticks: 2.5 s while the window is visible, 4 s in the tray.
const VISIBLE_SCAN_TICKS: u32 = 20;
const HIDDEN_SCAN_TICKS: u32 = 32;
/// Plugging in one device fires several events; wait for them to settle.
const DEVICE_SETTLE: Duration = Duration::from_millis(800);
/// Quitting must stay instant even if the Windows audio service hangs.
const RELEASE_TIMEOUT: Duration = Duration::from_millis(600);

/// Fresh device list for the UI after something was plugged in or removed.
pub struct DeviceRefresh {
    pub devices: Vec<AudioDeviceInfo>,
    pub driver_status: DriverStatus,
}

pub struct RoutingWorker {
    pub config: Arc<Mutex<JimpeeConfig>>,
    pub engine: Arc<Mutex<AudioEngine>>,
    pub sessions: Arc<Mutex<Vec<AudioSessionInfo>>>,
    pub sessions_gen: Arc<AtomicU64>,
    pub device_refresh: Arc<Mutex<Option<DeviceRefresh>>>,
    pub refresh_req: Arc<AtomicBool>,
    pub engine_restart_pending: Arc<AtomicBool>,
    pub bg_busy: Arc<AtomicBool>,
    pub quitting: Arc<AtomicBool>,
    pub window_hidden: Arc<AtomicBool>,
    pub window_minimized: Arc<AtomicBool>,
    pub ctx: egui::Context,
    /// False in screenshot mode, which must not touch the user's apps.
    pub manage_apps: bool,
}

impl RoutingWorker {
    pub fn spawn(self, devices: Vec<AudioDeviceInfo>) {
        let _ = std::thread::Builder::new()
            .name("jimpee-routing".into())
            .spawn(move || self.run(devices));
    }

    fn run(self, mut devices: Vec<AudioDeviceInfo>) {
        let changes = self.engine.lock().device_changes();
        let mut last_change = 0;
        let mut changed_at: Option<Instant> = None;
        let mut router = AppRouter::default();
        let mut known_sessions = KnownSessions::default();
        let mut ticks = 0u32;

        while !self.quitting.load(Ordering::Acquire) {
            std::thread::sleep(TICK);
            ticks = ticks.wrapping_add(1);

            let change = changes.value();
            if change != last_change {
                last_change = change;
                changed_at = Some(Instant::now());
            }
            // Driver and APO installers restart the audio service and refresh everything themselves.
            let busy = self.bg_busy.load(Ordering::Acquire);
            if !busy && changed_at.is_some_and(|t| t.elapsed() >= DEVICE_SETTLE) {
                changed_at = match self.refresh_devices(&mut devices) {
                    true => None,
                    false => Some(Instant::now()),
                };
            }

            let hidden = self.window_hidden.load(Ordering::Acquire)
                || self.window_minimized.load(Ordering::Acquire);
            let period = if hidden {
                HIDDEN_SCAN_TICKS
            } else {
                VISIBLE_SCAN_TICKS
            };
            let forced = self.refresh_req.swap(false, Ordering::AcqRel);
            if !forced && !ticks.is_multiple_of(period) {
                continue;
            }
            let Some(plan) = self.engine.try_lock().map(|e| e.plan()) else {
                if forced {
                    self.refresh_req.store(true, Ordering::Release);
                }
                continue;
            };
            let cfg = self.config.lock().clone();
            let sessions = list_audio_sessions(&cfg.app_routes, &plan.virtual_map);
            if self.manage_apps && !busy && !self.quitting.load(Ordering::Acquire) {
                let actions = router.plan(&sessions, &cfg, &plan);
                self.move_apps(actions, release_endpoint(&plan, &devices));
                sync_new_session_volumes(&cfg, &plan.virtual_map, &mut known_sessions);
            }
            *self.sessions.lock() = sessions;
            self.sessions_gen.fetch_add(1, Ordering::Release);
            if forced {
                wake_ui_if_visible(&self.ctx, &self.window_hidden, &self.window_minimized);
            }
        }
    }

    /// Publishes the new device list and restarts the engine only if a stream must change.
    /// Returns false when Windows is not ready yet and the refresh must be retried.
    fn refresh_devices(&self, devices: &mut Vec<AudioDeviceInfo>) -> bool {
        let fresh = list_audio_devices();
        if fresh.is_empty() {
            return false;
        }
        let Some(current) = self.engine.try_lock().map(|e| e.plan()) else {
            return false;
        };
        let cfg = self.config.lock().clone();
        let apo_installed = check_mic_apo_status(false).installed;
        if !EnginePlan::resolve(&cfg, &fresh, apo_installed).same_routing(&current) {
            log::info!("[routing] audio devices changed; restarting the engine on the new routing");
            self.engine_restart_pending.store(true, Ordering::Release);
        }
        if fresh != *devices {
            *self.device_refresh.lock() = Some(DeviceRefresh {
                driver_status: driver_status_from(&cfg, &fresh, apo_installed),
                devices: fresh.clone(),
            });
            *devices = fresh;
        }
        self.refresh_req.store(true, Ordering::Release);
        true
    }

    fn move_apps(&self, actions: Vec<AppRouteAction>, release_to: Option<String>) {
        if actions.is_empty() {
            return;
        }
        apply_app_routes(&self.config, actions, release_to.as_deref());
        let cfg = self.config.lock().clone();
        save_config_serialized(&cfg);
    }
}

/// Requests each move from Windows and remembers the ones that succeeded.
fn apply_app_routes(
    config: &Mutex<JimpeeConfig>,
    actions: Vec<AppRouteAction>,
    release_to: Option<&str>,
) {
    for action in actions {
        let moved = match action.endpoint.as_deref().or(release_to) {
            Some(endpoint) => set_process_audio_endpoint(action.pid, endpoint),
            None => clear_process_audio_endpoint(action.pid),
        };
        if moved != Ok(true) {
            log::warn!(
                "[routing] Windows refused to move {} (PID {})",
                action.process_name,
                action.pid
            );
            continue;
        }
        let pins = &mut config.lock().app_output_pins;
        match action.endpoint {
            Some(endpoint) => pins.insert(action.process_name, endpoint),
            None => pins.remove(&action.process_name),
        };
    }
}

/// Gives one app back to Windows because the user removed it from its channel.
pub fn release_app(
    config: Arc<Mutex<JimpeeConfig>>,
    pid: u32,
    process_name: String,
    release_to: Option<String>,
) {
    let _ = std::thread::Builder::new()
        .name("jimpee-release-app".into())
        .spawn(move || {
            let action = AppRouteAction {
                pid,
                process_name,
                endpoint: None,
            };
            apply_app_routes(&config, vec![action], release_to.as_deref());
            let cfg = config.lock().clone();
            save_config_serialized(&cfg);
        });
}

/// Hands running apps placed on a virtual cable back to Windows, so nothing goes silent once
/// JIMPEE stops. They return to their channel on the next launch.
pub fn release_apps_on_quit(
    config: &Arc<Mutex<JimpeeConfig>>,
    plan: EnginePlan,
    devices: Vec<AudioDeviceInfo>,
) {
    if plan.virtual_map.is_empty() || config.lock().app_output_pins.is_empty() {
        return;
    }
    let config = config.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("jimpee-release-apps".into())
        .spawn(move || {
            let cfg = config.lock().clone();
            let sessions = list_audio_sessions(&cfg.app_routes, &plan.virtual_map);
            let actions = apps_on_cables(&sessions, &cfg, &plan);
            apply_app_routes(
                &config,
                actions,
                release_endpoint(&plan, &devices).as_deref(),
            );
            let _ = done_tx.send(());
        });
    let _ = done_rx.recv_timeout(RELEASE_TIMEOUT);
}
