# Windows installer

The shipped artifact is one per-user NSIS installer, built on Linux by the
flake:

```
nix build .#windows-installer
result/siphon-<version>-x64-setup.exe
result/siphon-<version>-x64-portable.zip
result/siphon-<version>-x64-symbols.zip
```

`<version>` is `0.5.1`, or `0.5.1-18b8dd2` on a build that is not a release:
`.#windows-installer-sha` takes a `label` holding the short commit, so two
builds of one version can be told apart and the portable zip's inner directory
carries it too. Only a `vX.Y.Z` tag builds the plain name, which is the one
`update::parse_release` expects.

`nix/windows-installer.nix` is the whole packaging step: it stages the payload
`nix/windows.nix` built, adds the license texts, runs `makensis`, and zips the
portable copy and the PDBs. `notes/nix-build.md` covers the toolchain and pins.
There is no packaging script, and nothing is downloaded at build time.

## Why NSIS and not an MSI

The updater expected an MSI, but nothing had been installed yet and WiX is
Windows-only to build (`WIX0000`) even as a .NET tool, so packaging would have
meant a Windows machine or Wine. NSIS's `makensis` runs natively on Linux and
produces the same shape of install: per-user, an uninstaller, an Apps & features
entry, LZMA compression, a silent mode. The updater's hand-off moved with it.

`msitools`/`wixl` is the other Linux-native route, but it implements a WiX-3
subset without extensions and without ICE validation.

## The contract with the daemon

- **Release asset**: the name must end `-setup.exe`
  (`siphon-<version>-x64-setup.exe`); that suffix is what `update::parse_release`
  selects. A portable `.exe` or a `.zip` in the same release is ignored, but the
  first `-setup.exe` wins, so publish one architecture per release.
- **Silent install**: `siphon-<version>-x64-setup.exe /S`, per-user, no
  elevation (the installer is `RequestExecutionLevel user`).
- **Install marker**: `HKCU\Software\Ozeniken\Siphon\InstallDir`, written by the
  installer and read by `update::is_installed`. Without it the copy counts as
  portable and updates only open the release page.
- **Autostart**: the installer writes
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Siphon` as
  `"<installdir>\siphon.exe" --minimized`, and the uninstaller deletes it. So an
  installed copy comes up at sign-in, into the tray, and starts the daemon
  itself. It is written on a first install or when the folder moves, so an
  update does not restore a value the user deleted. `--minimized` hides the
  window after its first frame and the tray's Open shows it. A portable copy has no Run value and does not autostart.
- **Order**: setup unpacks the new files into `setup-files.tmp` in the install
  folder while Siphon still runs. Then it closes `siphon.exe` and
  `siphon-daemon.exe` (`taskkill /F`), waits up to ten seconds for both exes to
  become writable, and moves the files into place. A move that fails puts the old
  files back. A full disk, a held file or a stopped setup before the move leaves
  the old version as it was.
- **Hand-off**: the updater runs `setup.exe /S /RESTART`. Setup then starts
  `$INSTDIR\siphon.exe` at the end, also after a failure that closed it, and that
  window starts a daemon of its own. A bare `/S` stays headless, so a manual
  silent install does not open the app.
- **Failures**: the daemon waits for setup to close it. If setup ends first, the
  daemon shows its exit code. The downloaded setup stays in the data folder's
  `update` until it has run. A daemon that finds one there with a newer version
  than its own says that the update did not install. Setup's exit code is 2 after
  a failure.
- **Versions up to 1.1.0** end their daemon as soon as setup starts, keep the setup in
  `%TEMP%`, and download at most 64 MiB. Setup opens Siphon again for them when it
  fails early. The packaging script fails when the setup is larger than that;
  later versions take 256 MiB (`MAX_UPDATE`).
- **Trust**: the installer is fetched over TLS from the GitHub release and run
  without an extra check; Authenticode signing is the layer that makes that
  visible to SmartScreen, not something the updater verifies.

## Checking for updates

The daemon checks when it starts and every 6 hours. After a failed check it tries
again in 15 minutes, 30 minutes and 1 hour, and then goes back to 6 hours. It asks
GitHub's API first. That allows 60 requests an hour for one address, so when it
fails the daemon reads the version from where
`github.com/ozeniken/siphon/releases/latest` redirects to. That path expects the
asset name `siphon-<version>-x64-setup.exe`.

Each version gets one notification, as a toast and in the notification list. The
window remembers the version in `update-notified.json`. A download that breaks off
goes on where it was, up to eight times. A portable copy never updates itself.

## Layout

```
%LOCALAPPDATA%\Programs\Siphon\
  siphon.exe
  siphon-daemon.exe
  LICENSE-MIT  LICENSE-APACHE
  LICENSE-Archivo-OFL.txt
  LICENSE-libplacebo.txt  LICENSE-shaderc.txt  LICENSE-glslang.txt
  LICENSE-SPIRV-Tools.txt  LICENSE-SPIRV-Headers.txt
  LICENSE-fast_float.txt  LICENSE-Vulkan-Headers.txt
  avcodec-63.dll  avutil-61.dll  swresample-7.dll
  LICENSE-FFmpeg.txt  LICENSE-GPL-3.0.txt
  THIRD-PARTY-NOTICES.txt
  README.md
  siphon-files.txt
  uninstall.exe
