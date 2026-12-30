//! Active game detection and non-intrusive Win32 layered save toast overlay for Clips.
//!
//! - [`detect_active_game`] inspects the foreground Win32 window, resolves its process image path
//!   via `QueryFullProcessImageNameW` (with `PROCESS_QUERY_LIMITED_INFORMATION` and dynamic buffer
//!   growth), checks whether it hides its whole monitor, and classifies it through a pure,
//!   zero-false-positive game classifier ([`classify_game_candidate`]).
//! - [`show_clip_toast`] spawns a coalesced background thread that displays a borderless,
//!   click-through, never-focus-stealing layered Win32 pill toast (`WS_EX_LAYERED |
//!   WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`) with smooth alpha
//!   fade-in, hold, and fade-out animations.

use crate::clips_screen::MonitorId;
use std::collections::HashSet;
use std::sync::OnceLock;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveGameInfo {
    pub exe_name: String,
    pub display_name: String,
    pub safe_prefix: String,
    pub is_fullscreen: bool,
    /// The screen its window was on when it was last in front
    pub monitor: MonitorId,
}

/// A game found in front, with the process that owns its window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedGame {
    pub pid: u32,
    pub info: ActiveGameInfo,
}

/// Toast animation timing constants (milliseconds) and peak opacity.
const TOAST_FADE_IN_MS: u64 = 180;
const TOAST_HOLD_MS: u64 = 2_600;
const TOAST_FADE_OUT_MS: u64 = 320;
const TOAST_PEAK_ALPHA: u8 = 238;

/// Maximum length of a sanitized clip filename prefix.
const MAX_SAFE_PREFIX_LEN: usize = 32;

/// Non-game desktop, shell, browser, chat, IDE, streaming, launcher, media, and utility binaries
/// that must never be classified as active games even when running fullscreen.
const IGNORED_EXES: &[&str] = &[
    // Windows shell, desktop, and system UI
    "explorer.exe",
    "dwm.exe",
    "searchhost.exe",
    "searchapp.exe",
    "searchui.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "lockapp.exe",
    "logonui.exe",
    "applicationframehost.exe",
    "textinputhost.exe",
    "systemsettings.exe",
    "control.exe",
    "mmc.exe",
    "taskmgr.exe",
    "perfmon.exe",
    "resmon.exe",
    "regedit.exe",
    "msconfig.exe",
    "msiexec.exe",
    "rundll32.exe",
    "dllhost.exe",
    "svchost.exe",
    "csrss.exe",
    "winlogon.exe",
    "conhost.exe",
    "sihost.exe",
    "ctfmon.exe",
    "smartscreen.exe",
    "consent.exe",
    "snippingtool.exe",
    "screenclippinghost.exe",
    "pickerhost.exe",
    "credentialuibroker.exe",
    "widgets.exe",
    "widgetservice.exe",
    "phoneexperiencehost.exe",
    "gamebar.exe",
    "gamebarftserver.exe",
    "gamebarpresencewriter.exe",
    // JIMPEE, audio mixers, and streaming/capture tools
    "jimpee.exe",
    "jimpee-app.exe",
    "obs64.exe",
    "obs32.exe",
    "obs.exe",
    "streamlabs obs.exe",
    "streamlabs desktop.exe",
    "xsplit.core.exe",
    "voicemeeter.exe",
    "voicemeeterpro.exe",
    "voicemeeter8.exe",
    "voicemeeter8x64.exe",
    "sonar.exe",
    "steelseriesgg.exe",
    "steelseriesggclient.exe",
    "audacity.exe",
    "nvidia broadcast.exe",
    "nvidia share.exe",
    "nvcontainer.exe",
    "geforce experience.exe",
    "nvidia app.exe",
    "radeonsoftware.exe",
    // Chat & communication
    "discord.exe",
    "discordptb.exe",
    "discordcanary.exe",
    "vesktop.exe",
    "teams.exe",
    "ms-teams.exe",
    "slack.exe",
    "zoom.exe",
    "skype.exe",
    "telegram.exe",
    "whatsapp.exe",
    "signal.exe",
    "ts3client_win64.exe",
    "teamspeak.exe",
    "guilded.exe",
    // Web browsers
    "chrome.exe",
    "msedge.exe",
    "msedgewebview2.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "opera_gx.exe",
    "vivaldi.exe",
    "arc.exe",
    "waterfox.exe",
    "librewolf.exe",
    "floorp.exe",
    "zen.exe",
    "iexplore.exe",
    // IDEs, editors, terminals, and developer tools
    "code.exe",
    "code - insiders.exe",
    "cursor.exe",
    "windsurf.exe",
    "devenv.exe",
    "rider64.exe",
    "idea64.exe",
    "clion64.exe",
    "pycharm64.exe",
    "webstorm64.exe",
    "goland64.exe",
    "rustrover64.exe",
    "sublime_text.exe",
    "notepad.exe",
    "notepad++.exe",
    "wordpad.exe",
    "powershell.exe",
    "pwsh.exe",
    "cmd.exe",
    "windowsterminal.exe",
    "wt.exe",
    "alacritty.exe",
    "wezterm-gui.exe",
    "mintty.exe",
    "git-bash.exe",
    "postman.exe",
    "insomnia.exe",
    "docker desktop.exe",
    "githubdesktop.exe",
    "fork.exe",
    "python.exe",
    "pythonw.exe",
    "node.exe",
    "electron.exe",
    // Game launchers, storefronts, overlays, and companion apps
    "steam.exe",
    "steamwebhelper.exe",
    "steamservice.exe",
    "gameoverlayui.exe",
    "epicgameslauncher.exe",
    "epicwebhelper.exe",
    "riotclientux.exe",
    "riotclientservices.exe",
    "riotclientcrashhandler.exe",
    "leagueclient.exe",
    "leagueclientux.exe",
    "leagueclientuxrender.exe",
    "battle.net.exe",
    "agent.exe",
    "blizzarderror.exe",
    "eadesktop.exe",
    "eabackgroundservice.exe",
    "origin.exe",
    "upc.exe",
    "ubisoftconnect.exe",
    "uplaywebcore.exe",
    "galaxyclient.exe",
    "playnite.desktopapp.exe",
    "playnite.fullscreenapp.exe",
    "xboxpcapp.exe",
    "xboxapp.exe",
    "curseforge.exe",
    "overwolf.exe",
    "overwolfbrowser.exe",
    "medal.exe",
    "medalencoder.exe",
    "outplayed.exe",
    "blitz.exe",
    "porofessor.exe",
    "modrinth app.exe",
    "prismlauncher.exe",
    "multimc.exe",
    "atlauncher.exe",
    "minecraftlauncher.exe",
    // Media players, creative apps, office, and remote/VM utilities
    "vlc.exe",
    "mpv.exe",
    "mpc-hc64.exe",
    "mpc-be64.exe",
    "potplayermini64.exe",
    "wmplayer.exe",
    "video.ui.exe",
    "music.ui.exe",
    "spotify.exe",
    "applemusic.exe",
    "itunes.exe",
    "tidal.exe",
    "foobar2000.exe",
    "winamp.exe",
    "photos.exe",
    "photosapp.exe",
    "photoshop.exe",
    "premiere pro.exe",
    "afterfx.exe",
    "davinci resolve.exe",
    "resolve.exe",
    "blender.exe",
    "gimp-2.10.exe",
    "figma.exe",
    "winword.exe",
    "excel.exe",
    "powerpnt.exe",
    "onenote.exe",
    "outlook.exe",
    "olk.exe",
    "thunderbird.exe",
    "acrobat.exe",
    "acrord32.exe",
    "foxitpdfreader.exe",
    "notion.exe",
    "obsidian.exe",
    "everything.exe",
    "7zfm.exe",
    "winrar.exe",
    "putty.exe",
    "filezilla.exe",
    "anydesk.exe",
    "teamviewer.exe",
    "parsec.exe",
    "mstsc.exe",
    "virtualboxvm.exe",
    "vmware.exe",
    // Crash handlers, redistributables, anti-cheat setups, and uninstallers
    "crashreportclient.exe",
    "unitycrashhandler64.exe",
    "unitycrashhandler32.exe",
    "ue4prereqsetup_x64.exe",
    "ueprereqsetup_x64.exe",
    "unins000.exe",
    "uninstall.exe",
    "setup.exe",
    "installer.exe",
    "vc_redist.x64.exe",
    "vc_redist.x86.exe",
    "dxsetup.exe",
    "easyanticheat_eos_setup.exe",
    "easyanticheat_setup.exe",
    "beservice.exe",
    "battleye.exe",
];

