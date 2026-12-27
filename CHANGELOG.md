# Changelog

What changed for you in each version. Each one's release notes are in `tag-changelog/vX.Y.Z.md`.

## v0.5.0

### Before you update

- Your library is upgraded the first time you start this version. Do not go back to v0.4.0 afterwards: it does not notice the newer data.
- Raven programs added with v0.4.0 can now only see their own `.exe`. If one needs other files from its folder, or saves there, set "Access to its folder" to read and write.
- Raven now uses the project's latest nightly build. To keep using a build made on your PC, switch it to the Testing channel and build it again.
- Moving the whole library from Settings is gone. Manage your folders in Storage.

### New

- **Amazon Games and Epic Games**, beside GOG: log in, install, update, verify, uninstall, import a game you already have and play (Linux). Neither offers an official way in for other launchers, so decanter warns you of the risk before you log in. Epic also has DLC, achievements and cloud saves (off until you turn them on).
- **Mods tab** for every store: load order, switch mods per game, add zip, 7z or RAR files (also by dropping them on the tab).
- **Download mods** from Thunderstore, mod.io and Nexus Mods (the last two need your own API key).
- **Mod packs**: make one from your mods, apply it, or import a Thunderstore code or a Nexus collection.
- **Achievements and playtime** are recorded for GOG games that use GOG Galaxy (can be switched off in Settings); achievements show their rarity and the hidden ones.
- **Steam**: share library folders with Steam, see and play your Steam games, and add your games to Steam as shortcuts. On by default; switch it off in Settings.
- **Collections can have their own Proton**, for the games already in them and, if you ask, for the ones you add later.
- **Hide** games, collections and folders (switch it on first; Ctrl+Shift+H).
- **Per game**: environment variables, arguments, `.msi` installers, Wine's registry editor, open its Wine prefix and its store page.
- **Raven**: run a `.exe` installer and open the folder of the Raven in use.
- **PS games** can be added to Steam, and each one can skip draws you list.

### Better

- Redesigned library, game pages, Storage, Settings and Downloads, usable with keyboard or gamepad, with your recent games.
- GOG updates download only what changed, and your installed DLC come along.
- decanter updates download only what changed, can check or install in the background, and go back to the previous version if the new one does not start.
- GOG cloud saves were rewritten to be safer: an empty folder never deletes what is in the cloud, and decanter asks before syncing saves that another account or a launch has moved.
- A modded game keeps its saves apart, and you can copy them into the unmodded game.
- Games found in your folders are offered to you, SD cards appear as locations, several games can be moved at once (with their mods and saves), a library folder you moved is found again and a damaged folder list can be rebuilt.
- Pick which screen windows open on (KDE Wayland).
- You are warned when a library folder cannot be written to or your system cannot keep logins safely.
- PS games take your system's language and resolution by default.

### Privacy and security

- Pictures are only downloaded over HTTPS, never from your local network, and with size limits.
- Logs and error reports hide more of your secrets and leave out names of files that are not part of decanter.

## v0.4.0

### New

- **Downloads you can pause.** They resume by themselves and survive a crash, a lost network, a full disk or an unplugged drive. One at a time, in a queue you can reorder, also for updates, DLC and repairs.
- **Choose a GOG game's language** when you install it or later, download only that one and remove the others.
- **Mods for GOG games:** add a folder of files and switch it on; your installed game is left untouched.
- GOG's fan-made mods are listed, with the ones you own marked.
- **Add a game by dropping its program** on decanter. Linux programs run natively.
- **PS games have their own settings** each: graphics, online, mods, patches and controls, which you can copy between games, export and reset. Add a dump with a button or by dropping its folder.
- PS games show how well each one runs, have new performance and missing-functions tabs, and offer frame generation and a local player name.
- **Error reports:** see exactly what would be sent and send it only when you confirm. Private names are left out.
- **No Steam needed:** decanter downloads its own game launcher and Proton.
- **Raven** (experimental), a second way to run Windows programs: switch it on in Settings.
- **Ten languages.** All but English and Spanish are machine translations and are marked as such.
- On Windows (still testing), the PS section runs PS games and there is a command-line program. Online play is not offered there.

### Better