```

The UI starts the daemon from its own directory, so the two exes cannot be
separated. The folder is the user's choice, so setup never deletes it whole:
`siphon-files.txt` names the payload, an upgrade removes the files the old copy
of it lists and the new one does not, and uninstall removes the listed files and
then the folder if it is empty. A chosen folder that already holds other files
gets a `Siphon` subfolder. Config, logs and recordings stay in
`%LOCALAPPDATA%\com.iken.siphon`; uninstall removes those files, the
shortcuts, the toast icon and the registry entries (install marker, uninstall
entry, autostart value and toast registration), and leaves that data alone.

## Siphon Dev

`.#windows-test` packages a build with the debug app id as Siphon Dev
(`makensis -DDEV`), to try a branch while Siphon keeps running. The two share
nothing, and installing, updating or removing one never touches the other:

| | Siphon | Siphon Dev |
|---|---|---|
| Setup | `siphon-<version>-x64-setup.exe` | `siphon-dev-<version>-x64-setup.exe` |
| Folder in `%LOCALAPPDATA%\Programs` | `Siphon` | `Siphon Dev` |
| Executables | `siphon.exe`, `siphon-daemon.exe` | `siphon-dev.exe`, `siphon-dev-daemon.exe` |
| Manifest | `siphon-files.txt` | `siphon-dev-files.txt` |
| Start menu, Apps & features, `HKCU\Software\Ozeniken` | `Siphon` | `Siphon Dev` |
| Data in `%LOCALAPPDATA%` | `com.iken.siphon` | `com.iken.siphon.debug` |
| Default recordings folder | `Videos\Siphon` | `Videos\Siphon Dev` |
| Toast registration | `twitch-siphon` | `twitch-siphon-dev` |
| Starts at sign-in | yes | no |
| Updates itself | yes | no, run a newer setup |

The executables have to differ because setup and uninstall close them by name,
also in every release that is already out. The recordings folder has to differ
because each daemon deletes recordings past its own keep time, and two that
record one broadcast would write to the same files. A debug config that still
names `Videos\Siphon` is moved to `Videos\Siphon Dev`; the recordings stay where
they are. The Visual C++ runtime is the one thing the two have in common.

## Payload pieces

- **The UI's icon.** `siphon.exe` embeds `crates/ui/icons/icon.ico` as an
  `RT_GROUP_ICON` resource at build time (`crates/ui/build.rs`; see
  `notes/riffle.md`). That resource, not anything the running window does, is
  what Explorer, the Start-menu shortcut, `DisplayIcon` and a pinned task-bar
  button show. The installer's own icon is the separate `MUI_ICON` in
  `installer/siphon.nsi`, which covers setup and uninstall.
- **libplacebo.** The UI links libplacebo's archive, because the flake asks
  `nix/msvc.nix` for `libplaceboLink = "static"`. There is no libplacebo DLL to
  harvest; a `shared` cross environment still works —
  `libplacebo-sys` copies `libplacebo-<api>.dll` next to the UI and the packager
  would take it — but the shipped artifact is static. Under
  LGPL-2.1-or-later that is §6, so the payload owes relink material: the sources
  and the pinned flake are published (MIT), and `nix build .#windows` rebuilds
  the executable against a replaced libplacebo. The build must have a shader
  compiler: `nix/msvc.nix` cross-builds shaderc for MSVC (static
  `shaderc_combined`, so no extra DLL) and links it into libplacebo. Without it
  libplacebo has no GLSL compiler, links, and then fails at the first frame.
  Because it is static, glslang, SPIRV-Tools, SPIRV-Headers, fast_float and the
  Vulkan headers are in the same image too; every one of their texts lands in the
  payload beside `LICENSE-libplacebo.txt`, and `README.md` has the component
  table.