fn ignored_exes_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| IGNORED_EXES.iter().copied().collect())
}

fn is_ignored_exe(exe_lower: &str) -> bool {
    if ignored_exes_set().contains(exe_lower) {
        return true;
    }
    let stem = exe_lower.strip_suffix(".exe").unwrap_or(exe_lower);
    stem.contains("crashhandler")
        || stem.contains("crashreport")
        || stem.contains("webhelper")
        || stem.starts_with("unins")
        || stem.ends_with("installer")
        || stem.ends_with("updater")
}

/// Curated lookup of 70+ popular PC games by lowercase executable name -> clean display title.
fn lookup_known_game(exe_lower: &str, exe_path: &str, window_title: &str) -> Option<&'static str> {
    let exact = match exe_lower {
        "valorant-win64-shipping.exe" | "valorant.exe" => Some("Valorant"),
        "cs2.exe" => Some("CS2"),
        "csgo.exe" => Some("CSGO"),
        "fortniteclient-win64-shipping.exe"
        | "fortniteclient-win64-shipping_eac.exe"
        | "fortniteclient-win64-shipping_be.exe"
        | "fortniteclient-win64-shipping_eac_eos.exe" => Some("Fortnite"),
        "r5apex.exe" | "r5apex_dx12.exe" => Some("Apex Legends"),
        "league of legends.exe" => Some("League of Legends"),
        "overwatch.exe" => Some("Overwatch 2"),
        "cod.exe"
        | "modernwarfare.exe"
        | "blackopscoldwar.exe"
        | "bo6.exe"
        | "iw8ship.exe"
        | "sp22-cod.exe"
        | "mp22-cod.exe" => Some("Call of Duty"),
        "gtav.exe" | "gta5.exe" | "gta5_enhanced.exe" => Some("GTA V"),
        "rocketleague.exe" => Some("Rocket League"),
        "rainbowsix.exe"
        | "rainbowsix_vulkan.exe"
        | "rainbowsix_dx11.exe"
        | "rainbowsix_be.exe" => Some("Rainbow Six Siege"),
        "eldenring.exe" => Some("Elden Ring"),
        "cyberpunk2077.exe" => Some("Cyberpunk 2077"),
        "minecraft.windows.exe" => Some("Minecraft"),
        "escapefromtarkov.exe" | "escapefromtarkov_be.exe" => Some("Escape from Tarkov"),
        "tarkovarena.exe" => Some("Escape from Tarkov Arena"),
        "rustclient.exe" => Some("Rust"),
        "destiny2.exe" => Some("Destiny 2"),
        "deadbydaylight-win64-shipping.exe" | "deadbydaylight-egc-shipping.exe" => {
            Some("Dead by Daylight")
        }
        "marvel-win64-shipping.exe" => Some("Marvel Rivals"),
        "helldivers2.exe" => Some("Helldivers 2"),
        "dota2.exe" => Some("Dota 2"),
        "tslgame.exe" | "pubg.exe" => Some("PUBG"),
        "bf2042.exe" => Some("Battlefield 2042"),
        "bfv.exe" => Some("Battlefield V"),
        "bf1.exe" => Some("Battlefield 1"),
        "bf4.exe" => Some("Battlefield 4"),
        "fc24.exe" | "fc25.exe" | "fc26.exe" => Some("EA FC"),
        "fifa23.exe" => Some("FIFA 23"),
        "wow.exe" | "wowclassic.exe" | "wow-64.exe" | "wowb.exe" => Some("World of Warcraft"),
        "genshinimpact.exe" | "yuanshen.exe" => Some("Genshin Impact"),
        "starrail.exe" => Some("Honkai Star Rail"),
        "zenlesszonezero.exe" => Some("Zenless Zone Zero"),
        "palworld-win64-shipping.exe" => Some("Palworld"),
        "phasmophobia.exe" => Some("Phasmophobia"),
        "lethal company.exe" => Some("Lethal Company"),
        "bg3.exe" | "bg3_dx11.exe" => Some("Baldur's Gate 3"),
        "witcher3.exe" => Some("The Witcher 3"),
        "rdr2.exe" => Some("Red Dead Redemption 2"),
        "tf_win64.exe" | "tf.exe" => Some("Team Fortress 2"),
        "gmod.exe" => Some("Garry's Mod"),
        "deadlock.exe" | "project8.exe" => Some("Deadlock"),
        "discovery.exe" | "finals-win64-shipping.exe" => Some("The Finals"),
        "warframe.x64.exe" | "warframe.exe" => Some("Warframe"),
        "diablo iv.exe" => Some("Diablo IV"),
        "hearthstone.exe" => Some("Hearthstone"),
        "starcraft ii.exe" | "sc2_x64.exe" => Some("StarCraft II"),
        "halo_infinite.exe" | "haloinfinite.exe" => Some("Halo Infinite"),
        "dayz_x64.exe" | "dayz_be.exe" => Some("DayZ"),
        "arma3_x64.exe" | "arma3.exe" => Some("Arma 3"),
        "squadgame.exe" => Some("Squad"),
        "huntgame.exe" => Some("Hunt Showdown"),
        "seaofthieves.exe" | "sotgame.exe" => Some("Sea of Thieves"),
        "forzahorizon5.exe" => Some("Forza Horizon 5"),
        "f1_24.exe" | "f1_23.exe" => Some("F1"),
        "iracingsim64dx11.exe" => Some("iRacing"),
        "ac2-win64-shipping.exe" => Some("Assetto Corsa Competizione"),
        "acs.exe" => Some("Assetto Corsa"),
        "eurotrucks2.exe" => Some("Euro Truck Simulator 2"),
        "amtrucks.exe" => Some("American Truck Simulator"),
        "terraria.exe" => Some("Terraria"),
        "stardew valley.exe" => Some("Stardew Valley"),
        "hollow_knight.exe" => Some("Hollow Knight"),
        "hades.exe" => Some("Hades"),
        "hades2.exe" => Some("Hades II"),
        "celeste.exe" => Some("Celeste"),
        "factorio.exe" => Some("Factorio"),
        "factorygame-win64-shipping.exe" | "factorygamesteam-win64-shipping.exe" => {
            Some("Satisfactory")
        }
        "valheim.exe" => Some("Valheim"),
        "subnautica.exe" => Some("Subnautica"),
        "among us.exe" => Some("Among Us"),
        "robloxplayerbeta.exe" => Some("Roblox"),
        "osu!.exe" => Some("osu!"),
        "geometrydash.exe" => Some("Geometry Dash"),
        "content warning.exe" => Some("Content Warning"),
        "repo.exe" => Some("REPO"),
        "smite.exe" | "smite2-win64-shipping.exe" => Some("Smite"),
        "b1-win64-shipping.exe" => Some("Black Myth Wukong"),
        "monsterhunterworld.exe" => Some("Monster Hunter World"),
        "monsterhunterwilds.exe" => Some("Monster Hunter Wilds"),
        "streetfighter6.exe" => Some("Street Fighter 6"),
        "polaris-win64-shipping.exe" => Some("Tekken 8"),
        "darktide.exe" => Some("Warhammer 40K Darktide"),
        "warhammer 40000 space marine 2 - retail.exe" => Some("Space Marine 2"),
        "ffxiv_dx11.exe" => Some("Final Fantasy XIV"),
        "lostark.exe" => Some("Lost Ark"),
        "newworld.exe" => Some("New World"),
        "bdo.exe" | "blackdesert64.exe" => Some("Black Desert"),
        "deltaforceclient-win64-shipping.exe" => Some("Delta Force"),
        "arenabreakoutinfinite.exe" => Some("Arena Breakout Infinite"),
        "grayzonewarfare-win64-shipping.exe" => Some("Gray Zone Warfare"),
        "arkascended.exe" | "shootergame.exe" => Some("ARK"),
        "payday3client-win64-shipping.exe" => Some("Payday 3"),
        "payday2_win32_release.exe" => Some("Payday 2"),
        "left4dead2.exe" => Some("Left 4 Dead 2"),
        "portal2.exe" => Some("Portal 2"),
        "skyrimse.exe" | "tesv.exe" => Some("Skyrim"),
        "fallout4.exe" => Some("Fallout 4"),
        "starfield.exe" => Some("Starfield"),
        "doomx64.exe" | "doometernalx64vk.exe" => Some("DOOM"),
        _ => None,
    };
    if exact.is_some() {
        return exact;
    }

    // Dynamic prefix/variant patterns
    if exe_lower.starts_with("pathofexile") && exe_lower.ends_with(".exe") {
        return Some("Path of Exile");
    }
    if exe_lower.starts_with("worldofwarcraft") && exe_lower.ends_with(".exe") {
        return Some("World of Warcraft");
    }
    if exe_lower.starts_with("fivem") && exe_lower.contains("gtaprocess") {
        return Some("FiveM");
    }
    if exe_lower == "client-win64-shipping.exe"
        && (exe_path.to_ascii_lowercase().contains("wuthering waves")
            || window_title
                .to_ascii_lowercase()
                .contains("wuthering waves"))
    {
        return Some("Wuthering Waves");
    }

    None
}