- Your logins and passwords are kept in one safe place (the system keyring, or a file protected by a passphrase), and you can see and forget them in Settings.
- Logs and reports are private to your user and have passwords, addresses and names removed.
- Every download is checked against GOG's data, and Cyberpunk 2077 now installs.
- Extra components a GOG game needs are installed before it starts, and you can pick which of its programs to launch.
- Stopping a PS game works from the moment it starts; quitting decanter stops everything it was doing.
- Deleting builds, Proton or Raven asks first.
- The install dialog always opens, and "database is locked" errors are gone.
- decanter can update itself even from a read-only folder.

## v0.3.4

### New

- **macOS (testing, not yet tried on a Mac):** play the native Mac versions of GOG games, with cloud saves. A game without one says so.
- **Windows (testing, not yet tried on real Windows):** Ctrl+Shift+F4 closes a game with a countdown you can cancel, games can be added to Steam, and PS games can be played with a `psport.exe` folder you choose.
- The PS section appears on every system and says so where it cannot run.

## v0.3.3

### New

- **Online play for PS games:** choose your server and account, including Bloodborne's community server.
- **Debug mode** in Settings gathers all the logs in one folder, also per PS game.
- More PS settings (graphics, controller, keyboard), shown only when your computer and the game support them.
- Choose where each library folder keeps shader caches; PS games can live in extra folders.
- External games and PS dumps show their size.
- On Windows (testing): tray icon, Ctrl+Shift+F4 to close a game, the system's language, and decanter's own window frame.

### Better

- When GOG closes your session you keep your library offline, and decanter offers to log in again.
- A game started through its own launcher is still counted and can still be stopped.
- Shortcuts are no longer written while a sandboxed Steam is running.
- Changing language also changes messages already on screen.

## v0.3.2

### New

- **decanter updates itself** (AppImage), after checking the download is genuine.
- **MangoHud and GameMode** for all games or one, when you have them installed.
- **PS games:** ready-built versions of the port so you do not have to build it, the screen's aspect ratio by default, a per-run performance report, and a redrawn screen to set up the gamepad and keyboard.
- **Windows and macOS (testing):** decanter starts there; on Windows you can launch and install games and earn GOG achievements. There is no Windows download yet.

### Better

- If a new version of the port fails to build, the last one that worked is used.
- Rounder look; achievement dates follow your language; games you cannot play right now appear dimmed.

## v0.3.1

v0.3.0 was never published, so this release also brings everything listed for it under v0.3.0 below, including things to read before updating.

### New

- A download for ARM computers (aarch64).
- `.deb`, `.rpm` and Arch packages, besides the AppImage. They do not update themselves: install the newer package.

### Better

- The AppImage is published again, and each release is tried on Ubuntu, Debian, Fedora and Arch Linux before it goes out.

## v0.3.0

### Before you update

- Your data now lives inside each game library. It is copied over the first time and the old folder is kept as a backup. Older versions keep using the old folder and will not see what you do afterwards.

### New

- **Settings** has its own section, with profiles and libraries; each profile uses its own library.
- **A library can span several folders**, on several disks; move games between them.
- **Each game has its own icon in the task bar** and its own log tab.
- Hold Select + Start for two seconds, or Ctrl+Shift+F4 on KDE, to close the running game.
- Games installed by HoYoPlay or GRYPHLINK can be added on their own.
- Spanish and English.
- **PS:** the port is now psport, with a stable or testing channel, mouse settings and a list of what each game is missing. Games other than Bloodborne are experimental; PS VR games are not supported.

### Better

- Running games are marked in the lists, and decanter keeps a two-week log without your secrets.
- decanter is free software (GPL-3.0-or-later).

## v0.2.0

### New

- **External games:** add any program, or install one with its own installer, with its own Proton. Cover art comes from SteamGridDB (with your own key) and Steam.
- Import a game you already have in Lutris, Bottles, Heroic or Proton.
- **PS section:** play your own PS4 and PS5 dumps, with per-game controls, settings, mods and patches, and a list of failures you can copy.
- External games use known fixes when you pick the game's name.

### Better

- Moving your library keeps links, and deleting an external game also removes its favourites, playtime and collections.
