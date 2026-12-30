# Instant Replay follows the game and stays in memory — design

**Why:** the user could not use Clips at all, because Instant Replay records all the time. They want
JIMPEE to be *ready* to save the last minute while a game is open, and to write to the disk only when
they press the shortcut.

Today it does neither:
- It runs whether or not a game is open. An option for this exists ("Record Only In-Game"), but it is
  off by default, buried in the settings, and follows the *focused window* instead of the game:
  Alt+Tab for more than 15 s stops it and deletes the buffer.
- The rolling buffer is a folder of 2-second video files that are constantly written and deleted.
  At the default quality that is roughly 4.7 GB written per hour (about 3 to 7 GB depending on quality).

## Goals
1. With Instant Replay on, nothing is captured until a game is open.
2. It gets ready by itself when the game appears, and stays ready through Alt+Tab, minimising and
   menus, until the game has really quit.
3. The last minute is held in memory by default: the only video written to disk is a clip the user
   asked for. People who prefer it can choose to keep it on disk instead.
4. This is the normal behaviour, on existing installs too.
5. The Clips page always says which state it is in, and which game it follows.

**Non-goals:** recording a whole session to a file, gallery / sharing / editor improvements, choosing
the captured monitor, UI translation.
**Must not happen:** in memory mode, any replay video on disk before the shortcut is pressed; JIMPEE
switching to the disk by itself, even when something fails; staying active after the game is closed; an ordinary app taken for a game
because its window is maximised; the buffer wiped by Alt+Tab.

## Approaches
**When to be ready**
- **A. Turn the existing option on by default.** Smallest change, but Alt+Tab would still stop it and
  wipe the buffer, and maximised windows would still count as games.
- **B. Follow the open game (chosen).** The focused window is only used to *find* a game; after that
  the game's process decides when to stop. The user picked this one, and turned down the proposed
  pause during Alt+Tab.
- **C. A list of games picked by hand.** No wrong guesses, but every new game must be added.

**Where the last minute lives** (the user asked for a cache instead of the disk; how is our call)
- **A. In JIMPEE's memory (chosen).** FFmpeg sends the encoded video straight to JIMPEE, which keeps
  the last minute and drops the rest. Checked with a throwaway test in H.264, HEVC and AV1 with three
  audio tracks: the last minute cut from memory alone becomes a clean MP4 with no re-encoding.
- **B. A RAM disk.** Keeps the current code, but needs a driver and administrator rights.
- **C. Disk only, with fewer or smaller files.** Still writes all the time, which is the complaint.

The disk stays available as a choice (asked for by the user). Both use the same capture and the same
save; only the place where the pieces are kept differs.

## Behaviour (decided with the user)
- **Ready:** within about 2 s of the game's window coming to the front, until the game has quit.
- **Alt+Tab, minimised, second screen in use:** it stays ready. The screen is what is captured, so the
  desktop is part of the last minute during that time.
- **Which screen:** the one the game's window is on, followed if the game moves to another one. While
  another window is in front, the game's last screen stays the one filmed. With no game open (always
  mode), the main screen.
- **Pop-up:** a small one over the game says when recording starts and which shortcut saves it. Once
  per game until it is closed; it can be turned off in Clips Settings.
- **Shortcut:** `Ctrl+G`, or whatever the person has chosen. Pressing it writes the last minute to the
  clips folder. Nothing is written otherwise.
- **Length:** one minute by default. The other lengths (15, 30, 120 s) stay available.
- **Where it is kept:** "Memory" (default) or "Disk", chosen in Clips Settings. JIMPEE never switches
  from one to the other without being asked.

## Behaviour (our calls)
- **"Really quit"** means the game's process has ended. If the process stays alive with no window at
  all for 15 s, it also counts as quit, so a stuck game cannot keep it active forever. A minimised
  window is still a window.
- **Two games open:** clips are named after the one last in front; it stops when both are closed.
- **Launcher that starts the real game:** the launcher closing may stop it; the real game starts it
  again as soon as its window is in front.
- **JIMPEE started after the game:** it gets ready the next time the game is in front.
- **After the game closes:** the last minute can still be saved for 60 s, then the memory is freed.
  Clip and bookmark times are counted from the moment the game closed, not from the key press. A new
  game starting frees it at once.
- **End of the clip:** the clip ends within about half a second of the key press (today up to 2 s are
  missing). The start may be up to 2 s earlier than asked, because a clip has to begin on a full image.
- **Memory used:** about 80 to 110 MB for one minute at the default quality, up to about 340 MB for
  two minutes at the highest. The amount is capped, and shown next to the length in Clips Settings.
- **Maximised windows:** a window that leaves the taskbar visible is not fullscreen. Known games and
  games in Steam / Epic / Riot / etc. folders are still detected in a window.
- **Wrong guess:** an unknown app in true fullscreen can still be taken for a game, and would be
  followed until it closes. A "Not a game" button next to the game's name stops it, frees the memory
  and remembers the app. Clips Settings lists remembered apps so they can be removed.
- **Shortcut only taken when useful:** a global shortcut is taken away from every other program, and
  `Ctrl+G` is common. The save and bookmark shortcuts are active only while a clip can be saved. If
  another program already owns the shortcut, the Clips page says so.
- **Always mode** stays available, in memory or on disk.
- **Disk mode:** same behaviour in every other way. The files are deleted when the game closes (after
  the 60 s), when JIMPEE quits, and at the next start if it crashed. If the disk is full or refuses
  the files, the Clips page says so and capture stops, it does not move to memory.
- **Changing the place** restarts the buffer from empty.
- **Existing installs:**
  - A new setting (while a game is open / always) replaces the old option and starts on "while a game
    is open". The old one was off by default, so "off" does not mean someone chose it.
  - A length still on the old default (30 s) becomes one minute. Any other choice is kept.
  - The saved shortcut is never changed. `Ctrl+G` is the default for new installs only.
  - Leftover files in the old buffer folder are deleted once.

## What the user sees
```
No game          ○ Waiting for a game
Game open        ● Ready · Valorant · last 60 s in memory     [Not a game]
Shortcut         ✓ Clip saved
Game just closed ○ Valorant closed · last clip can be saved for 60 s
Always mode      ● Ready · last 60 s in memory
```
- The choice sits at the top of Clips Settings and in the setup wizard: "While a game is open"
  (default) / "Always".
- Just below, in Clips Settings only: "Keep the last minute in": "Memory" (default, with the amount
  it needs) / "Disk" ("writes about N GB per hour"). In disk mode the status says "on disk".
- Saving with no game open answers "Waiting for a game" rather than an error about replay being off.

## Left to the builder
- How the process is watched. It must keep working with the limited access anti-cheat games allow, and
  must not confuse a reused process id with the game.
- The in-memory format. One format for all three codecs is preferred over today's two.
- Saving copies the needed part of the memory first, so capture never waits for a save.
- Keep the follow / stop / keep-60-s rules and the memory buffer as pure logic, tested on any OS, with
  a test that runs real FFmpeg output through the buffer. Checked by hand on Windows: one known game,
  one windowed game, a long Alt+Tab, a maximised ordinary app, each available GPU encoder, and that
  no replay file appears on disk until the shortcut is pressed.
