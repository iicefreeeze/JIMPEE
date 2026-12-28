# Instant Replay follows the game — design

**Why:** the user could not use Clips at all, because Instant Replay records all the time. They want
it to start when a game starts and to keep going until the game is really closed.

An option for this exists ("Record Only In-Game"), but it is off by default, buried in the settings,
and follows the *focused window* instead of the game. Alt+Tab for more than 15 s stops the recording
and deletes the buffer.

## Goals
1. With Instant Replay on, nothing is captured until a game is open.
2. Recording starts by itself when the game appears, and continues through Alt+Tab, minimising and
   menus, until the game has really quit.
3. This is the normal behaviour, on existing installs too.
4. The Clips page always says which of these states it is in, and which game it follows.

**Non-goals:** recording a whole session to a file, gallery / sharing / editor improvements, choosing
the captured monitor, UI translation.
**Must not happen:** recording that never stops after the game is closed; an ordinary app taken for a
game because its window is maximised; the buffer wiped by Alt+Tab.

## Approaches
- **A. Turn the existing option on by default.** Smallest change, but Alt+Tab would still stop the
  recording and wipe the buffer, and maximised windows would still count as games.
- **B. Follow the open game (chosen).** The focused window is only used to *find* a game; after that
  the game's process decides when to stop. The user picked this one, and turned down the proposed
  pause during Alt+Tab: recording must continue until the game really quits.
- **C. A list of games picked by hand.** No wrong guesses, but every new game must be added.

## Behaviour (decided with the user)
- **Unchanged:** JIMPEE keeps only the last N seconds in a rolling buffer. A file is created only when
  the save hotkey or button is used.
- **Start:** within about 2 s of the game's window coming to the front.
- **Alt+Tab, minimised, second screen in use:** recording continues. The capture is of the screen, so
  the desktop is in the buffer during that time.
- **Stop:** when the game has quit.
- **Always-record mode** stays available for people who want it.

## Behaviour (our calls)
- **"Really quit"** means the game's process has ended. If the process stays alive with no window at
  all for 15 s, it also counts as quit, so a game stuck in the background cannot record forever. A
  minimised window is still a window.
- **Two games open:** clips are named after the one last in front; recording stops when both are closed.
- **Launcher that starts the real game:** the launcher closing may stop the recording; the real game
  starts it again as soon as its window is in front.
- **JIMPEE started after the game:** recording starts the next time the game is in front.
- **After the game closes:** the last buffer can still be saved for 60 s and is then deleted. Clip and
  bookmark times are counted from the moment the game closed, not from the key press. A new game
  starting deletes it at once.
- **Maximised windows:** a window that leaves the taskbar visible is not fullscreen. Known games and
  games in Steam / Epic / Riot / etc. folders are still detected in a window.
- **Wrong guess:** an unknown app in true fullscreen can still be taken for a game, and would now be
  followed until it closes. A "Not a game" button next to the game's name stops the recording,
  deletes the buffer and remembers the app. Clips Settings lists remembered apps so they can be removed.
- **Existing installs:** the old setting was off by default, so "off" does not mean someone chose it.
  A new setting (while a game is open / always) replaces it and starts on "while a game is open".

## What the user sees
```
No game          ○ Waiting for a game
Game open        ● Recording · Valorant        [Not a game]
Game just closed ○ Valorant closed · last clip can be saved for 60 s
Always mode      ● Recording
```
- The choice sits at the top of Clips Settings and in the setup wizard: "While a game is open"
  (default) / "Always".
- Saving with no game open answers "Waiting for a game" rather than an error about replay being off.

## Left to the builder
- How the process is watched. It must keep working with the limited access anti-cheat games allow, and
  must not confuse a reused process id with the game.
- Keep the follow / stop / keep-60-s rules as pure logic, so they are tested on any OS. Watching real
  processes and windows is checked by hand on Windows with one known game, one windowed game, a long
  Alt+Tab, and a maximised ordinary app.