- **FFmpeg.** The UI links it dynamically, and the three DLLs
  `siphon.exe` needs come unmodified from the BtbN `win64-lgpl-shared` build
  pinned in `nix/sources.nix` (`notes/video-decode.md`). `nix/windows.nix` puts
  them in the payload's `bin/`; the packaging derivation copies them with
  `LICENSE-FFmpeg.txt` (the build's LGPL-3.0 text) and `LICENSE-GPL-3.0.txt`,
  which LGPL-3.0 builds on. `nix/notices.nix` writes the source pointer (the
  FFmpeg commit and the BtbN tag) into `THIRD-PARTY-NOTICES.txt`. Never a GPL
  build: x264/x265 would make the whole distribution GPL.
- **CRT.** The payload uses the dynamic CRT. The UCRT (`ucrtbase.dll` and the
  `api-ms-win-crt-*` forwarders) ships with Windows 10/11 and is never bundled;
  the VCRuntime and C++ runtime (`vcruntime140.dll`, `vcruntime140_1.dll`,
  `msvcp140.dll`) come from the VC++ v14 x64 redistributable. The
  installer reads the redistributable's own `Runtimes\x64` registry key and,
  when it is absent or older than the pinned toolset (`crtVersion` in
  `nix/sources.nix`), downloads `https://aka.ms/vc14/vc_redist.x64.exe`,
  verifies its Authenticode signature and runs it elevated — one UAC prompt,
  while the install itself stays per-user. The portable zip has no installer,
  so the runtime is a plain prerequisite there. Nothing is bundled either way.
- **Signing.** The artifacts come out unsigned: a Nix build cannot hold the
  PKCS#12 secret, and the workflow has no signing step. `osslsigncode sign
  -pkcs12 ... -in result/*-setup.exe -out ...` is the post-build step, but it
  only covers the setup — signing the installed exes too means signing the
  payload and re-running the packaging derivation, which is why the two steps
  would have to be reconciled before it is wired up. Unsigned releases work,
  but SmartScreen warns.

## Portable copy

There is no single exe to hand out any more, so the portable artifact is the
same staged payload zipped as `siphon-<version>-x64-portable.zip`: extract it
anywhere and run `siphon.exe`. It carries no install marker, so `is_installed`
is false and the updater only opens the release page. The name does
not end in `-setup.exe`, so `parse_release` never mistakes it for an installer.

## Symbols

The release PDBs are kept, so every build also emits
`siphon-<version>-x64-symbols.zip` with `siphon.pdb` and `siphon_daemon.pdb`.
They stay out of the installer payload — a user never needs them — and are
published beside it: a minidump is useless without the matching PDBs, and the
GUID in each PDB is what the debugger matches against the dump. The dependency
layer and the binaries are both built with `CARGO_PROFILE_RELEASE_DEBUG=2`, so
every frame resolves to a source line with its locals and types; the executable
is unaffected because the CodeView data lives in the PDB. The packaging derivation takes them
from the payload's `symbols/`, which is where
`nix/windows.nix` puts the normalized copies. rustc names a PDB after its
crate, so the daemon's file is `siphon_daemon.pdb`, not `siphon-daemon.pdb`.

## Release

`.github/workflows/release.yml` runs on a `vX.Y.Z` tag, calls `build.yml`, and
refuses a tag that does not equal the workspace version. One job, all of it just
Nix:

1. `cachix/install-nix-action` puts Nix on the runner; nothing else is
   installed — no compiler, no xwin, no meson.
2. `.#windows-deps` is restored from the Actions cache, or built and saved, under
   a key made of its own derivation hash, so the MSVC CRT/SDK, shaderc,
   libplacebo, the vendored sources and every compiled dependency survive
   between runs (`notes/nix-build.md`, "CI caching").
3. `nix build .#windows-installer` builds the rest. The pins live in
   `nix/sources.nix` and `flake.lock`, not in the workflow, and the shipped
   profile (fat LTO, one codegen unit) is the derivation's `env`.
4. `scripts/test-update.ps1` installs the newest public release on a Windows
   machine, runs the new setup over it as the updater does, and fails the release
   if the new version does not run after it.
5. `softprops/action-gh-release` publishes the setup, the portable zip and the
   symbols zip as a draft; manual and nightly runs upload the same three as
   workflow artifacts instead, since they never create a tag.

The image is pinned to `ubuntu-26.04` rather than `ubuntu-latest` so the Nix
daemon and the runner's kernel do not move without a commit. GitHub adds the
source archives to the release itself. The setup is uploaded as a draft, so the
notes and visibility stay a deliberate step.

### Running it locally

`act` can run the job on this box. Point it at a copy of the repo (the checkout
step must not touch the working tree), give the copy a tag, and feed it a push
event:

```
git update-ref refs/tags/v0.5.0 HEAD
act push -e tag-event.json -j windows \
  -P ubuntu-26.04=ghcr.io/catthehacker/ubuntu:act-26.04
```

The publish step is gated on `!env.ACT`, so a local run stops after packaging.
Two local traps: act and the image's git reject the
`extensions.relativeWorktrees` a colocated jj repo writes, so remove that
extension from the copy's `.git/config`; and rootless podman's `docker exec`
fails with an `oom_score_adj` permission error, so run against the rootful
socket (`sudo systemctl enable --now podman.socket`, `DOCKER_HOST=
unix:///run/podman/podman.sock`).

## Version

The tag is `vX.Y.Z` and the setup name carries the crate version. NSIS's
`VIProductVersion` takes four numeric fields, so the script rejects a version
with a prerelease suffix. Nothing was installed from the old MSI, so there is no
upgrade path to preserve.

## Reproducible packaging

`nix build --rebuild .#windows-installer` produces byte-identical artifacts.
Two details make that hold: NSIS records the staged files' timestamps, and a zip
stores each entry's, so the staging tree and the PDBs are pinned to
`SOURCE_DATE_EPOCH` (named in the derivation from the same constant the payload
uses) before packing, and both zips are written with `zip -X`.
