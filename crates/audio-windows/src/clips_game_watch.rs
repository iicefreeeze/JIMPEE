//! Which game is open, from its window coming to the front until its process has ended.
//!
//! The window in front is only used to find a game. After that its process decides, so Alt+Tab,
//! minimising and second screens change nothing.

use crate::clips_overlay::{ActiveGameInfo, DetectedGame};
use audio_core::ClipsConfig;
use std::time::{Duration, Instant};

/// A process still running with no window at all for this long counts as quit, so a stuck game
/// cannot keep the replay going forever. Loading screens and restarts of the window are shorter.
const NO_WINDOW_MEANS_QUIT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameProcessState {
    /// Running, with at least one window (a minimised one counts)
    Running,
    /// Running without any window
    NoWindow,
    Exited,
}

/// What the follower needs to know from the system.
pub trait GameProbe: Send {
    /// The game whose window is in front, if it is a game.
    fn foreground_game(&mut self, cfg: &ClipsConfig) -> Option<DetectedGame>;
    fn state(&mut self, pid: u32) -> GameProcessState;
    /// The follower no longer cares about this process.
    fn forget(&mut self, pid: u32);
}

struct FollowedGame {
    pid: u32,
    info: ActiveGameInfo,
    no_window_since: Option<Instant>,
}

/// Remembers the games that are open; the last one in front comes last.
#[derive(Default)]
pub struct GameFollower {
    games: Vec<FollowedGame>,
}

impl GameFollower {
    /// Updates the open games and returns the one last in front.
    pub fn poll(
        &mut self,
        now: Instant,
        probe: &mut dyn GameProbe,
        cfg: &ClipsConfig,
    ) -> Option<ActiveGameInfo> {
        self.games.retain_mut(|game| {
            let open = !cfg.is_not_game(&game.info.exe_name)
                && match probe.state(game.pid) {
                    GameProcessState::Running => {
                        game.no_window_since = None;
                        true
                    }
                    GameProcessState::NoWindow => {
                        let since = *game.no_window_since.get_or_insert(now);
                        now.duration_since(since) < NO_WINDOW_MEANS_QUIT
                    }
                    GameProcessState::Exited => false,
                };
            if !open {
                probe.forget(game.pid);
            }
            open
        });

        if let Some(DetectedGame { pid, info }) = probe
            .foreground_game(cfg)
            .filter(|front| !cfg.is_not_game(&front.info.exe_name))
        {
            self.games.retain(|game| game.pid != pid);
            self.games.push(FollowedGame {
                pid,
                info,
                no_window_since: None,
            });
        }
        self.games.last().map(|game| game.info.clone())
    }

    pub fn clear(&mut self, probe: &mut dyn GameProbe) {
        for game in self.games.drain(..) {
            probe.forget(game.pid);
        }
    }
}

/// The real thing on Windows; finds no game on other systems.
#[derive(Default)]
pub struct SystemGameProbe {
    #[cfg(windows)]
    processes: std::collections::HashMap<u32, win::Process>,
}

#[cfg(windows)]
impl GameProbe for SystemGameProbe {
    fn foreground_game(&mut self, _cfg: &ClipsConfig) -> Option<DetectedGame> {
        let found = crate::clips_overlay::detect_active_game()?;
        self.process(found.pid);
        Some(found)
    }

    fn state(&mut self, pid: u32) -> GameProcessState {
        match self.process(pid) {
            Some(process) if process.is_running() => {
                if win::has_window(pid) {
                    GameProcessState::Running
                } else {
                    GameProcessState::NoWindow
                }
            }
            _ => GameProcessState::Exited,
        }
    }

    fn forget(&mut self, pid: u32) {
        self.processes.remove(&pid);
    }
}

#[cfg(windows)]
impl SystemGameProbe {
    /// The process stays open here for as long as it is followed: Windows cannot give its id to
    /// another program meanwhile.
    fn process(&mut self, pid: u32) -> Option<&win::Process> {
        use std::collections::hash_map::Entry;
        match self.processes.entry(pid) {
            Entry::Occupied(known) => Some(known.into_mut()),
            Entry::Vacant(new) => Some(new.insert(win::Process::open(pid)?)),
        }
    }
}

#[cfg(not(windows))]
impl GameProbe for SystemGameProbe {
    fn foreground_game(&mut self, _cfg: &ClipsConfig) -> Option<DetectedGame> {
        None
    }