/// Splits a Windows or POSIX path into non-empty path segments.
fn split_path_segments(path: &str) -> Vec<&str> {
    path.split(['\\', '/']).filter(|s| !s.is_empty()).collect()
}

/// Extracts the executable filename from a full or relative path.
fn extract_exe_name(exe_path: &str) -> Option<&str> {
    let name = exe_path
        .rsplit(['\\', '/'])
        .next()
        .map(str::trim)
        .unwrap_or("");
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Extracts a clean game display name when the executable lives inside a recognized PC game
/// library folder (`steamapps\common`, `Epic Games`, `Riot Games`, `Ubisoft Game Launcher\games`,
/// `XboxGames`, `EA Games`, `GOG Galaxy\Games`, `Origin Games`).
fn extract_game_from_library_path(exe_path: &str) -> Option<String> {
    let segs = split_path_segments(exe_path);
    if segs.len() < 3 {
        return None;
    }
    let lower: Vec<String> = segs.iter().map(|s| s.to_lowercase()).collect();

    // Two-segment library roots: [root_a, root_b, <GameFolder>, ..., <exe>]
    const TWO_SEG_ROOTS: &[(&str, &str)] = &[
        ("steamapps", "common"),
        ("ubisoft game launcher", "games"),
        ("gog galaxy", "games"),
    ];
    for (a, b) in TWO_SEG_ROOTS {
        for i in 0..lower.len().saturating_sub(3) {
            if lower[i] == *a && lower[i + 1] == *b {
                let candidate = segs[i + 2].trim();
                if let Some(clean) = validate_library_folder_name(candidate) {
                    return Some(clean);
                }
            }
        }
    }

    // One-segment library roots: [root, <GameFolder>, ..., <exe>]
    const ONE_SEG_ROOTS: &[&str] = &[
        "epic games",
        "riot games",
        "xboxgames",
        "ea games",
        "origin games",
    ];
    for root in ONE_SEG_ROOTS {
        for i in 0..lower.len().saturating_sub(2) {
            if lower[i] == *root {
                let candidate = segs[i + 1].trim();
                if let Some(clean) = validate_library_folder_name(candidate) {
                    return Some(clean);
                }
            }
        }
    }

    None
}

fn validate_library_folder_name(folder: &str) -> Option<String> {
    if folder.is_empty() {
        return None;
    }
    let lower = folder.to_lowercase();
    const IGNORED_FOLDERS: &[&str] = &[
        "launcher",
        "directxredist",
        "steamworks shared",
        "steam controller configs",
        "riot client",
        "epic online services",
        "common redistributables",
        "_commonredist",
    ];
    if IGNORED_FOLDERS.contains(&lower.as_str()) {
        return None;
    }
    // Reject if the "folder" is actually the executable itself
    if lower.ends_with(".exe") {
        return None;
    }
    Some(folder.to_string())
}

/// Returns `true` if `exe_path` resides inside system directories that should never trigger the
/// unknown-fullscreen-game fallback (`\Windows\`, `\Program Files\Common Files\`, etc.).
fn is_ignored_system_path(exe_path: &str) -> bool {
    let segs: Vec<String> = split_path_segments(exe_path)
        .into_iter()
        .map(|s| s.to_lowercase())
        .collect();
    if segs.len() < 2 {
        return false;
    }
    // Strip drive prefix like "c:" if present
    let start = if segs[0].ends_with(':') { 1 } else { 0 };
    let rest = &segs[start..];
    if rest.is_empty() {
        return false;
    }
    if rest[0] == "windows" {
        return true;
    }
    if rest.len() >= 2
        && (rest[0] == "program files" || rest[0] == "program files (x86)")
        && rest[1] == "common files"
    {
        return true;
    }
    if rest.len() >= 2 && rest[0] == "programdata" && rest[1] == "microsoft" {
        return true;
    }
    false
}

/// Cleans common Unreal/DirectX/architecture suffixes from an executable filename stem
/// (e.g. `MyIndieGame-Win64-Shipping.exe` -> `MyIndieGame`, `Star_Racer_dx12_x64.exe` -> `Star Racer`).
fn clean_exe_stem(exe_name: &str) -> String {
    let mut s = exe_name
        .strip_suffix(".exe")
        .or_else(|| exe_name.strip_suffix(".EXE"))
        .unwrap_or(exe_name)
        .trim()
        .to_string();

    const SUFFIXES: &[&str] = &[
        "-win64-shipping",
        "_win64_shipping",
        "-win32-shipping",
        "_win32_shipping",
        "-wingdk-shipping",
        "_wingdk_shipping",
        "-egs-shipping",
        "-steam-shipping",
        "-shipping",
        "_shipping",
        "_dx12",
        "-dx12",
        "_dx11",
        "-dx11",
        "_vulkan",
        "-vulkan",
        "_vk",
        "-vk",
        "_x64",
        "-x64",
        "_win64",
        "-win64",
        "_x86",
        "-x86",
        "_win32",
        "-win32",
        "_64",
        "-64",
        "_retail",
        "-retail",
        "_be",
        "_eac",
        "_eos",
    ];

    loop {
        let lower = s.to_ascii_lowercase();
        let mut matched = false;
        for suffix in SUFFIXES {
            if lower.ends_with(suffix) && s.len() > suffix.len() {
                s.truncate(s.len() - suffix.len());
                s = s.trim_end_matches([' ', '-', '_']).to_string();
                matched = true;
                break;
            }
        }
        if !matched {
            break;
        }
    }

    // Replace underscores with spaces for cleaner display when no spaces are present
    if !s.contains(' ') && s.contains('_') {
        s = s.replace('_', " ");
    }

    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_generic_exe_stem(cleaned: &str) -> bool {
    if cleaned.is_empty() {
        return true;
    }
    matches!(
        cleaned.to_ascii_lowercase().as_str(),
        "game"
            | "client"
            | "main"
            | "app"
            | "start"
            | "play"
            | "bin"
            | "engine"
            | "shipping"
            | "ue4game"
            | "ue5game"
            | "unrealgame"
    )
}

fn clean_window_title_fallback(window_title: &str) -> Option<String> {
    let trimmed = window_title.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(".exe") || lower.contains("-win64-shipping") {
        return None;
    }
    Some(trimmed.to_string())
}

/// Returns `true` if `upper` matches a Windows/DOS reserved device filename.
fn is_dos_reserved_name(upper: &str) -> bool {
    matches!(
        upper,
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Sanitizes a game display name into a safe clip filename prefix:
/// - Contains only ASCII `[A-Za-z0-9_-]`
/// - At most 32 characters
/// - Never empty and never a Windows/DOS reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`LPT9`)
pub fn sanitize_clip_prefix(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(MAX_SAFE_PREFIX_LEN));
    let mut last_sep = false;

    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_sep = false;
        } else if ch == '\'' || ch == '\u{2019}' {
            // Elide apostrophes ("Baldur's Gate 3" -> "Baldurs_Gate_3")
            continue;
        } else if ch == '-' {
            if !out.is_empty() && !last_sep {
                out.push('-');
                last_sep = true;
            }
        } else if !out.is_empty() && !last_sep {
            out.push('_');
            last_sep = true;
        }
    }

    let mut trimmed = out.trim_matches(['_', '-']).to_string();
    if trimmed.len() > MAX_SAFE_PREFIX_LEN {
        trimmed.truncate(MAX_SAFE_PREFIX_LEN);
        trimmed = trimmed.trim_end_matches(['_', '-']).to_string();
    }

    if trimmed.is_empty() {
        return "Game".to_string();
    }

    if is_dos_reserved_name(&trimmed.to_ascii_uppercase()) {
        trimmed.push_str("_Game");
    }

    trimmed
}

/// Pure, zero-false-positive game classifier used by [`detect_active_game`] and unit tests.
///
/// Classification priority:
/// 1. Special handling for `javaw.exe`/`java.exe` (only matches `"Minecraft"` when the window title
///    mentions Minecraft; ignored otherwise).
/// 2. Explicit non-game blocklist (desktop shell, browsers, chat, IDEs, launchers, media, JIMPEE).
/// 3. Curated dictionary of 70+ popular PC games.
/// 4. Standard PC game library path extraction (`steamapps\common`, `Epic Games`, `Riot Games`,
///    `Ubisoft Game Launcher\games`, `XboxGames`, `EA Games`, `GOG Galaxy\Games`).
/// 5. Fullscreen fallback for unknown games outside `\Windows\` and `\Program Files\Common Files\`,
///    stripping Unreal/DirectX/arch suffixes like `-Win64-Shipping`, `_dx12`, `_x64`.
pub fn classify_game_candidate(
    exe_path: &str,
    window_title: &str,
    is_fullscreen: bool,
) -> Option<ActiveGameInfo> {
    let exe_name = extract_exe_name(exe_path)?;
    let exe_lower = exe_name.to_ascii_lowercase();

    // Special case: Java runtime is only classified as Minecraft when window title confirms it
    if exe_lower == "javaw.exe" || exe_lower == "java.exe" {
        if window_title.to_ascii_lowercase().contains("minecraft") {
            let display_name = "Minecraft".to_string();
            return Some(ActiveGameInfo {
                exe_name: exe_name.to_string(),
                safe_prefix: sanitize_clip_prefix(&display_name),
                display_name,
                is_fullscreen,
                monitor: 0,
            });
        }
        return None;
    }

    // Explicitly block non-game desktop, browser, productivity, launcher, and media binaries
    if is_ignored_exe(&exe_lower) {
        return None;
    }

    // 1. Curated known PC games dictionary
    if let Some(known) = lookup_known_game(&exe_lower, exe_path, window_title) {
        let display_name = known.to_string();
        return Some(ActiveGameInfo {
            exe_name: exe_name.to_string(),
            safe_prefix: sanitize_clip_prefix(&display_name),
            display_name,
            is_fullscreen,
            monitor: 0,
        });
    }

    // 2. Game library path extraction (Steam, Epic, Riot, Ubisoft, Xbox, EA, GOG)
    if let Some(lib_name) = extract_game_from_library_path(exe_path) {
        return Some(ActiveGameInfo {
            exe_name: exe_name.to_string(),
            safe_prefix: sanitize_clip_prefix(&lib_name),
            display_name: lib_name,
            is_fullscreen,
            monitor: 0,
        });
    }

    // 3. Unknown fullscreen game outside Windows/Common Files system directories
    if is_fullscreen && !is_ignored_system_path(exe_path) {
        let cleaned_stem = clean_exe_stem(exe_name);
        let display_name = if !is_generic_exe_stem(&cleaned_stem) {
            cleaned_stem
        } else {
            clean_window_title_fallback(window_title)?
        };
        if display_name.is_empty() {
            return None;
        }
        return Some(ActiveGameInfo {
            exe_name: exe_name.to_string(),
            safe_prefix: sanitize_clip_prefix(&display_name),
            display_name,
            is_fullscreen: true,
            monitor: 0,
        });
    }

    None
}

/// Convenience alias for [`classify_game_candidate`].
pub fn classify_game_from_exe_path(
    exe_path: &str,
    window_title: &str,
    is_fullscreen: bool,
) -> Option<ActiveGameInfo> {
    classify_game_candidate(exe_path, window_title, is_fullscreen)
}

/// How far a fullscreen window's edges may sit inside its monitor, in pixels.
const FULLSCREEN_EDGE_TOLERANCE: i32 = 8;

/// Returns `true` when a window `(left, top, right, bottom)` hides its whole monitor, taskbar
/// included. A maximised window that kept its title bar is an ordinary app, even when the taskbar
/// hides itself.
pub fn covers_whole_monitor(
    win: (i32, i32, i32, i32),
    monitor: (i32, i32, i32, i32),
    maximized_with_frame: bool,
) -> bool {
    let tol = FULLSCREEN_EDGE_TOLERANCE;
    !maximized_with_frame
        && monitor.2 > monitor.0
        && monitor.3 > monitor.1
        && win.0 <= monitor.0 + tol
        && win.1 <= monitor.1 + tol
        && win.2 >= monitor.2 - tol
        && win.3 >= monitor.3 - tol
}

/// Computes the toast overlay opacity (`0..=238`) at `elapsed_ms`, or `None` once the
/// fade-in (180 ms) + hold (2600 ms) + fade-out (320 ms) timeline has completed.
pub fn compute_toast_alpha(elapsed_ms: u64) -> Option<u8> {
    let hold_end = TOAST_FADE_IN_MS + TOAST_HOLD_MS;
    let total_ms = hold_end + TOAST_FADE_OUT_MS;

    if elapsed_ms < TOAST_FADE_IN_MS {
        let a = (elapsed_ms * TOAST_PEAK_ALPHA as u64) / TOAST_FADE_IN_MS;
        Some(a.min(TOAST_PEAK_ALPHA as u64) as u8)
    } else if elapsed_ms < hold_end {
        Some(TOAST_PEAK_ALPHA)
    } else if elapsed_ms < total_ms {
        let remaining = total_ms - elapsed_ms;
        let a = (remaining * TOAST_PEAK_ALPHA as u64) / TOAST_FADE_OUT_MS;
        Some(a.min(TOAST_PEAK_ALPHA as u64) as u8)
    } else {
        None
    }
}

/// Detects the currently focused foreground game window, if any.
pub fn detect_active_game() -> Option<DetectedGame> {
    #[cfg(windows)]
    {
        win::detect_active_game_impl()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Displays a non-intrusive on-screen toast overlay on the screen in use.
pub fn show_clip_toast(title: &str, subtitle: &str) {
    #[cfg(windows)]
    {
        win::show_clip_toast_impl(title, subtitle);
    }
    #[cfg(not(windows))]
    {
        let _ = (title, subtitle);
    }
}

#[cfg(windows)]
mod win {
    use super::{classify_game_candidate, compute_toast_alpha, covers_whole_monitor, DetectedGame};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, COLORREF, ERROR_CLASS_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, HANDLE,
        HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteObject,
        DrawTextW, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromPoint, MonitorFromWindow,
        RoundRect, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
        DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_BOLD, FW_NORMAL, HGDIOBJ, MONITORINFO,
        MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
        PS_SOLID, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
        GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsZoomed, PeekMessageW, PostMessageW,
        RegisterClassExW, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow,
        TranslateMessage, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, GWL_STYLE, HTTRANSPARENT,
        HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, MSG, PM_REMOVE, SWP_NOACTIVATE, SWP_SHOWWINDOW,
        SW_SHOWNOACTIVATE, WM_APP, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT,
        WNDCLASSEXW, WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
    };

    const TOAST_CLASS_NAME: &str = "JIMPEE_ClipOverlayToast_v1";
    const WM_APP_DISMISS: u32 = WM_APP + 1;

    /// Monotonic sequence counter so rapid double-saves coalesce cleanly without stacking toasts.
    static TOAST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    /// Active toast HWND (if any) so a superseding toast can wake and dismiss it immediately.
    static ACTIVE_TOAST_HWND: AtomicIsize = AtomicIsize::new(0);
    static TOAST_CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();

    const fn colorref(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn truncate_chars(s: &str, max_chars: usize) -> String {
        s.trim().chars().take(max_chars).collect()
    }

    /// RAII wrapper ensuring Win32 kernel handles are always closed on scope exit.
    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0 .0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// RAII wrapper ensuring GDI objects (brushes, pens, fonts, unowned regions) never leak.
    struct OwnedGdiObject(HGDIOBJ);

    impl Drop for OwnedGdiObject {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0 .0.is_null() {
                unsafe {
                    let _ = DeleteObject(self.0);
                }
            }
        }
    }

    fn query_process_image_path(pid: u32) -> Option<String> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let owned = OwnedHandle(handle);

            let mut cap = 512usize;
            loop {
                let mut buf = vec![0u16; cap];
                let mut len = buf.len() as u32;
                match QueryFullProcessImageNameW(
                    owned.0,
                    PROCESS_NAME_WIN32,
                    PWSTR(buf.as_mut_ptr()),
                    &mut len,
                ) {
                    Ok(()) => {
                        return Some(String::from_utf16_lossy(&buf[..len as usize]));
                    }
                    Err(e)
                        if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && cap < 32_768 =>
                    {
                        cap *= 2;
                    }
                    Err(_) => return None,
                }
            }
        }
    }

    fn read_window_title(hwnd: HWND) -> String {
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return String::new();
            }
            let cap = (len as usize).min(1024) + 1;
            let mut buf = vec![0u16; cap];
            let written = GetWindowTextW(hwnd, &mut buf);
            if written <= 0 {
                return String::new();
            }
            String::from_utf16_lossy(&buf[..written as usize])
        }
    }

    fn is_window_fullscreen(hwnd: HWND) -> bool {
        unsafe {
            let mut win_rect = RECT::default();
            if GetWindowRect(hwnd, &mut win_rect).is_err() {
                return false;
            }
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if hmon.is_invalid() {
                return false;
            }
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
                return false;
            }
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            let has_title_bar = style & WS_CAPTION.0 == WS_CAPTION.0;
            covers_whole_monitor(
                (win_rect.left, win_rect.top, win_rect.right, win_rect.bottom),
                (
                    mi.rcMonitor.left,
                    mi.rcMonitor.top,
                    mi.rcMonitor.right,
                    mi.rcMonitor.bottom,
                ),
                IsZoomed(hwnd).as_bool() && has_title_bar,
            )
        }
    }

    pub fn detect_active_game_impl() -> Option<DetectedGame> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() || IsIconic(hwnd).as_bool() {
                return None;
            }

            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == GetCurrentProcessId() {
                return None;
            }

            let exe_path = query_process_image_path(pid)?;
            let window_title = read_window_title(hwnd);
            let is_fullscreen = is_window_fullscreen(hwnd);

            let mut info = classify_game_candidate(&exe_path, &window_title, is_fullscreen)?;
            info.monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize;
            Some(DetectedGame { pid, info })
        }
    }

    struct ToastPaintState {
        title: String,
        subtitle: String,
        width: i32,
        height: i32,
    }

    fn ensure_toast_class_registered() -> bool {
        *TOAST_CLASS_REGISTERED.get_or_init(|| unsafe {
            let hmod = match GetModuleHandleW(None) {
                Ok(m) => m,
                Err(_) => return false,
            };
            let class_wide = to_wide_null(TOAST_CLASS_NAME);
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(toast_wnd_proc),
                hInstance: HINSTANCE(hmod.0),
                lpszClassName: PCWSTR(class_wide.as_ptr()),
                ..Default::default()
            };
            let atom = RegisterClassExW(&wc);
            if atom != 0 {
                true
            } else {
                windows::Win32::Foundation::GetLastError() == ERROR_CLASS_ALREADY_EXISTS
            }
        })
    }

    fn target_monitor_work_rect() -> RECT {
        unsafe {
            let fg = GetForegroundWindow();
            let hmon = if !fg.0.is_null() {
                MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY)
            } else {
                MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
            };
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !hmon.is_invalid() && GetMonitorInfoW(hmon, &mut mi).as_bool() {
                return mi.rcWork;
            }
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        }
    }

    unsafe extern "system" fn toast_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ToastPaintState;
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                if !hdc.is_invalid() && !ptr.is_null() {
                    paint_toast(hdc, &*ptr);
                }
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe fn paint_toast(hdc: windows::Win32::Graphics::Gdi::HDC, state: &ToastPaintState) {
        let bg_color = colorref(0x14, 0x16, 0x1D);
        let border_color = colorref(0x2A, 0x30, 0x40);
        let accent_color = colorref(0x00, 0xD4, 0xAA);
        let title_color = colorref(0xF5, 0xF7, 0xFA);
        let subtitle_color = colorref(0x9A, 0xA4, 0xB2);

        // 1. Dark pill background + subtle border
        let bg_brush = OwnedGdiObject(HGDIOBJ(CreateSolidBrush(bg_color).0));
        let border_pen = OwnedGdiObject(HGDIOBJ(CreatePen(PS_SOLID, 1, border_color).0));
        let old_brush = SelectObject(hdc, bg_brush.0);
        let old_pen = SelectObject(hdc, border_pen.0);
        let _ = RoundRect(hdc, 0, 0, state.width, state.height, 14, 14);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);

        // 2. Vibrant #00D4AA left accent bar
        let accent_brush = OwnedGdiObject(HGDIOBJ(CreateSolidBrush(accent_color).0));
        let accent_pen = OwnedGdiObject(HGDIOBJ(CreatePen(PS_SOLID, 1, accent_color).0));
        let old_brush = SelectObject(hdc, accent_brush.0);
        let old_pen = SelectObject(hdc, accent_pen.0);
        let _ = RoundRect(hdc, 11, 13, 15, state.height - 13, 4, 4);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);

        SetBkMode(hdc, TRANSPARENT);
        let font_face = to_wide_null("Segoe UI");

        // 3. Bold white title
        let title_font = OwnedGdiObject(HGDIOBJ(
            CreateFontW(
                -15,
                0,
                0,
                0,
                FW_BOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                PCWSTR(font_face.as_ptr()),
            )
            .0,
        ));
        let old_font = SelectObject(hdc, title_font.0);
        SetTextColor(hdc, title_color);
        let mut title_rect = if state.subtitle.is_empty() {
            RECT {
                left: 25,
                top: 10,
                right: state.width - 16,
                bottom: state.height - 10,
            }
        } else {
            RECT {
                left: 25,
                top: 11,
                right: state.width - 16,
                bottom: 34,
            }
        };
        let mut title_wide: Vec<u16> = state.title.encode_utf16().collect();
        if !title_wide.is_empty() {
            let _ = DrawTextW(
                hdc,
                &mut title_wide,
                &mut title_rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
        SelectObject(hdc, old_font);

        // 4. Muted gray subtitle
        if !state.subtitle.is_empty() {
            let sub_font = OwnedGdiObject(HGDIOBJ(
                CreateFontW(
                    -12,
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.0 as u32,
                    OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32,
                    CLEARTYPE_QUALITY.0 as u32,
                    (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                    PCWSTR(font_face.as_ptr()),
                )
                .0,
            ));
            let old_font = SelectObject(hdc, sub_font.0);
            SetTextColor(hdc, subtitle_color);
            let mut sub_rect = RECT {
                left: 25,
                top: 34,
                right: state.width - 16,
                bottom: 56,
            };
            let mut sub_wide: Vec<u16> = state.subtitle.encode_utf16().collect();
            let _ = DrawTextW(
                hdc,
                &mut sub_wide,
                &mut sub_rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            SelectObject(hdc, old_font);
        }
    }

    pub fn show_clip_toast_impl(title: &str, subtitle: &str) {
        let title_clean = truncate_chars(title, 96);
        let subtitle_clean = truncate_chars(subtitle, 120);
        if title_clean.is_empty() && subtitle_clean.is_empty() {
            return;
        }

        let my_seq = TOAST_SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1;

        // Wake any currently visible toast so it exits promptly without stacking
        let prev = ACTIVE_TOAST_HWND.load(Ordering::Acquire);
        if prev != 0 {
            unsafe {
                let prev_hwnd = HWND(prev as *mut _);
                if IsWindow(prev_hwnd).as_bool() {
                    let _ = PostMessageW(prev_hwnd, WM_APP_DISMISS, WPARAM(0), LPARAM(0));
                }
            }
        }

        let _ = std::thread::Builder::new()
            .name("jimpee-clip-toast".into())
            .spawn(move || {
                run_toast_window(my_seq, title_clean, subtitle_clean);
            });
    }

    fn run_toast_window(my_seq: u64, title: String, subtitle: String) {
        if TOAST_SEQUENCE.load(Ordering::Acquire) != my_seq {
            return;
        }
        if !ensure_toast_class_registered() {
            return;
        }

        let max_chars = title.chars().count().max(subtitle.chars().count()) as i32;
        let width = (180 + max_chars * 7).clamp(288, 420);
        let height = 66;

        let work = target_monitor_work_rect();
        let x = work.right - width - 24;
        let y = work.top + 24;

        let state = Box::new(ToastPaintState {
            title,
            subtitle,
            width,
            height,
        });

        unsafe {
            let hmod = match GetModuleHandleW(None) {
                Ok(m) => m,
                Err(_) => return,
            };
            let class_wide = to_wide_null(TOAST_CLASS_NAME);
            let title_wide = to_wide_null("JIMPEE Clip Toast");

            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;
            let style = WS_POPUP | WS_VISIBLE;

            let Ok(hwnd) = CreateWindowExW(
                ex_style,
                PCWSTR(class_wide.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                style,
                x,
                y,
                width,
                height,
                None,
                None,
                HINSTANCE(hmod.0),
                None,
            ) else {
                return;
            };
            if hwnd.0.is_null() {
                return;
            }

            // Attach paint state before first paint
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&*state as *const ToastPaintState) as isize,
            );

            // Start completely transparent before showing to prevent any opaque first-frame flash
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);

            // Apply rounded pill region. Note: once SetWindowRgn succeeds (returns non-zero),
            // Windows takes ownership of `hrgn` and frees it automatically — only delete on error!
            let hrgn = CreateRoundRectRgn(0, 0, width + 1, height + 1, 14, 14);
            if !hrgn.is_invalid() && SetWindowRgn(hwnd, hrgn, true) == 0 {
                let _ = DeleteObject(HGDIOBJ(hrgn.0));
            }

            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(hwnd, None, false);

            let hwnd_raw = hwnd.0 as isize;
            ACTIVE_TOAST_HWND.store(hwnd_raw, Ordering::Release);

            let start = Instant::now();
            let mut last_alpha: Option<u8> = None;

            loop {
                let mut msg = MSG::default();
                let mut dismissed = false;
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_APP_DISMISS {
                        dismissed = true;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                if dismissed || TOAST_SEQUENCE.load(Ordering::Acquire) != my_seq {
                    break;
                }

                let elapsed_ms = start.elapsed().as_millis() as u64;
                let Some(alpha) = compute_toast_alpha(elapsed_ms) else {
                    break;
                };

                if last_alpha != Some(alpha) {
                    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
                    last_alpha = Some(alpha);
                }

                std::thread::sleep(Duration::from_millis(12));
            }

            let _ = ACTIVE_TOAST_HWND.compare_exchange(
                hwnd_raw,
                0,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            // Detach state pointer before DestroyWindow so WM_DESTROY/WM_PAINT never dereferences it
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
            drop(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_games_are_detected_with_clean_display_names_and_prefixes() {
        let cases = [
            (
                r"C:\Riot Games\VALORANT\live\ShooterGame\Binaries\Win64\VALORANT-Win64-Shipping.exe",
                "VALORANT  ",
                true,
                "Valorant",
                "Valorant",
            ),
            (
                r"C:\Program Files (x86)\Steam\steamapps\common\Counter-Strike Global Offensive\game\bin\win64\cs2.exe",
                "Counter-Strike 2",
                true,
                "CS2",
                "CS2",
            ),
            (
                r"D:\SteamLibrary\steamapps\common\Apex Legends\r5apex_dx12.exe",
                "Apex Legends",
                true,
                "Apex Legends",
                "Apex_Legends",
            ),
            (
                r"C:\Program Files\Epic Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe",
                "Fortnite  ",
                false,
                "Fortnite",
                "Fortnite",
            ),
            (
                r"C:\Riot Games\League of Legends\Game\League of Legends.exe",
                "League of Legends (TM) Client",
                true,
                "League of Legends",
                "League_of_Legends",
            ),
            (
                r"D:\Steam\steamapps\common\MarvelRivals\MarvelGame\Binaries\Win64\Marvel-Win64-Shipping.exe",
                "Marvel Rivals",
                true,
                "Marvel Rivals",
                "Marvel_Rivals",
            ),
            (
                r"D:\Games\Path of Exile\PathOfExileSteam.exe",
                "Path of Exile",
                false,
                "Path of Exile",
                "Path_of_Exile",
            ),
            (
                r"C:\Program Files\Java\jre\bin\javaw.exe",
                "Minecraft 1.21.4 - Multiplayer",
                false,
                "Minecraft",
                "Minecraft",
            ),
        ];

        for (path, title, fs, expected_display, expected_prefix) in cases {
            let info = classify_game_candidate(path, title, fs)
                .unwrap_or_else(|| panic!("Expected game detection for {path}"));
            assert_eq!(info.display_name, expected_display);
            assert_eq!(info.safe_prefix, expected_prefix);
            assert_eq!(info.is_fullscreen, fs);
            assert!(!info.exe_name.is_empty());
        }
    }

    #[test]
    fn library_paths_extract_clean_game_folder_names() {
        let steam = classify_game_from_exe_path(
            r"D:\SteamLibrary\steamapps\common\Deep Rock Galactic\FSD\Binaries\Win64\FSD-Win64-Shipping.exe",
            "Deep Rock Galactic",
            false,
        )
        .expect("Steam game detected");
        assert_eq!(steam.display_name, "Deep Rock Galactic");
        assert_eq!(steam.safe_prefix, "Deep_Rock_Galactic");

        let epic = classify_game_from_exe_path(
            r"C:\Program Files\Epic Games\Alan Wake 2\AlanWake2.exe",
            "Alan Wake 2",
            true,
        )
        .expect("Epic game detected");
        assert_eq!(epic.display_name, "Alan Wake 2");
        assert_eq!(epic.safe_prefix, "Alan_Wake_2");

        let xbox = classify_game_from_exe_path(
            r"C:\XboxGames\Hi-Fi RUSH\Content\Hibiki\Binaries\WinGDK\Hi-Fi-RUSH.exe",
            "Hi-Fi RUSH",
            true,
        )
        .expect("XboxGames title detected");
        assert_eq!(xbox.display_name, "Hi-Fi RUSH");
        assert_eq!(xbox.safe_prefix, "Hi-Fi_RUSH");

        let ubisoft = classify_game_from_exe_path(
            r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\Assassin's Creed Mirage\ACMirage.exe",
            "Assassin's Creed Mirage",
            true,
        )
        .expect("Ubisoft game detected");
        assert_eq!(ubisoft.display_name, "Assassin's Creed Mirage");
        assert_eq!(ubisoft.safe_prefix, "Assassins_Creed_Mirage");

        let gog = classify_game_from_exe_path(
            r"D:\GOG Galaxy\Games\Balatro\Balatro.exe",
            "Balatro",
            false,
        )
        .expect("GOG game detected");
        assert_eq!(gog.display_name, "Balatro");
        assert_eq!(gog.safe_prefix, "Balatro");

        let ea = classify_game_from_exe_path(
            r"D:\EA Games\Star Wars Jedi Survivor\SwGame\Binaries\Win64\JediSurvivor.exe",
            "STAR WARS Jedi: Survivor",
            true,
        )
        .expect("EA Games title detected");
        assert_eq!(ea.display_name, "Star Wars Jedi Survivor");
        assert_eq!(ea.safe_prefix, "Star_Wars_Jedi_Survivor");
    }

    #[test]
    fn non_game_apps_are_strictly_filtered_even_when_fullscreen() {
        let non_games = [
            (
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                "YouTube - Google Chrome",
            ),
            (
                r"C:\Users\me\AppData\Local\Discord\app-1.0.9\Discord.exe",
                "Discord",
            ),
            (
                r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code\Code.exe",
                "JIMPEE - Visual Studio Code",
            ),
            (r"C:\Windows\explorer.exe", "Program Manager"),
            (r"C:\Program Files\JIMPEE\jimpee.exe", "JIMPEE"),
            (r"C:\Program Files (x86)\Steam\steam.exe", "Steam"),
            (
                r"C:\Program Files (x86)\Steam\bin\cef\cef.win7x64\steamwebhelper.exe",
                "Steam",
            ),
            (
                r"C:\Program Files\obs-studio\bin\64bit\obs64.exe",
                "OBS 30.2",
            ),
            (
                r"C:\Program Files\VideoLAN\VLC\vlc.exe",
                "movie.mkv - VLC media player",
            ),
            (
                r"C:\Users\me\AppData\Roaming\Spotify\Spotify.exe",
                "Spotify Premium",
            ),
            (r"C:\Program Files\Java\jre\bin\javaw.exe", "Some Java IDE"),
            (r"C:\Riot Games\Riot Client\RiotClientUx.exe", "Riot Client"),
            (
                r"C:\Riot Games\League of Legends\LeagueClientUx.exe",
                "League of Legends",
            ),
            (
                r"C:\Program Files (x86)\Steam\steamapps\common\Deep Rock Galactic\Engine\Binaries\Win64\CrashReportClient.exe",
                "Crash Reporter",
            ),
            (r"C:\Windows\System32\FullscreenSystemHost.exe", "System"),
            (
                r"C:\Program Files\Common Files\SomeVendor\FullUpdater.exe",
                "Updater",
            ),
        ];

        for (path, title) in non_games {
            assert!(
                classify_game_candidate(path, title, true).is_none(),
                "Expected non-game to be ignored even fullscreen: {path}"
            );
            assert!(
                classify_game_candidate(path, title, false).is_none(),
                "Expected non-game to be ignored windowed: {path}"
            );
        }
    }

    #[test]
    fn unknown_fullscreen_games_clean_engine_and_arch_suffixes() {
        let unreal = classify_game_candidate(
            r"D:\CustomGames\NeonDrifter\Binaries\Win64\NeonDrifter-Win64-Shipping.exe",
            "",
            true,
        )
        .expect("Unknown fullscreen Unreal game detected");
        assert_eq!(unreal.display_name, "NeonDrifter");
        assert_eq!(unreal.safe_prefix, "NeonDrifter");
        assert!(unreal.is_fullscreen);

        let dx12 = classify_game_candidate(r"D:\Indie\Hyper_Brawler_dx12_x64.exe", "", true)
            .expect("Unknown fullscreen dx12/x64 game detected");
        assert_eq!(dx12.display_name, "Hyper Brawler");
        assert_eq!(dx12.safe_prefix, "Hyper_Brawler");

        // Generic exe stem falls back to window title
        let generic_stem =
            classify_game_candidate(r"D:\Indie\Game-Win64-Shipping.exe", "Starlight Arena", true)
                .expect("Generic exe stem should fall back to window title");
        assert_eq!(generic_stem.display_name, "Starlight Arena");
        assert_eq!(generic_stem.safe_prefix, "Starlight_Arena");

        // Same unknown binary when NOT fullscreen must NOT trigger false positive
        assert!(classify_game_candidate(
            r"D:\CustomGames\NeonDrifter\Binaries\Win64\NeonDrifter-Win64-Shipping.exe",
            "NeonDrifter",
            false
        )
        .is_none());
    }

    #[test]
    fn safe_prefix_sanitizes_unicode_spaces_length_and_dos_reserved_names() {
        assert_eq!(
            sanitize_clip_prefix("Counter-Strike 2!"),
            "Counter-Strike_2"
        );
        assert_eq!(sanitize_clip_prefix("Baldur's Gate 3"), "Baldurs_Gate_3");
        assert_eq!(
            sanitize_clip_prefix("  ---  Halo: Infinite  "),
            "Halo_Infinite"
        );
        assert_eq!(sanitize_clip_prefix("🎮 日本語のみ 🎮"), "Game");
        assert_eq!(sanitize_clip_prefix("   "), "Game");

        let long = sanitize_clip_prefix(
            "Super Ultra Mega Championship Edition Remastered Definitive 2026",
        );
        assert!(long.len() <= MAX_SAFE_PREFIX_LEN);
        assert!(long
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));

        for reserved in [
            "CON", "con", "PRN", "AUX", "NUL", "COM1", "com9", "LPT1", "lpt9",
        ] {
            let safe = sanitize_clip_prefix(reserved);
            assert!(
                !is_dos_reserved_name(&safe.to_ascii_uppercase()),
                "DOS reserved name {reserved} was not neutralized: {safe}"
            );
            assert!(safe.len() <= MAX_SAFE_PREFIX_LEN);
            assert!(safe
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        }
    }

    #[test]
    fn maximised_window_with_a_visible_taskbar_is_not_fullscreen() {
        let mon = (0, 0, 1920, 1080);
        assert!(covers_whole_monitor((0, 0, 1920, 1080), mon, false));
        assert!(covers_whole_monitor((8, 8, 1912, 1072), mon, false));
        assert!(covers_whole_monitor((-1920, 0, 3840, 1080), mon, false));
        assert!(!covers_whole_monitor((100, 100, 1700, 950), mon, false));
        assert!(!covers_whole_monitor((0, 0, 0, 0), mon, false));
        assert!(!covers_whole_monitor((0, 0, 0, 0), (0, 0, 0, 0), false));

        // Maximised above a 40 px taskbar, 1080p and 1440p
        assert!(!covers_whole_monitor((-8, -8, 1928, 1040), mon, false));
        let mon_1440 = (0, 0, 2560, 1440);
        assert!(!covers_whole_monitor((-8, -8, 2568, 1400), mon_1440, false));
        // Hidden taskbar: only the window's frame tells it is an ordinary maximised app
        assert!(!covers_whole_monitor((-8, -8, 1928, 1088), mon, true));
        assert!(covers_whole_monitor((-8, -8, 1928, 1088), mon, false));

        // A screen left of the main one
        let left = (-2560, 0, 0, 1440);
        assert!(covers_whole_monitor((-2560, 0, 0, 1440), left, false));
        assert!(!covers_whole_monitor((-2568, -8, 8, 1392), left, false));
    }

    #[test]
    fn toast_alpha_curve_behaves_accurately() {
        assert_eq!(compute_toast_alpha(0), Some(0));
        assert_eq!(compute_toast_alpha(90), Some(119));
        assert_eq!(compute_toast_alpha(180), Some(TOAST_PEAK_ALPHA));
        assert_eq!(compute_toast_alpha(1500), Some(TOAST_PEAK_ALPHA));
        assert_eq!(compute_toast_alpha(2779), Some(TOAST_PEAK_ALPHA));
        let mid_out = compute_toast_alpha(2940).expect("mid fade-out");
        assert!(mid_out > 0 && mid_out < TOAST_PEAK_ALPHA);
        assert_eq!(compute_toast_alpha(3100), None);
    }
}
