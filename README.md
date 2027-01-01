# Decanter

A Linux game launcher for GOG, Amazon Games, Epic Games and other Windows
games, with achievement tracking that also sees unlocks earned under Wine, and a section that runs
your own PS4 dumps through psport.

[![CI](https://github.com/yerasuu/decanter/actions/workflows/ci.yml/badge.svg)](https://github.com/yerasuu/decanter/actions/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)
[![Latest release](https://img.shields.io/github/v/release/yerasuu/decanter)](https://github.com/yerasuu/decanter/releases/latest)

## What it does

- **GOG.** Log in with one or more GOG accounts, browse the library,
  install, update, roll back to an earlier build, manage DLC and betas, and
  sync a game's saves with GOG Cloud Saves before launch and after exit.
- **Amazon Games.** Log in, browse the library, install, update, uninstall,
  launch and import an existing install (`crates/amazon`). Linux only,
  amazon.com accounts. Amazon publishes no API: the protocol is
  reverse-engineered, so decanter asks for consent before logging in, and
  Amazon could limit the account. The compatibility of online titles that
  use Amazon's FuelPump is unknown.
- **Epic Games.** Log in, browse the library, install (with DLC), update
  games and DLC, import an existing install, achievements, and cloud saves
  (download only, or download and upload, per game; off until turned on)
  (`crates/epic`). Epic publishes no API either, so the same consent and
  risk apply. Games start with the offline command line: the online launch
  is not built, so a title that needs Epic's online session may not run.
- **Achievements.** GOG achievements are shown per game. Games that use
  Galaxy get decanter's own `Galaxy64.dll` proxy at install time, which
  records unlocks earned under Wine that GOG's client never sees. Those
  unlocks stay local: decanter cannot report them to GOG.
- **Proton.** Windows games run through Proton via `umu-run`, each in its
  own prefix, with a default Proton in Ajustes > Compatibilidad and a
  per-game pin in the game's properties. A collection can have a Proton too
  (right-click it in the Library), which its games can inherit.
- **Mods.** Third-party mods for GOG, Amazon and Epic games: see
  [Mods](#mods).
- **Other Windows games.** Add any `.exe`, run a game's own `.exe` or `.msi`
  installer (`.msi` under Proton through `msiexec /i`),
  or import a game from another tool's prefix (Lutris, Bottles, Heroic,
  Proton). Games that HoYoPlay or GRYPHLINK installed inside a prefix can
  be added as their own entries. Art comes from Steam, or from SteamGridDB
  with your own API key.
- **Steam.** In Ajustes > Integraciones (Settings > Integrations), share
  decanter's library folders with Steam, add decanter's games to Steam as
  shortcuts, and show Steam's games and library folders in decanter. Games
  installed by Steam then appear in the Library (switch in Ajustes > Cuentas
  y biblioteca). Nothing in Steam is changed while Steam integration is off.
- **Library.** Several library folders per profile, with a default install
  folder (Ajustes > Cuentas y biblioteca; the folders themselves in
  Almacenamiento), collections, and a multi-selection context menu: install,
  uninstall and Steam shortcuts for every selected game.
- **Raven (experimental).** An optional section that runs Windows programs
  without Wine: off by default, Linux x86_64 only, its project's nightly
  downloaded on demand, or built on your machine on the Testing channel. See
  [docs/raven.md](docs/raven.md).
- **PS section.** Runs your own decrypted PS4 dumps through
  [psport](https://github.com/yerasuu/psport), a compatibility layer in the
  manner of Wine, not an emulator: the game's x86-64 code runs as it is and
  the port provides the console's system libraries. PS5 dumps run through
  [AnyPS5](https://github.com/boykopovar/AnyPS5).
- **Desktop.** Each game gets its own desktop entry and icon, so the task
  bar shows the game, and runs in its own systemd scope. Also a tray icon,
  an optional export of installed games to Steam's library, and a shortcut
  to close the running game from a controller or the keyboard.

Decanter ships no games, firmware or system modules. You bring your own
legally obtained dumps.

The interface is available in ten languages (de, en, es, fr, it, ja, ko,
pt-BR, ru, zh-CN); all but English and Spanish are machine-translated.

## Screenshots

![Library: the game grid with its sidebar](docs/screenshots/library.png)
![A game's page with its overview](docs/screenshots/game.png)
![Achievements tab of a game](docs/screenshots/achievements.png)
![PS section listing PS4 dumps](docs/screenshots/ps.png)
![Settings, General tab](docs/screenshots/settings.png)

## Install

### AppImage

Download `Decanter-x86_64.AppImage` (or `Decanter-aarch64.AppImage`) from
the [latest release](https://github.com/yerasuu/decanter/releases/latest),
make it executable and run it:

```
chmod +x Decanter-x86_64.AppImage
./Decanter-x86_64.AppImage
```

The AppImage carries the glibc it was built against, so it also runs on
hosts with an older one, such as SteamOS. Decanter installs newer releases
itself (Settings > General) in its own folder, and the file you downloaded
starts the newest one. The AppImage is portable: at every start decanter points
each game's desktop entry at the AppImage it was opened from, so moving or
renaming the file is safe.

What the host needs:

- A Vulkan driver for the GPU. Without one, rendering falls back to GL.
- A D-Bus Secret Service (KWallet or GNOME Keyring), where the GOG, Amazon
  and Epic sessions, the SteamGridDB, Nexus Mods and mod.io keys and the
  shadNet password for PS online play are kept.
- Optional: a systemd user session (each game gets its own scope; without
  one games start as decanter's children), KDE Plasma for the global
  close-game shortcut, and Steam for the Steam export.

`umu-run` does not need to be installed: decanter downloads its own copy
(umu-launcher 1.4.4) into the library. Proton is whatever umu picks or a
build installed for Steam.

### Packages

The release also has `.deb`, `.rpm`, pacman, Alpine (`.apk`) and Void
(`.xbps`) packages for x86_64 (`amd64`) and aarch64 (`arm64`), a `PKGBUILD`
for the AUR's `decanter-bin` and a Gentoo ebuild; Alpine, Void, the
`PKGBUILD` and the ebuild start with the release after v0.5.0. They hold the same build as the AppImage,
glibc included, under `/opt/decanter`, and add a `decanter` command, a
desktop entry and an icon. Install the file for your system with its
package manager:

```
sudo apt install ./decanter_<version>-1_amd64.deb                  # Debian, Ubuntu
sudo dnf install ./decanter-<version>-1.x86_64.rpm                 # Fedora
sudo pacman -U decanter-<version>-1-x86_64.pkg.tar.zst             # Arch Linux
makepkg -si                                                        # Arch Linux, from the PKGBUILD
sudo apk add --allow-untrusted decanter_<version>-r1_x86_64.apk    # Alpine
xbps-rindex -a decanter-<version>_1.x86_64.xbps &&                 # Void (glibc)
  sudo xbps-install --repository="$PWD" decanter
sudo emerge games-util/decanter-bin                                # Gentoo, ebuild in an overlay of yours
```

The release also has a Flatpak bundle (from the release after v0.5.0):

```
flatpak install --user decanter-<version>-x86_64.flatpak
```

It reaches your home folder and `/run/media`, `/media` and `/mnt`; give it
other library folders with `flatpak override`. Building psport does not work
inside it, and it updates by installing the next release's bundle.

With [cpak](https://cpak.it) (x86_64, from the release after v0.5.0):

```
cpak install github.com/yerasuu/decanter
```

It runs on a private home with your own folder, `/run/media` and `/mnt`
shared in; games get no task bar or Steam shortcuts from there.

On Alpine only the command line works: it uses musl, whose graphics drivers
decanter's glibc cannot load, so the window and games do not run there.

On NixOS, or anywhere with Nix flakes:

```
nix run github:yerasuu/decanter
```

Packages don't update themselves: install the next release's package over
it. The host needs the same as for the AppImage.

### From source

See [Development](#development).

## First steps

1. On the first start, pick the language and create a profile, choosing
   the folder where its library lives (installs, Proton prefixes and
   decanter's own data go there).
2. In Ajustes > Cuentas y biblioteca (Settings > Accounts and library), add
   a GOG, Amazon Games or Epic Games account: open the store, log in, and
   paste the address (Epic: the code) of the page you land on.
3. Install games from Biblioteca (Library). Updates, versions, DLC, cloud
   saves and the Proton pin are in each game's Propiedades (Properties);
   mods are in its Mods tab.
4. Add other Windows games with Añadir juego (Add game) in Biblioteca.
5. For PS games, use Añadir volcado (Add dump) in the PS section, or drop a
   dump's folder on the window: decanter copies or moves it, as you choose
   each time, into `<root>/psport/games/<name>/`. A dump left loose in that
   folder is put in a folder of its own on the next scan. The port is
   prepared (fetched prebuilt or built) when a game is played.

## Mods

The Mods tab of a GOG, Amazon or Epic game's detail view adds third-party
mods without writing to the install: the game starts from a per-account
play tree. Loose folders and zip, 7z or RAR archives, load
order, DLL overrides under Proton, a per-game "active" switch, update
checks, and mod packs (named lists of mods for one game). Installs come
from three providers:

- **Thunderstore:** no account or key.
- **mod.io:** your own API key (Ajustes > Integraciones); you accept
  mod.io's terms in decanter first.
- **Nexus Mods:** off by default, behind an experimental switch; your own
  personal API key, and downloads through it need a Premium account.

decanter ships no keys; they are kept in the keyring. Installers inside an
archive are never run. Details: [docs/mods.md](docs/mods.md).

## PS section

The titles psport has been seen to run, with their state and what each one does,
are listed in its [compatible games list](https://github.com/yerasuu/psport/blob/develop/docs/en/GAMES.md).

| Title | Status |
|---|---|
| Bloodborne (`CUSA03173`, version 01.09) | Supported. A base dump with a 1.09 update beside it is offered a merge. |
| Other PS4 titles | The state psport lists for the title (playable, experimental, broken, unsupported), with its note; Experimental when the port doesn't list it: it starts with the imports it lacks stubbed, and the log shows how far it gets. |
| Titles that need PS VR (bit 26 of `ATTRIBUTE` in `param.sfo`) | Shown as unsupported; they can't be started. |
| PS5 titles | Run through AnyPS5, converted first. |

Which psport builds a library runs is its channel, set in the PS section's
Ajustes:

- **Release** (default) stays on the tag psport's CI last published and
  runs that release's bundle (`psport-<tag>-x86_64.tar.zst`, checked
  against its published SHA-256 and extracted to
  `<root>/psport/ports/bbport-bundles/<tag>/`) with the host's Vulkan
  drivers and no Nix at all. A release without a bundle is fetched from
  psport's Nix binary cache instead; when that lookup fails too, it builds
  locally and says so.
- **Testing** follows psport's `develop` branch and builds every commit
  locally.

Builds use the host's tools when they can configure the port, and fall
back to decanter's own Nix toolchain (nix-portable when the system has no
Nix) when they can't. A folder with your own dump of the console's system
modules can be set in Ajustes, but no title needs it today: it is only for
comparing against the port's own libraries.

Online play is off by default and set up in the same Ajustes, on psport
builds whose `--list-features` lists `online_module`: the shadNet server
(default `play.seamlesshunt.com:31313`), its WebAPI (empty: the server's
own on port 31315), the community server (default
`http://play.seamlesshunt.com`), the account's Online ID (NPID) and UPnP.
decanter creates no accounts. The password and the optional token go to the
keyring under `shadnet/<NPID>/…`, never to the library. With an Online ID
set, a launch with online play on refuses to start, and says why, when the
keyring can't be read or holds no password for it; without an Online ID the
game plays online without shadNet and needs no keyring. **Probar
conexión** checks the three servers as psport's `scripts/online.py check`
does, only when clicked. Bloodborne's Online tab (Bloodborne only; other
PS4 titles have none) adds BBSC, its seamless
co-op (`PS_BBSC`), and whether BBSC's game server runs on this PC (never,
always, or when the community one doesn't answer: `PS_BBSC_LOCAL_SERVER`),
shown when psport's `--online-overrides` declares the extension. psport's
`run.sh` does the rest: certificates, host overrides and the local server.

Per-title progress and what psport adds: [docs/ps4-ports.md](docs/ps4-ports.md).
What each title imports and what the port still lacks:
[docs/ps4-import-matrix.md](docs/ps4-import-matrix.md).

## Where data lives

Everything decanter stores lives inside the library root (`<root>`), so a
library can be moved or copied with its profiles:

| Path | Contents |
|---|---|
| `<root>/decanter/decanter.db` | Profiles, accounts, game cache, achievements, playtime, collections, settings |
| `<root>/decanter/art/` | Art cache, up to 2 GiB: what was drawn longest ago goes first |
| `<root>/decanter/bin/` | `umu-run` |
| `<root>/decanter/desktop/`, `<root>/decanter/icons/` | Per-game desktop entries and icons |
| `<root>/decanter/mods/<store>/<game>/` | A game's mods, each account's set and play tree |
| `<root>/decanter/thunderstore/`, `modio/`, `nexus/` | Mod provider caches and mod.io's accepted terms |
| `<root>/decanter/runners/raven/` | Raven's nightly (`nightly/`) or its checkout and build, and the programs' prefixes |
| `<root>/decanter/logs/` | Decanter's log and each Proton game's run logs |
| `<root>/psport/` | Everything PS: games, ports, toolchain, settings, mods, logs |
| `<root>/common/`, `<root>/manifests/`, `<root>/compatdata/` | Game files, install manifests, Proton prefixes |
| `<root>/downloading/` | GOG installs in progress |

A library can span several folders, added and removed in Almacenamiento
(Storage), with one as the default for new installs; each game lives whole
in one of them.

Outside the library only what cannot move:

- `~/.config/decanter/libraries.toml`: the known libraries, the active one
  and its last profile. The only pointer decanter needs.
- `~/.local/share/applications/decanter/`: one symlink per game, because
  Plasma only reads its own folders.
- The keyring (service `dev.decanter.Decanter`): the GOG, Amazon Games and
  Epic Games sessions, the SteamGridDB, Nexus Mods and mod.io keys and the
  shadNet password and token. Also Steam's own files, umu's shared runtime,
  and `decanter.lock` in `$XDG_RUNTIME_DIR`.

**Upgrading from 0.2.** The first start of 0.3 copies the old
`~/.local/share/decanter` data into each library, checks it, and only then
writes `libraries.toml`. It waits while another decanter or a game it
started is running, or while a library's disk is missing. The old folder
is left untouched as a backup: older builds keep reading it, deleting
`libraries.toml` returns to it, and Almacenamiento offers to
remove it. Details: [docs/data-in-library.md](docs/data-in-library.md).

## Configuration and CLI

| Option | Effect |
|---|---|
| `--library <root>` | Use this library for one run instead of the active one. Absolute path only. |
| `DECANTER_LIBRARY=<root>` | Same, from the environment. |
| `DECANTER_PS_BINARY_CACHE=<url>` | Another copy of psport's binary cache (`http://` or `file://`). |
| `DECANTER_PS_BUNDLES=<url>` | Another place for psport's release bundles, as `<url>/<tag>/<asset>` (`http://` or `file://`). |

A library that does not exist is reported, never created.

Without a subcommand `decanter` opens the window. The same binary also
runs headless, one GOG account at a time (`--account-id`). On Windows
`decanter.exe` has no console, so run the subcommands through
`decanter-cli.exe`, shipped next to it (it starts `decanter.exe` with the same
arguments and prints its output in the terminal):

| Subcommand | Does |
|---|---|
| `library` | Lists the account's GOG library |
| `install --product-id … --title …` | Installs a game (`--branch`, `--build-id`, `--language`, `--no-wait` optional) |
| `cancel-install --product-id …` | Deletes an unfinished download no other decanter process is running |
| `launch --product-id …` | Launches an installed game, waits, then polls achievements |
| `achievements --product-id …` | Polls achievements without launching |
| `hook-diagnostics --product-id …` | Lists recorded `Galaxy64.dll` hook failures |

The PS section's commands work on the active profile instead:

| Subcommand | Does |
|---|---|
| `ps run --title CUSA… [--timeout SECONDS] [--env PS_NAME=VALUE]…` | Plays a game without the window, as Play does, and records its failures for `ps report` |
| `ps play --title CUSA…` | Plays a game as the window's Play does, for a Steam shortcut or task bar entry; the port must be ready |
| `ps prepare` | Gets a port ready (clone or update, then bundle, CI build or local build), as the PS section does |
| `ps settings …` | Lists, reads, changes, copies, resets, exports and imports a game's own settings |
| `ps report [--title CUSA…] [--print]` | Builds an error report from a recorded failure ([docs/error-reports.md](docs/error-reports.md)) |

`ps run` starts the game with the same port, settings and environment as
Play, writes its whole output to its run log under `<root>/psport/logs/`,
and appends what failed to the profile's failures, where Fallos and
`ps report` read them. It only runs what is ready: a port that is not built
yet, or a PS5 game not converted yet, is reported, never prepared, so it
downloads and builds nothing; online play stays off whatever the settings
say. On Windows it runs `psport.exe` as Play does there, from the folder
picked in PS > Ajustes, else from the Windows build or package in use; with
neither in the library it does not start. `--timeout` asks the game to stop
after that many seconds and kills it 15 seconds later if it is still running;
on Windows Play's own stop already ends its session (the Job Object with every
process in it) after about 10 seconds of requests to close. The run is then a
timeout, not a crash. `--env` passes up to 32 test variables (`PS_` names,
printable ASCII values of at most 256 characters; online variables are
refused). At the end it prints one block: `status` (`clean`, `failure`,
`timeout` or `could not start`), the failures by kind, and the run log's
path inside the library. It exits 0 for a clean run, 1 for a crash, `STOP:`
or bad exit, or a timeout, and 2 when the game could not start.

Language: decanter follows `LC_ALL`, `LC_MESSAGES` or `LANG`, matching one
of the ten languages and English otherwise, unless one is chosen in
Ajustes > General ([docs/i18n.md](docs/i18n.md)). The CLI and everything
decanter writes to disk stay in English.

## Closing a game

While a game decanter started is running, hold Select + Start for two
seconds on any controller, or press Ctrl+Shift+F4 on Plasma (changeable in
System Settings > Shortcuts > Decanter). Decanter warns, and closes the
game five seconds later unless the combination is repeated. It can be
turned off in Ajustes > General.

## Troubleshooting

- **Logs.** Decanter's own log is
  `<root>/decanter/logs/decanter-YYYY-MM-DD.log` (one per UTC day, two weeks
  kept, in English, secrets stripped); the same lines go to stderr. Each
  Proton game's whole output is in the same folder and shown in the
  game's Registro (Log) tab.
- **PS games.** Each job's output (build, conversion, run) is a log under
  `<root>/psport/logs/`, 30 kept per kind and game, shown in the game's
  Registro tab. Fallos (Failures) lists what the port left unimplemented
  on each run, starting with the imports the game actually called.
- **"Library unavailable".** The library in `libraries.toml` or
  `--library` cannot be found. If it is on an external drive, plug it in
  and reopen decanter. If you moved it, press "Buscarla" ("Find it") and
  choose where it is now, or pick another folder. Almacenamiento has the
  same button for a library folder that is missing.
- **"This library needs a newer Decanter".** A newer decanter wrote the
  library's database; this one doesn't touch it. Update from that screen,
  or use another library.
- **"Decanter can't tell where your libraries are".** `libraries.toml` is
  damaged or can't be read. A damaged one is rebuilt, once you confirm,
  from the libraries found on disk, and kept beside it as
  `libraries.toml.damaged-N`; one that can't be read is never touched.
- **Switching or moving a library is refused.** Close running games,
  installs and any other decanter window first.
- **Exported games don't show in Steam.** Steam reads its shortcuts only
  at start; decanter holds the change while Steam is open and offers to
  restart it.
- **A source build won't start with `GLIBC_2.xx' not found`.** The binary
  links against nix's glibc, which can be newer than the host's. Start it
  through nix's loader from inside the shell:

  ```
  nix-shell --run '$(cc -print-file-name=ld-linux-x86-64.so.2) target/debug/decanter'
  ```

## Development

### Layout

| Path | What |
|---|---|
| `app` | The `decanter` binary: GPUI views, CLI, tray, desktop integration; `decanter-cli` (Windows), its console front end |
| `crates/core` | Local state: database, libraries, profiles, accounts, credentials, migration |
| `crates/gog` | GOG client: auth, library, installs, cloud saves, achievements, Steam export |
| `crates/amazon` | Amazon Games client: session, library, manifests, installs, updates |
| `crates/epic` | Epic Games client: session, library, installs, DLC, updates, achievements, cloud saves, offline launch command |
| `crates/galaxy` | The local Galaxy service a game's GOG Galaxy SDK talks to, answered from decanter's data |
| `crates/gog/src/api` | The GOG web API client, one module per GOG host or area (provenance in its `VENDOR.md`) |
| `crates/runtime` | Proton launches through `umu-run` |
| `crates/mods` | Third-party mods: `mod.toml`, per-account sets, folder import, the play tree a modded game starts from |
| `crates/thunderstore`, `crates/modio`, `crates/nexus` | Clients of the three mod providers |
| `crates/modpack` | Mod packs: the pack file, its resolution and plan |
| `crates/nix` | The nix toolchain a build runs in: host tools, the system's nix or nix-portable, pinned nixpkgs, Vulkan validation layer |
| `crates/ps` | PS dumps, port builds and updates, the ports' nix recipes, runs, run logs, failures |
| `crates/report` | Error reports built from an allow-list of fields, shared by decanter and the server |
| `crates/hook` | `Galaxy64.dll` proxy, a Windows cdylib outside the workspace |
| `crates/galaxy-service` | `GalaxyCommunication.exe` stand-in service, a Windows executable outside the workspace |
| `crates/reports-server` | Receives, validates and publishes error reports; outside the workspace, released on its own (AGPL-3.0-or-later) |

UI texts live in `app/locales/`, a folder per language (de, en, es, fr, it,
ja, ko, pt-BR, ru, zh-CN) with one YAML file per area, `<area>.<language>.yml`,
and `_language.<language>.yml` for the language's own name. A language is
added by creating its folder from `en/`: the picker and the system locale
match find it with no Rust change, except CJK fonts. Steps and the check
script: [docs/i18n.md](docs/i18n.md).

### Build

There are two ways to build on Linux.

**With Nix.** `shell.nix` pins everything: the libraries GPUI loads at run time, the
mingw cross toolchain for `crates/hook`, and the TLS and Vulkan setup. CI and releases
use it.

```
nix-shell --run 'cargo run --bin decanter'                    # dev build
nix-shell --run 'cargo build --release'                    # release binary
nix-shell --run 'cargo fmt --all --check'                  # checked by CI
nix-shell --run 'cargo clippy --workspace --all-targets'   # checked by CI
scripts/appimage                                           # target/appimage/Decanter-x86_64.AppImage
```

**With [hpac](https://git.yerasuu.com/yerasuu/hpac)** (homepac), on a SteamOS host without Nix.
Install it, then the two build tools, once:

```
git clone https://git.yerasuu.com/yerasuu/hpac.git && sudo ./hpac/install.py
hpac -S --needed mingw-w64-gcc cmake
```

`scripts/appimage` then notices there is no `nix-shell` and builds through `hpac run` by
itself. For `cargo` commands, set the same environment it does:

```
export RUST_FONTCONFIG_DLOPEN=on CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=/usr/bin/x86_64-w64-mingw32-gcc
hpac run sh -c 'PATH=/usr/bin:$PATH cargo run --bin decanter'
```

It links the host's glibc and libraries, so its AppImage is for trying a change, not for
publishing.

On any other system, the same `cargo` commands need:

- Rust with the `x86_64-pc-windows-gnu` target
  (`rustup target add x86_64-pc-windows-gnu`), a mingw-w64 cross gcc and
  its `libpthread.a`: `crates/gog/build.rs` always cross-compiles the hook
  and fails the build without them.
- `pkg-config` and what GPUI and the keyring load at run time:
  `vulkan-loader`, `wayland`, `libxkbcommon`, the X11/xcb libraries,
  `fontconfig`, `freetype`, `dbus`, `openssl`. `runtimeLibs` in `shell.nix`
  is the exact list.

### Conventions

- `unsafe_code` is forbidden; clippy runs with `all`, `pedantic`,
  `restriction` and `nursery` at warn and a deny list in the workspace
  `Cargo.toml` (no `unwrap`, `expect`, `panic!`). Format with `cargo fmt`
  (`max_width = 120`).
- A fix in decanter's Rust crates comes with a test that fails before it.
  psport takes no tests: a change to PS emulation behaviour comes with a
  hardware test written as OpenOrbis homebrew.
- Branches: `main` (releases, one tag per version), `develop` (integration)
  and `<type>/<id>-<topic>` per task, integrated by rebase and fast-forward.
  Commits follow Conventional Commits (`type(area): subject`) and are
  signed. Enable the commit-msg hook with
  `git config core.hooksPath .githooks`. Full guide:
  [docs/git-workflow.md](docs/git-workflow.md) and
  [docs/git-conventions.md](docs/git-conventions.md).
- Versions are derived from the commits in the range (below 1.0, a
  breaking change bumps `y` in `0.y.z`). Each version's notes are written
  first in `tag-changelog/vX.Y.Z.md`; the build fails without the file for
  the current version, and CI publishes it with the AppImage when a `v*`
  tag is pushed. [CHANGELOG.md](CHANGELOG.md) gathers them all.
  Both are written for people who use decanter.

## Related projects

- [psport](https://github.com/yerasuu/psport): the PS4 compatibility layer
  decanter builds and runs, derived from
  [bbport](https://github.com/deadinside28/bloodborne_pc).
- [AnyPS5](https://github.com/boykopovar/AnyPS5): runs PS5 dumps.
- [gogapi-rs](https://git.sr.ht/~nicohman/gogapi-rs): the GOG web API client in
  `crates/gog/src/api` was first based on gogapi-rs, gog 0.5.0, by nicohman,
  and was later rewritten: see `crates/gog/src/api/VENDOR.md`.
- [umu-launcher](https://github.com/Open-Wine-Components/umu-launcher):
  runs Proton outside Steam.

## License

Decanter is free software under the GNU General Public License, version 3
or (at your option) any later version: see [LICENSE](LICENSE). The ports it
builds and runs keep their own licenses, and so do the components
incorporated here: see [LICENSES.md](LICENSES.md).