    fn state(&mut self, _pid: u32) -> GameProcessState {
        GameProcessState::Exited
    }

    fn forget(&mut self, _pid: u32) {}
}

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HWND, LPARAM, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    pub struct Process(HANDLE);

    // SAFETY: a process handle may be used and closed from any thread.
    unsafe impl Send for Process {}

    impl Process {
        /// Asks for the smallest right there is, which anti-cheat protected games still allow.
        pub fn open(pid: u32) -> Option<Self> {
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                .ok()
                .map(Self)
        }

        pub fn is_running(&self) -> bool {
            let mut code = 0u32;
            unsafe { GetExitCodeProcess(self.0, &mut code) }.is_ok()
                && code == STILL_ACTIVE.0 as u32
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    struct Search {
        pid: u32,
        found: bool,
    }

    unsafe extern "system" fn visit(hwnd: HWND, search: LPARAM) -> BOOL {
        let search = &mut *(search.0 as *mut Search);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == search.pid && IsWindowVisible(hwnd).as_bool() {
            search.found = true;
        }
        BOOL::from(!search.found)
    }

    /// Whether the process shows any window, minimised ones included.
    pub fn has_window(pid: u32) -> bool {
        let mut search = Search { pid, found: false };
        unsafe {
            // An error only means the search ended early
            let _ = EnumWindows(Some(visit), LPARAM(&mut search as *mut Search as isize));
        }
        search.found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clips_screen::MonitorId;
    use std::collections::HashMap;

    /// Windows as the test wants it: what is in front, and how each process is doing.
    #[derive(Default)]
    struct ScriptedProbe {
        front: Option<(u32, &'static str)>,
        monitor: MonitorId,
        states: HashMap<u32, GameProcessState>,
        forgotten: Vec<u32>,
    }

    impl GameProbe for ScriptedProbe {
        fn foreground_game(&mut self, _cfg: &ClipsConfig) -> Option<DetectedGame> {
            let (pid, name) = self.front?;
            Some(DetectedGame {
                pid,
                info: ActiveGameInfo {
                    exe_name: format!("{name}.exe"),
                    display_name: name.to_string(),
                    safe_prefix: name.to_string(),
                    is_fullscreen: true,
                    monitor: self.monitor,
                },
            })
        }

        fn state(&mut self, pid: u32) -> GameProcessState {
            self.states
                .get(&pid)
                .copied()
                .unwrap_or(GameProcessState::Running)
        }

        fn forget(&mut self, pid: u32) {
            self.forgotten.push(pid);
        }
    }

    struct Scene {
        follower: GameFollower,
        probe: ScriptedProbe,
        cfg: ClipsConfig,
        start: Instant,
    }

    impl Scene {
        fn new() -> Self {
            Self {
                follower: GameFollower::default(),
                probe: ScriptedProbe::default(),
                cfg: ClipsConfig::default(),
                start: Instant::now(),
            }
        }

        fn poll_at(&mut self, sec: u64) -> Option<String> {
            self.follower
                .poll(
                    self.start + Duration::from_secs(sec),
                    &mut self.probe,
                    &self.cfg,
                )
                .map(|g| g.display_name)
        }
    }

    fn named(name: &str) -> Option<String> {
        Some(name.to_string())
    }

    #[test]
    fn game_stays_followed_while_another_window_is_in_front() {
        let mut s = Scene::new();
        assert_eq!(s.poll_at(0), None);
        s.probe.front = Some((10, "Valorant"));
        assert_eq!(s.poll_at(1), named("Valorant"));
        s.probe.front = None;
        for sec in 2..600 {
            assert_eq!(s.poll_at(sec), named("Valorant"), "after {sec} s");
        }
    }

    #[test]
    fn game_is_dropped_as_soon_as_its_process_ends() {
        let mut s = Scene::new();
        s.probe.front = Some((10, "Valorant"));
        s.poll_at(0);
        s.probe.front = None;
        s.probe.states.insert(10, GameProcessState::Exited);
        assert_eq!(s.poll_at(1), None);
        assert_eq!(s.probe.forgotten, vec![10]);
    }

    #[test]
    fn game_without_any_window_is_dropped_after_15_seconds() {
        let mut s = Scene::new();
        s.probe.front = Some((10, "Valorant"));
        s.poll_at(0);
        s.probe.front = None;
        s.probe.states.insert(10, GameProcessState::NoWindow);
        assert_eq!(s.poll_at(1), named("Valorant"));
        assert_eq!(s.poll_at(15), named("Valorant"));

        // A window between two loading screens starts the count again
        s.probe.states.insert(10, GameProcessState::Running);
        assert_eq!(s.poll_at(15), named("Valorant"));
        s.probe.states.insert(10, GameProcessState::NoWindow);
        assert_eq!(s.poll_at(20), named("Valorant"));
        assert_eq!(s.poll_at(34), named("Valorant"));
        assert_eq!(s.poll_at(35), None);
        assert_eq!(s.probe.forgotten, vec![10]);
    }

    #[test]
    fn two_games_use_the_last_one_in_front_until_both_close() {
        let mut s = Scene::new();
        s.probe.front = Some((10, "Valorant"));
        s.poll_at(0);
        s.probe.front = Some((20, "Minecraft"));
        assert_eq!(s.poll_at(1), named("Minecraft"));
        s.probe.front = Some((10, "Valorant"));
        assert_eq!(s.poll_at(2), named("Valorant"));
        s.probe.front = None;
        assert_eq!(s.poll_at(3), named("Valorant"));
        s.probe.states.insert(10, GameProcessState::Exited);
        assert_eq!(s.poll_at(4), named("Minecraft"));
        s.probe.states.insert(20, GameProcessState::Exited);
        assert_eq!(s.poll_at(5), None);
    }

    #[test]
    fn game_moving_to_another_screen_is_noticed() {
        let mut s = Scene::new();
        let monitor = |s: &mut Scene, sec| {
            let now = s.start + Duration::from_secs(sec);
            let game = s.follower.poll(now, &mut s.probe, &s.cfg);
            game.map(|g| g.monitor)
        };
        s.probe.front = Some((10, "Valorant"));
        s.probe.monitor = 1;
        assert_eq!(monitor(&mut s, 0), Some(1));
        s.probe.monitor = 2;
        assert_eq!(monitor(&mut s, 1), Some(2));
        // What is used on another screen meanwhile changes nothing
        s.probe.front = None;
        s.probe.monitor = 1;
        assert_eq!(monitor(&mut s, 2), Some(2));
    }

    #[test]
    fn launcher_closing_hands_over_to_the_real_game() {
        let mut s = Scene::new();
        s.probe.front = Some((10, "Launcher"));
        s.poll_at(0);
        s.probe.states.insert(10, GameProcessState::Exited);
        s.probe.front = None;
        assert_eq!(s.poll_at(1), None);
        s.probe.front = Some((11, "Valorant"));
        assert_eq!(s.poll_at(2), named("Valorant"));
    }

    #[test]
    fn not_a_game_is_ignored_and_dropped_at_once() {
        let mut s = Scene::new();
        s.probe.front = Some((10, "Player"));
        assert_eq!(s.poll_at(0), named("Player"));
        s.cfg.mark_not_game("player.exe");
        assert_eq!(s.poll_at(1), None);
        assert_eq!(s.probe.forgotten, vec![10]);
        s.cfg.not_games.clear();
        assert_eq!(s.poll_at(2), named("Player"));
    }

    #[test]
    fn clearing_forgets_every_game() {
        let mut s = Scene::new();
        s.probe.front = Some((10, "Valorant"));
        s.poll_at(0);
        s.follower.clear(&mut s.probe);
        s.probe.front = None;
        assert_eq!(s.poll_at(1), None);
        assert_eq!(s.probe.forgotten, vec![10]);
    }

    #[cfg(windows)]
    #[test]
    fn windows_tells_whether_a_program_has_a_window_and_when_it_ends() {
        use std::os::windows::process::CommandExt;
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, ShowWindow, SW_MINIMIZE, WINDOW_EX_STYLE,
            WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };

        let mut probe = SystemGameProbe::default();

        // This test program, with a window of its own
        let me = std::process::id();
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("JIMPEE test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                0,
                0,
                200,
                100,
                None,
                None,
                None,
                None,
            )
        }
        .expect("test window");
        assert_eq!(probe.state(me), GameProcessState::Running);
        unsafe {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        assert_eq!(probe.state(me), GameProcessState::Running);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("cmd starts");
        assert_eq!(probe.state(child.id()), GameProcessState::NoWindow);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(probe.state(child.id()), GameProcessState::Exited);
        probe.forget(child.id());
    }
}
