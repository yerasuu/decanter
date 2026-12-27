# Raven (experimental)

[Raven](https://useraven.org) ([mirkobrombin/raven](https://github.com/mirkobrombin/raven)) is an
early-stage runtime that runs Windows programs on Linux without Wine. decanter offers it as an optional,
experimental section for Windows executables (decision #1069), separate from the library's games, which keep
running under Proton through umu-run. Nothing about Raven is downloaded or built until the player asks for it.

## Switching it on

Ajustes → Avanzado → «Raven (experimental)» → «Mostrar la sección Raven» (setting `raven_enabled` in the
library's database, off by default). With it on, the top bar shows a «Raven» section, marked as being tested.
The section exists only where `Feature::Raven` is offered: Linux on x86_64. The Windows and macOS builds of
decanter show no section (Windows runs Windows programs itself); the same runner interface answers
`Status::Unsupported` there.

## Channels

The section's «Canal de Raven» card chooses, per library, which Raven runs, as the PS section's Ajustes chooses
psport's: setting `raven_channel` in the library's database (`release` or `testing`; absent is Release), read and
written off the UI thread through `RavenChannel::active` and `RavenChannel::save` (`crates/runtime/src/runner.rs`).
The runner interface (`status`, `confirm`, `prepare`, `update`, `remove`, `log_path`, `raven_launch`) answers for the
active channel: «Eliminar» removes what that channel installed and leaves the other's files alone. The channel
cannot be changed while a build, a download or a removal runs.

- **Nightly (Release, the default).** The build Raven's own CI publishes, downloaded and run as it is published: no
  compilation, no nix toolchain, no decanter patch ([Patches](#patches) apply only to Testing). See
  [Nightly](#nightly-release).
- **Pruebas (Testing).** Built in the library from `RAVEN_COMMIT` (or from the newest commit of its branch), with
  decanter's patch, as described in [Building](#building-testing).

## Nightly (Release)

Raven's repository keeps a rolling prerelease under the tag `nightly`
([releases](https://github.com/mirkobrombin/raven/releases/tag/nightly)), rebuilt from `main` every night and
republished under the same tag; its body says "Built from main at <sha>". decanter takes two of its assets:

| Asset | What |
| --- | --- |
| `raven-nightly-linux-x86_64.tar.gz` | The runtime for Linux x86_64, about 40 MB (113 MB unpacked, 385 files on 2026-11-26) |
| `SHA256SUMS` | `sha256sum` lines for that tarball and for `raven-nightly-source.tar.gz`, the corresponding source, written as `./<asset>` |

«Descargar…» first asks for confirmation (what is downloaded, from `github.com/mirkobrombin/raven`, its size, that
nothing is compiled or fetched from Microsoft, and that the nightly is rebuilt every night and may be unstable).
Release records no confirmation of its own: like any runner release, the download is from the project itself and is
checked against the hash that release publishes. On «Descargar» (and on «Actualizar» once a nightly is there),
`nightly::update` (`crates/runtime/src/os/linux/raven/nightly.rs`):

1. takes the nightly folder's lock and removes what a download a crash cut short left (names starting with `.`);
2. downloads `SHA256SUMS` anew (never cached, since every rebuild changes it; at most 64 KiB, redirects only to
   GitHub's release storage over HTTPS) and takes the SHA-256 it lists for the tarball; a release without it, or
   without that line, is an error shown in the section;
3. if a revision already here came from a tarball with that SHA-256 (its `.decanter-downloaded` marker), downloads
   nothing and keeps it;
4. otherwise streams the tarball (capped at 512 MiB) and checks its SHA-256 against `SHA256SUMS` before anything is
   unpacked; a mismatch is an error (the nightly may have been rebuilt between the two downloads);
5. lists the tarball and refuses it unless every name is plain (no absolute path, no `.` or `..` component, no
   control character or backslash) and it holds at most 4096 entries; extracts it with the host's `tar`
   (`--no-same-owner`) into a staging folder, then walks what landed and refuses links that resolve outside it,
   special files, and more than 1 GiB unpacked or a file above 256 MiB (`crates/runtime/src/os/linux/archive.rs`,
   shared with GE-Proton's install);
6. requires `runtime/raven`, reads the `revision` field of the top-level `BUILD-INFO.json` (at most 16 MiB) and holds
   it to a full 40-character commit id, since it names the folder;
7. writes `.decanter-downloaded` (the tarball's SHA-256) and moves the staging folder into place as
   `<revision>/` with one rename, so a revision is there whole or not at all;
8. only then removes the revision it replaces.

Cancelling drops the download and removes its tarball and staging folder; the revision in use stays. The tarball is
self-contained: `runtime/raven` (a launcher), `runtime/raven-runtime`, `runtime/raven-bootstrap`, the guest
components and DLLs for both widths (`x86/`), Raven's full build's extras that decanter's own build does not make
(`mscoree.dll`, ICU, `l_intl.nls`, the Direct3D DLLs with `LICENSES/DXVK.txt`), the fonts, `SOURCE.txt`,
`LICENSES/`, `LICENSES.md` and `notices/`. `runtime/raven` (a 76 KB launcher) needs only the host's libc and
libstdc++; `runtime/raven-runtime` links the host's system libraries (FreeType, zlib, libpng, pixman, Wayland,
xkbcommon, xcb, Vulkan, EGL and GL), as `ldd` lists them for the nightly of 2026-11-26 (revision
6eca23bd06). A program runs as in [Programs](#programs), with `runtime/raven` started directly: on 2026-11-26 that
nightly ran a 64-bit console program (`printf`, `stderr`, exit status 7) with all its output and its exit status.

## Building (Testing)

«Construir…» first asks for confirmation, saying what is downloaded and how much it takes, and that downloading
Microsoft's root certificates accepts Microsoft's PKI Services Relying Party Agreement, linked under the text (see
[What the root certificates download](#what-the-root-certificates-download)). On «Descargar y construir» decanter:

1. records the confirmation (`runner::confirm`), which the build requires;
2. clones `github.com/mirkobrombin/raven` shallow at the pinned commit (`RAVEN_COMMIT` in
   `crates/runtime/src/runner.rs`, db2fa95c93871cd2f0d48fc541997c7593f50d82, Raven's `main` on 2026-11-26,
   decisions #1655 and #1745) and checks that the checked-out commit is that one;
3. applies decanter's patch to Raven's sources (`git apply`, see [Patches](#patches)), only at that commit, and
   fails the build if it does not apply;
4. enters Raven's own nix environment (`crates/runtime/src/os/linux/raven/raven.nix`, through `decanter-nix`:
   the host's tools when they cover it, else the system's nix, else nix-portable): CMake, Ninja, Python 3,
   the host gcc and g++ (pinned in `CC`/`CXX`, since the MinGW compiler's setup hook would otherwise take
   them), pkg-config, libffi, Wayland and wayland-protocols, xkbcommon, pixman, FreeType, libpng, OpenSSL and
   Cargo and rustc (since db2fa95c93 CMake requires `cargo`, for `native/peparse` and `native/waits`, which have no
   dependencies, so nothing is downloaded), the MinGW compilers for both widths, `x86_64-w64-mingw32-gcc` and `i686-w64-mingw32-gcc` (with their
   `windres`, `nm` and `dlltool`), and for the installer components GNU Bison (only `provision-installer.py`'s
   tool check asks for it), GNU patch and `widl`. nixpkgs has `widl` only inside Wine (1.6 GiB with its
   closure), so the recipe builds it from `mingw-w64-tools/widl` of the mingw-w64 14.0.0 release its MinGW
   headers come from (the same source tarball, pinned by nixpkgs' hash, about 20 s), with that release's IDL
   files and installed headers in `share/widl/include/`: not in `include/`, which the shell would put in the host
   gcc's search path. For GDI text it adds Clang 21.1.8 (`provision-text.py` checks for `clang` and `clang++`, and
   the Skia arguments it pins name them as compilers), GN (Skia's build generator) and Python's fontTools 4.63.0,
   with which `provision-text.py` derives Raven's dialog faces; all three from the pinned nixpkgs;
5. runs Raven's provisioning scripts (`COMPILE` in `crates/runtime/src/os/linux/raven/build.rs`), into
   `components/` of the checkout: `provision-rtl.py` (`raven-rtl.dll`, the guest RTL every heap call goes to),
   `provision-controls.py` (the common controls, `raven-user32.dll`, `raven-shell.dll`, DirectWrite, Direct2D,
   `ucrtbase.dll` and Raven's `control.exe`, `regedit.exe`, `dism.exe`, file picker and host bridge),
   `provision-controls.py --arch x86` (the same for 32-bit programs, without the C runtime), and
   `provision-installer.py` and `provision-installer.py --arch x86` (into `installer/` and `installer32/`): the
   Windows Installer engine and what installers lean on, `msi.dll`, `msiexec.exe`, `cabinet.dll`, `sxs.dll`,
   `rpcrt4.dll`, `raven-storage.dll`, `msxml3.dll`, `xmllite.dll`, `atl100.dll`, `oleaut32.dll`, `propsys.dll`,
   `mlang.dll`, `windowscodecs.dll`, `libjpeg.dll`, `libtiff.dll`, `gdiplus.dll`, `urlmon.dll`, `riched20.dll`,
   `msftedit.dll`, `msvfw32.dll`, `advpack.dll`, `raven-setupapi.dll`, `raven-appx.dll`, `mspatcha.dll`,
   `vbscript.dll`, `jscript.dll`, `scrrun.dll` and `wshom.ocx`. The first three download nothing; the installer
   script downloads five upstream releases (below), checks each against the SHA-256 it pins, applies Raven's two
   libxml2 patches (`native/guest/raven-installer/patches/libxml2/`) and writes `provenance.json` with the hashes
   of everything it used and built. All of it is MinGW `gcc`, `windres`, `dlltool` and `widl` over Raven's own
   MIT sources under `native/guest/` and those releases. Then `provision-roots.py` (into `roots/`, see
   [What the root certificates download](#what-the-root-certificates-download)), which downloads Microsoft's four
   code signing roots and keeps each only if its SHA-256 is the one it pins. Then GDI text, into
   `components/text/` (see [What the text layer downloads](#what-the-text-layer-downloads)):
   `provision-text.py --fonts-only` (the Liberation fonts and Raven Sans, its dialog face derived from DejaVu Sans
   Condensed, both checked by hash), then Skia, the way that script builds it but with the toolchain's tools: a shallow fetch of `SKIA_REPOSITORY` at `SKIA_COMMIT`,
   checked to be that commit, `args.gn` written from the script's `SKIA_ARGUMENTS` (all three read from the
   script, so a newer Raven brings its own), `gn gen` and `ninja skia`, a CPU-only `libskia.a` with FreeType from
   nix. The script's own Skia step is not run: it calls Skia's `tools/git-sync-deps`, which clones every one of
   Skia's 48 git dependencies (ANGLE, Dawn, SwiftShader, ICU, Perfetto and the rest) and installs the Emscripten SDK
   4.0.7, and `bin/fetch-gn` and `bin/fetch-ninja`, which download `gn` and `ninja` binaries from
   `chrome-infra-packages.appspot.com` by tag with no digest checked. With the arguments Raven pins Skia needs none
   of those dependencies (the build reads nothing under `third_party/externals/`);
6. configures with `-DRAVEN_RTL_COMPONENT_PATH`, `-DRAVEN_CONTROLS_COMPONENT_DIR`,
   `-DRAVEN_CONTROLS32_COMPONENT_DIR`, `-DRAVEN_INSTALLER_COMPONENT_DIR`, `-DRAVEN_INSTALLER32_COMPONENT_DIR` and
   `-DRAVEN_ROOT_CERTIFICATE_DIRECTORY`, so CMake copies the components beside `raven` (the 32-bit ones into
   `build/native/x86/`, the roots into `build/native/roots/`, where `nt/authenticode.cpp` reads them), and with
   `-DRAVEN_SKIA_SOURCE`, `-DRAVEN_SKIA_LIBRARY` and `-DRAVEN_FONT_DIRECTORY`, so `native/CMakeLists.txt` checks the
   three Liberation fonts against its own hashes and compiles the GDI text layer (`desktop/text.cpp`,
   `graphics/text.cpp`, Skia's path operations) into `raven`, the font folder's absolute path compiled in; and builds
   `ninja -k 0 native/raven x86_ucrt_component installer_components_64 installer_components_32 root_certificates`:
   the runtime, the 32-bit C runtime, `ucrtbase32.dll`, and the copies of the installer components and the roots,
   none of which `native/raven` depends on. Raven's full default build adds its test programs: at the pin it builds
   (533 steps) but takes 7.3 GB;
7. marks the build finished with one rename of its marker, after every step passed.

Progress (sources, tools download, configure, Ninja's steps) shows in the section, with «Cancelar»: it drops the
build, kills its process group and removes the folder. A failed build shows its error and the end of its log.
«Eliminar» removes the build, its toolchain, the log and the confirmation; the programs added stay.

Measured in the feasibility spike (#1067): configure about 23 s (CMake downloads Notepad++, SQLite and BusyBox
by hash), the runtime about 3 minutes, a 139 MB `raven` binary; a full build folder of all targets took 5.2 GB.
At the current pin, on a 32-thread machine with the host's nix: configure about 21 s, the runtime about 26 s, a
137 MB `raven` binary and a 613 MB build folder (the runtime target only); `native/raven` now also builds Raven's own
`cmd.exe` and its command-line tools, and needs OpenSSL for its crypto code.
At 82f124e2fb, same machine, from an empty checkout: the provisioning about 50 s (the RTL 1 s, the 64-bit controls
32 s, the 32-bit ones 16 s), configure about 26 s, the runtime about 46 s (231 steps), 118 s in all; a 185 MB
`raven` binary, a 808 MB build folder and 11 MB of components (855 MB for the checkout). The download: the shallow
clone about 7 MB, CMake's hash-pinned test data (Notepad++, SQLite, BusyBox) about 15 MB, and from nix's binary
cache the i686 MinGW toolchain besides what the previous pin used (about 630 MB in the store).
With the installer components (2026-11-12, same machine, from an empty checkout, 386 s in all): `widl` built and
the shell entered about 20 s, the RTL and controls about 46 s, the 64-bit installer components 152 s and the 32-bit
ones 95 s (the script compiles mostly one file at a time), configure 26 s, the runtime 47 s (288 steps). A 185 MB
`raven` binary, an 828 MB build folder and 258 MB of components (124 MB per width under `installer/` and
`installer32/`, mostly the unpacked upstream sources and objects; the components themselves are about 10 MB
per width), 1.1 GB for the checkout. Downloaded besides the above: the five upstream releases, about 11 MB; the
mingw-w64 14.0.0 source tarball, 11 MB, from nix's binary cache or the project's SourceForge downloads, checked
against nixpkgs' hash; Bison and patch from nix's binary cache; `widl` adds 19 MB to the store.
With GDI text (2026-11-12, same machine, from an empty checkout, 407 s in all): the fonts 4 s, the Skia fetch 6 s,
Skia's 511 steps 21 s, configure 28 s, the runtime 51 s (324 steps). A 199 MB `raven` binary, an 876 MB build
folder and 581 MB of components, 323 MB of them under `text/` (Skia's source 291 MB, 78 MB of it its shallow
`.git`; `libskia.a` and its objects 23 MB; the fonts 2.4 MB; the two archives 7 MB), 1.5 GB for the checkout.
Downloaded besides the above: the two font archives, 7 MB; Skia's shallow fetch, about 78 MB; from nix's binary
cache Clang, compiler-rt, GN and fontTools, about 153 MB compressed, 985 MB in the store (Clang's libraries
833 MB). Well inside what the default build can carry, so it is part of it rather than an extra step.
With the root certificates (2026-11-13, same machine, from an empty checkout, 415 s in all, the same steps as
above plus `provision-roots.py`, under a second): four certificates, 5.5 KB, copied into `build/native/roots/`, and
configure no longer warns that `RAVEN_ROOT_CERTIFICATE_DIRECTORY` is not set.

### What the text layer downloads

`provision-text.py` at the pin fetches the two font archives, and decanter fetches Skia at the commit the script
pins; nothing else. The hashes were also checked on 2026-11-12 against what each source publishes:

| What | URL | Pin | Checked against | Licence |
| --- | --- | --- | --- | --- |
| Liberation fonts 2.1.5 (Ubuntu's `fonts-liberation` 1:2.1.5-3build1) | `http://archive.ubuntu.com/ubuntu/pool/main/f/fonts-liberation/fonts-liberation_2.1.5-3build1_all.deb` | SHA-256 `47f156bc945cfc69cf2f2a0c19b8c82b67a685738d3846673462de6a73266e1b`; then each of the three `-Regular.ttf` faces by its own SHA-256 (also checked by Raven's CMake) | the `Packages` index of Ubuntu 26.04 (`resolute`, main, amd64) lists this SHA-256; that index's SHA-256 is in the suite's `InRelease`, signed by the Ubuntu Archive Automatic Signing Key (2018), `F6ECB3762474EDA9D21B7022871920D1991BC93C` | SIL OFL 1.1 (the package's `copyright`; [Liberation fonts](https://github.com/liberationfonts/liberation-fonts)) |
| DejaVu fonts 2.37 | `https://github.com/dejavu-fonts/dejavu-fonts/releases/download/version_2_37/dejavu-fonts-ttf-2.37.tar.bz2` (the same asset through `api.github.com` as a second address) | SHA-256 `fa9ca4d13871dd122f61258a80d01751d603b4d3ee14095d65453b4e846e17d7` | the GitHub release publishes no digest; the copy on the project's [SourceForge downloads](https://sourceforge.net/projects/dejavu/files/dejavu/2.37/) has the same SHA-256 and matches the SHA-1 (`7fa15e7b9676fc3915338c41e76ad454c344fff5`) and MD5 SourceForge lists | Bitstream Vera Fonts licence and Arev Fonts licence, DejaVu's changes public domain (its `LICENSE`, copied beside Raven Sans as `RavenSans-LICENSE.txt`) |
| Skia | `https://skia.googlesource.com/skia.git` | commit `a21aae83d6e4e3da284100a30f0a5eafc443b60f` (`SKIA_COMMIT`), fetched by id, so git checks every object against it | Skia's own repository | BSD-3-Clause (its `LICENSE`) |

The fonts are not modified except Raven Sans, which `provision-text.py` derives from DejaVu Sans Condensed (narrower
advances, Tahoma's vertical metrics) and renames, as the Bitstream Vera and Arev terms ask of a modified font. The
Liberation archive comes from Ubuntu's archive rather than the project's GitHub releases because that is what Raven
pins. The build tools come from the pinned nixpkgs: Clang 21.1.8 (Apache-2.0 WITH LLVM-exception), GN
(BSD-3-Clause), fontTools 4.63.0 (MIT) and FreeType 2.14.3, which Skia links (FreeType License or GPL-2.0).

### What the root certificates download

`provision-roots.py` at the pin fetches these four certificates and nothing else, over plain HTTP from Microsoft's
own server, and writes each to `components/roots/` only if the SHA-256 of its DER bytes is the one in its `ROOTS`
table (a certificate already there is fetched again unless it matches); a mismatch fails the build. Without them an
installer that checks a Microsoft signature (WiX Burn bundles, the .NET and Visual C++ redistributables) fails with
`0x800b010a`. Checked on 2026-11-13: the SHA-256 values match what Microsoft's server serves, and the SHA-1
thumbprints of the 2010 and 2011 roots match the ones Microsoft's
[PKI repository](https://www.microsoft.com/pkiops/docs/repository.htm) lists; the two older roots (which expired in 2020
and 2021) are not on that page.

| Certificate | URL | SHA-256 | SHA-1 thumbprint |
| --- | --- | --- | --- |
| Microsoft Root Authority | `http://www.microsoft.com/pki/certs/MicrosoftRootAuthority.crt` | `f38406e540d7a9d90cb4a9479299640ffb6df9e224ecc7a01c0d9558d8dad77d` | `A43489159A520F0D93D032CCAF37E7FE20A8B419` |
| Microsoft Root Certificate Authority | `http://www.microsoft.com/pki/certs/MicrosoftRootCert.crt` | `885de64c340e3ea70658f01e1145f957fcda27aabeea1ab9faa9fdb0102d4077` | `CDD4EEAE6000AC7F40C3802C171E30148030C072` |
| Microsoft Root Certificate Authority 2010 | `http://www.microsoft.com/pki/certs/MicRooCerAut_2010-06-23.crt` | `df545bf919a2439c36983b54cdfc903dfa4f37d3996d8d84b4c31eec6f3c163e` | `3B1EFD3A66EA28B16697394703A72CA340A05BD5` |
| Microsoft Root Certificate Authority 2011 | `http://www.microsoft.com/pki/certs/MicRooCerAut2011_2011_03_22.crt` | `847df6a78497943f27fc72eb93f9a637320a02b561d0a91b09e87a7807ed7c61` | `8F43288AD272F3103B6FB1428485EA3014C0BCFE` |

The certificates are public, but Microsoft's PKI repository puts every download under its
[Relying Party Agreement](https://www.microsoft.com/pkiops/Docs/Content/policy/MSRelyingPartyAgreement2018.pdf):
"By submitting any query to, or otherwise by downloading, accessing, using, or relying on any aspect of, the
Microsoft PKI, you are deemed to have accepted all terms of this Agreement", a contract between the person and
Microsoft with relying-party duties (checking revocation, reading the CPS). The owner accepted it and chose to
build the roots (#1657, #1687), so the confirmation says that building accepts it and links it: the player who
presses «Descargar y construir» becomes a party to it.

### What is not built yet

- DXVK 3.1.1 and vkd3d-proton 3.1 (`provision-graphics.py`). At the pin `RAVEN_DXVK_PE64_DIR`, `RAVEN_DXVK_PE32_DIR`
  and `RAVEN_VKD3D_PE64_DIR` only add CTest tests; a program finds its Direct3D DLLs through `RAVEN_D3D_DIRECTORY`
  or beside `raven` (`native/main.cpp`, `nt/x86_loader.cpp`), and both widths use the same file names, so using them
  is a launch change (the directory of the program's width), not a build step.

### What the installer components download

`provision-installer.py` at the pin fetches these and nothing else; each archive is checked against the SHA-256
in its `UPSTREAM` table before it is unpacked, kept in the component folder as `NAME-VERSION-source.tar.*`, and its
licence notices copied to `licenses/`. The hashes below were also checked on 2026-11-12 against what each project
publishes:

| Library | URL | SHA-256 | Checked against | Licence |
| --- | --- | --- | --- | --- |
| zlib 1.3.1 | `https://zlib.net/fossils/zlib-1.3.1.tar.gz` | `9a93b2b7dfdac77ceba5a558a580e74667dd6fede4585b91eefb60f03b72df23` | Mark Adler's GPG signature (key `5ED46A6721D365587791E2AA783FCD8E58BCAFBA`) of the [v1.3.1 release](https://github.com/madler/zlib/releases/tag/v1.3.1), byte-identical | [zlib License](https://zlib.net/zlib_license.html) |
| libjpeg 10 (IJG) | `https://www.ijg.org/files/jpegsrc.v10.tar.gz` | `8b9eaa13242690ebd03e1728ab1edf97a81a78ed6e83624d493655f31ac95ab5` | the [IJG](https://www.ijg.org/) publishes no checksum or signature: only that its own server serves this file | IJG License (its `README`, "LEGAL ISSUES") |
| LibTIFF 4.7.1 | `https://download.osgeo.org/libtiff/tiff-4.7.1.tar.gz` | `f698d94f3103da8ca7438d84e0344e453fe0ba3b7486e04c5bf7a9a3fabe9b69` | Even Rouault's GPG signature (`tiff-4.7.1.tar.gz.sig`, key `B1FA7D81EEB8E66399178B9733EBBFC47B3DD87D`) | [libtiff License](https://libtiff.gitlab.io/libtiff/project/license.html) |
| libxml2 2.12.8 | `https://download.gnome.org/sources/libxml2/2.12/libxml2-2.12.8.tar.xz` | `43ad877b018bc63deb2468d71f95219c2fac196876ef36d1bee51d226173ec93` | GNOME's `libxml2-2.12.8.sha256sum` | MIT (its `Copyright`) |
| libxslt 1.1.42 | `https://download.gnome.org/sources/libxslt/1.1/libxslt-1.1.42.tar.xz` | `85ca62cac0d41fc77d3f6033da9df6fd73d20ea2fc18b0a3609ffb4110e1baeb` | GNOME's `libxslt-1.1.42.sha256sum` | MIT (its `Copyright`) |

No Microsoft binary is downloaded: the libraries the components link against are MinGW-w64's import libraries.
The build tools come from the pinned nixpkgs: `widl` from mingw-w64 14.0.0 (LGPL-2.1-or-later, Wine's code; the
IDL files and headers under mingw-w64's ZPL-2.1 and their own notices), GNU Bison 3.8.2 and GNU patch 2.8
(GPL-3.0-or-later).

## Programs

«Ejecutar un instalador…» ([Running an installer](#running-an-installer)), «Añadir…» (a file picker) or dropping files on the section adds Windows programs (a PE executable, read by
`app/src/external/probe`, never run, changed or moved). Dropped anywhere else in the window, a program is still
added as an external game of the library ([drop-executable.md](drop-executable.md)). Each program has
«Ejecutar»/«Detener», «Quitar» (its manifest, its prefix and the `.apps`, `.layers` and `.snapshots` folders beside it), «Registro», the log of its last run, and «Acceso a su carpeta»
([Its folder](#its-folder)); a run that fails shows the end of its output under the program.

A program runs through the launch interface's `raven` kind (`app/src/launch/raven.rs`): Raven, as a Linux
program whose session is named by the program's prefix, so Detener and closing decanter reach it like any other
game. On Release it is the nightly's `runtime/raven`, started directly; on Testing, the build's
`build/native/raven`, started from the toolchain that built it. The command (`options` in
`crates/runtime/src/os/linux/raven/mod.rs`, the same for both) is the one Raven's README gives, checked against
`native/main.cpp` at the pin, which reads the options in this order:

```sh
RAVEN_WARM=0 RAVEN_PREFIX=<prefix> raven --run-process --execution=native --timeout-ms=86400000 [--desktop=wayland] \
    --stdio=inherit --grant-read=<file or folder> | --grant-write=<folder> <prefix>/drive_c/launch/program.exe
```

The process starts in the prefix (its working directory): the guest starts in `C:\` whatever it is, and the program's
own folder is not held, which would keep a removable drive from being unmounted. The program is
`<prefix>/drive_c/launch/program.exe` or, with «Lectura y escritura», its own path ([Its folder](#its-folder)).

- `RAVEN_PREFIX` is the only way Raven is told its prefix (its `C:` drive, `registry.dat`, fonts); Raven creates
  it on the first run.
- `RAVEN_WARM=0`: after a start Raven leaves a warm host listening for 10 s (`RAVEN_WARM_SECONDS`) so that the next
  start of the same program is forked from it (54 ms instead of 1.4 s measured on the nightly). The host carries
  `DECANTER_SESSION`, which `Prefix::wait_until_idle` waits on, so the program would show as running for about 10 s
  after it exited. decanter turns it off.
- `--timeout-ms`: without it Raven kills the program after 5 s (`native entry timed out`); 86400000 (24 h) is the
  longest it takes, and what it gives a console program started from a terminal.
- `--stdio=inherit`: without a terminal Raven keeps a console program's output to itself and prints only
  `Native process exited with status N`; with it the output reaches the run's log. The program's exit status is
  Raven's.
- `--desktop=wayland` only when `WAYLAND_DISPLAY` is set; Raven connects to Wayland only once the program shows
  a window. The recipe builds no X11 desktop (no libxcb), so on X11 alone a window has nowhere to go and the log
  says so. The nightly does have one (`--desktop=x11` in its usage), which decanter does not ask for yet.

A failed run that ends on Raven's `missing PE module: X` or `unimplemented native API X` also says, in the
player's language, which library or function stopped it.

### Its folder

Raven's sandbox lets a program reach of the host only its prefix, what it is granted at launch, what the person picks
in Raven's file dialog and what the prefix's `sandbox.conf` grants. Started from the host, Raven grants the program
the folder of the path it was given, read and write, unless that folder is inside the prefix, and takes that folder
from the path as given, without resolving symlinks (`native/main.cpp` at the pin, lines 408-440): a program dropped
from a large folder (a sync folder, `~/Downloads`) could otherwise change all of it. So decanter starts it through a
symlink inside its prefix, `<prefix>/drive_c/launch/<file name of the .exe>` pointing at the program's file, which
the guest sees as `C:\launch\<name>.exe` (`crates/runtime/src/os/linux/raven/link.rs`). Tried on 2026-11-27 with the
nightly `6eca23bd06`: through the link the program runs and every open of its own folder through `Z:` is refused
(and noted in the prefix's `sandbox.log`); with no grant at all Raven cannot open the link's target and exits 1 without a word (tried on 2026-11-27), which is why the executable alone is granted read; with `--grant-read=` its folder, it reads it and is still refused writing.

The link is made anew right before each start: neither `drive_c` nor `launch` may be a symlink, the file name must be
a plain one (no `/`, `\`, NUL, `.` or `..`) and the program's path absolute, and only a symlink at that name is
removed; anything else there stops the start with an error, untouched.

Each program's row has «Acceso a su carpeta» (`FolderGrant` in its manifest, absent for none; a manifest from before
the setting, or with a value decanter does not know, reads as none), applied from its next start:

| Value | How it starts |
| --- | --- |
| «Ninguno» (default) | through the link with `--grant-read=<its .exe>`: only the file, nothing else of its folder |
| «Lectura» | through the link with `--grant-read=<its folder>`: it reads its folder through `Z:\<its folder>` |
| «Lectura y escritura» | from its own path with `--grant-write=<its folder>`, as Raven starts it on its own: its folder read and write |

Through the link Raven also looks for the program's DLLs, and the program for the files beside it
(`GetModuleFileName`), in `C:\launch\`, not in its real folder; so «Lectura» reaches its folder only by its `Z:`
path, and a portable program that loads DLLs or data from beside itself needs «Lectura y escritura», which starts it
from its own path. The setting lives in the manifest, outside the prefix, since the program can write anything in its
prefix.

## Running an installer

«Ejecutar un instalador…» takes a `.exe` (checked as a PE program). `.msi` packages are refused: the runtime ships
`msiexec.exe`, but Raven's `--run-process` takes a PE program and running a package through it has not been tried.
The player confirms and picks what the installer may do with its own folder, «Lectura» (default) or «Lectura y
escritura» ([Its folder](#its-folder)); with «Lectura» it starts through the link in `C:\launch`, so one that looks
for files beside itself (`setup-1.bin`, `data.cab`) needs the second.

It runs as a program does, in a new prefix, with its output as a run of that id and «Detener» stopping the prefix.
`runners/raven/installs/<profile>/<id>` records it until the player picks the installed program or deletes the
installation; only a folder with a record is ever deleted, after asking, except one nothing was written to. The
programs offered are the `.exe` files under `drive_c` but for `windows/`, `launch/`, `AppData/Local/Temp` and
uninstallers and redistributables, with no link followed and the search bounded in depth, entries and results
(`app/src/raven/installer.rs`). Whether an installer makes Raven put files elsewhere (`<prefix>.apps`,
`<prefix>.layers`) has not been observed; those are not searched.

The picked program keeps the prefix. It starts from its own path with no `--grant-` option, after checking that the
path does not lead out of the prefix; if the library moved, its path is found again under the new prefix. «Quitar»
on it asks first, since it deletes the installation.

## Where its files live

Everything is inside the active library (docs/data-in-library.md):

| Path | What |
| --- | --- |
| `<library>/decanter/runners/raven/nightly/<revision>/` | Release: the nightly built from that commit, as published (`runtime/raven`), with `.decanter-downloaded` (its tarball's SHA-256) once in place |
| `<library>/decanter/runners/raven/<commit>/` | The checkout and its build tree (`build/native/raven`), with `.decanter-built` once finished |
| `<library>/decanter/runners/raven/<commit>/components/` | The guest components the provisioning scripts compiled, copied by CMake beside `build/native/raven` |
| `<library>/decanter/runners/raven/<commit>/components/roots/` | Microsoft's root certificates, copied by CMake into `build/native/roots/`, which `raven` reads when it checks a signature |
| `<library>/decanter/runners/raven/<commit>/components/text/` | Skia's checkout and `cpu-fonts/libskia.a`, the font archives and `fonts/`, which `raven` reads at run time |
| `<library>/decanter/runners/raven/toolchain/` | Raven's nix environment files, host marker and, if used, nix-portable and its store |
| `<library>/decanter/runners/raven/build.log` | The last build's output |
| `<library>/decanter/runners/raven/confirmed` | The commit the player confirmed |
| `<library>/decanter/runners/raven/installs/<profile>/<id>` | An installation whose program is not picked yet: the installer's path ([Running an installer](#running-an-installer)) |
| `<library>/decanter/runners/raven/manifests/<profile>/` | One manifest per program, in the external games' format (the same code writes a `libraryfolders.vdf` beside `manifests/`) |
| `<library>/decanter/runners/raven/prefixes/<id>/` | Each program's Raven prefix |
| `<library>/decanter/runners/raven/prefixes/<id>/drive_c/launch/<name>.exe` | The symlink to the program's file it is started through ([Its folder](#its-folder)) |

«Quitar» removes the prefix with `std::fs::remove_dir_all`, which does not follow symbolic links and removes the link
itself ([`std::fs::remove_dir_all`](https://doc.rust-lang.org/1.98.0/std/fs/fn.remove_dir_all.html), Rust 1.98, the
toolchain the build uses), so the program's own file stays where it is.

## What runs and what does not yet

At db2fa95c93 (2026-11-26, task #1746), from an empty checkout with decanter's recipe and `x86-crt.patch` (it still
applies cleanly): the provisioning, then Skia, configure and 348 Ninja steps, 7 min in all, `native/raven` now a
944 KB launcher beside `raven-runtime`. A console program (`printf` with `%zu`, `fprintf(stderr)`, `malloc`/`free`,
exit status 7), built for x86_64 and i686 against `msvcrt` and against `ucrtbase`, prints all its output and exits 7 in
all four. The measurements below are those of 82f124e2fb.

Measured on 2026-11-12 with decanter's build steps at 82f124e2fb (a scratch build outside the library), console
programs only, no window, compiled with nixpkgs' MinGW GCC 16.2.0 and run with the command above:

| Program | x86_64 | i686 |
| --- | --- | --- |
| `printf`, `puts`, `fprintf(stderr)`, `malloc`/`calloc`/`free`, `HeapAlloc` on `GetProcessHeap`, exit status 7, importing `msvcrt.dll` (MinGW's default) | Runs: all its output, exit 7, about 50 ms | Runs: all its output, exit 7 (without the patch only `puts` and `WriteFile` reached the output) |
| the same with `-mcrtdll=ucrt` (imports `api-ms-win-crt-*`) | Runs: all its output, exit 7 | Runs: all its output, exit 7, about 230 ms (without the patch `%zu` printed 8 bytes of the stack) |
| `InitCommonControls` and `InitCommonControlsEx`, then `CreateProcessA` of one of the above, waited, its exit status read | Runs, the child's output and exit status 7 | Runs, a 32-bit or 64-bit child alike |
| GDI text on a memory DC, no window (`CreateCompatibleDC(NULL)`): `EnumFontFamiliesExA`, `CreateFontIndirectA` (Tahoma, 16 px), `GetTextExtentPoint32A` and `W`, `GetTextMetricsA`, `GetTextFaceW`, `CreateFontW` (Courier New), `TextOutA` and `DrawTextA` on a compatible bitmap | Runs: 1269 faces, every call succeeds (`Hello, Raven` 90 x 19, Tahoma reported), exit 0; without Skia it stops at `unimplemented native API EnumFontFamiliesExA` | Runs the same, exit 0; without Skia `unimplemented native x86 API EnumFontFamiliesExA` |
| With `-mcrtdll=ucrt`, linked against MinGW's `msi`, `rpcrt4` and `cabinet` import libraries: `UuidCreate` and `UuidToStringA`, `FDICreate` and `FDIDestroy`, `MsiOpenDatabaseA` creating a database, `CREATE TABLE`, `INSERT`, `MsiDatabaseCommit`, then reopening it read-only and a `SELECT` through `MsiDatabaseOpenViewA`, `MsiViewExecute` and `MsiViewFetch` | Runs: a fresh UUID, every call 0, `Value = 42`, exit 0 | Runs the same, exit 0 |

The i686 results are with decanter's patch; `printf`, `fprintf` and `fputs` to `stdout` and `stderr`, `%zu`, `%Iu` and
`%td` among other arguments, and `fopen`/`fgets`/`ftell` on a file were checked in both widths and both C runtimes.

At the previous pin (3179949f14) only a program that needed no C runtime and no heap ran: `printf` stopped at
`missing PE module: msvcrt.dll`, and with a `ucrtbase.dll` at `unimplemented native API GetProcessHeap`, since
neither `raven-rtl.dll` nor the C runtime was built. The owner's 32-bit installer stopped at `unimplemented native
x86 API InitCommonControls` and then `unimplemented native process API` (the line that ends every such run, naming
no function); the common controls now answer it for both widths. A run that stops on a 32-bit function shows it
under the program like a 64-bit one. Without the installer components the same Windows Installer program stops
at `missing PE module: cabinet.dll`; with them its database round trip runs for both widths. No installer has been
run against them yet, so whether the owner's 32-bit installer now gets past `unimplemented native process API` is
still to be checked.

`EnumFontsA` and `GetTextFaceA` still stop with `unimplemented native API` (and `native x86 API`) with the text layer
built: at the pin `desktop/gdi_text.cpp` registers `EnumFontsW`, `EnumFontFamiliesA`, `EnumFontFamiliesExA` and their
wide forms, but no `EnumFontsA`, and `GetTextFaceW` but no `GetTextFaceA`. The owner's `ProjectD2Installer.exe`
stops at `EnumFontsA` for that reason, with or without Skia; it needs Raven to add the function (or a decanter
patch). Likewise `PathRenameExtensionW`, which Adobe's installer calls, is not in `nt/shlwapi_api.cpp`.

Still missing from decanter's build (Testing; the nightly has them):

- Direct3D through DXVK and vkd3d-proton (see
  [What is not built yet](#what-is-not-built-yet));
- the components only Raven's full build makes (`mscoree.dll`, ICU, `l_intl.nls` and others).

Programs take their arguments after `--`; anything between the program and `--` is read as a further PE module
to load (`native/main.cpp`), so decanter passes none. Raven keeps two folders beside each prefix,
`<prefix>.apps`, `<prefix>.layers` and, from the snapshot Raven takes before an installer, `<prefix>.snapshots`. No GUI program, installer or game has been run against this pin.

## Patches

decanter carries fixes to Raven's sources that Raven does not have yet, in
`crates/runtime/src/os/linux/raven/patches/` (unified diffs against `RAVEN_COMMIT`, embedded in decanter). They are
applied to the pinned commit only, on Testing: a newer commit chosen in the section is built as Raven has it, and the
nightly (Release) runs as its project published it. A patch is dropped
when the pin moves to a commit that has its fix, or rewritten if the pin moves and it no longer applies.

`x86-crt.patch` changes Raven's C runtime component, `native/guest/raven-crt/ucrtbase.c` (`ucrtbase.dll` and the
32-bit `ucrtbase32.dll`, which also answers for a 32-bit program's `msvcrt.dll`):

- The stream record (`Stream`) was 36 bytes on x86. Raven exports its table of standard streams as `_iob` and from
  `__iob_func`/`__p__iob`, and programs built against msvcrt reach `stdout` and `stderr` as `&_iob[1]` and
  `&_iob[2]`, at the stride of x86 msvcrt's `FILE`, 32 bytes. Those pointers fell inside the wrong record, whose
  `handle` field was another field's bytes, so every write through `stdout` or `stderr` went to an invalid handle and
  was dropped without an error; `puts` and the ucrt's `__acrt_iob_func` index the table themselves, which is why they
  worked. The two read-buffer counters are now 16-bit (never above the 4096-byte buffer), which makes the record 32
  bytes on x86 and leaves it at 48 on x64, with a static assertion for each width. A stream opened by `fopen` keeps
  its lock right after the record, where msvcrt's `_FILEX` keeps it, in both widths.
- The formatter read `%zu`, `%zd`, `%td` and `%Iu` as 64-bit everywhere. `size_t` and `ptrdiff_t` are as wide as a
  pointer, so on x86 they took 8 bytes, printed the next argument's bytes with them and shifted every later
  argument. They now follow the pointer width; `%jd` (`intmax_t`) and `%I64d` stay 64-bit.

A missing flush at exit was not the cause: Raven's streams write through to their handle on every call (`fflush`
does nothing), and output written without a `fflush` before `return` is there.

## Licence

Raven is GPL-3.0-or-later. It is not part of decanter and runs as its own process; no Raven source or binary is in
a decanter release ([LICENSES.md](../LICENSES.md)).

On Release, the player's machine downloads the nightly from Raven's own GitHub release and nothing else: decanter
does not redistribute it, host it or change it. The same release publishes the corresponding source beside the
binary (`raven-nightly-source.tar.gz`, listed in its `SHA256SUMS`), and the tarball carries `SOURCE.txt` (naming
that archive and the revision), `LICENSE`, `LICENSES/`, `LICENSES.md` and `notices/` for its guest components, which
keep their recorded terms; decanter unpacks them with the rest.

On Testing, its source is fetched from GitHub and built on the player's machine. The guest components its provisioning compiles come from the same checkout,
from Raven's own sources under `native/guest/` (`raven-rtl`, `raven-crt`, `raven-comctl32`, `raven-user32`,
`raven-shell` and the rest), each file marked `SPDX-License-Identifier: MIT` (Raven's `LICENSES/MIT.txt`). The
installer components add the five upstream releases above, downloaded from each project's own site on the
player's machine and compiled there, under their own licences (zlib License, IJG License, libtiff License, MIT
for libxml2 and libxslt), whose notices `provision-installer.py` copies beside the components; decanter
distributes none of them. The text layer adds Skia (BSD-3-Clause), built there from its own repository, and the
Liberation (SIL OFL 1.1) and DejaVu (Bitstream Vera and Arev licences) fonts, downloaded there, Raven Sans derived
from DejaVu there; decanter distributes none of them either. Microsoft's root certificates are downloaded there
under Microsoft's Relying Party Agreement ([above](#what-the-root-certificates-download)), and decanter distributes
none of them. decanter's patch ([Patches](#patches)) is applied to that checkout on the player's machine;
the patch file is GPL-3.0-or-later like Raven, and the file it changes, `native/guest/raven-crt/ucrtbase.c`, is
`SPDX-License-Identifier: MIT` and stays MIT.
