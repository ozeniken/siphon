# The three Windows artifacts, packaged from the payload `nix/windows.nix`
# builds:
#
#   siphon-<version><label>-x64-setup.exe      the per-user NSIS installer
#   siphon-<version><label>-x64-portable.zip   the same payload, zipped
#   siphon-<version><label>-x64-symbols.zip    the release PDBs
#
# `label` is empty for a release and `-<short commit>` for any other build, so
# two builds of one version are distinguishable and the tag keeps the plain
# name the updater looks for.
#
# With `test`, the payload is a build with the debug app id, packaged as Siphon
# Dev: every name starts with `siphon-dev` and the setup installs it beside
# Siphon. The executables are renamed too, because the setup of every release
# closes `siphon.exe` and `siphon-daemon.exe` by name.
#
# The setup is what the updater downloads: the release asset must keep the
# `-setup.exe` suffix, and its name carries the version. The portable zip keeps
# its payload under one directory so extracting it does not scatter files. The
# symbols zip carries the PDBs a minidump needs to resolve; they stay out of the
# installer, where a user would never need them.
{
  lib,
  stdenvNoCC,
  nsis,
  zip,
  windows,
  installerSrc,
  version,
  label ? "",
  test ? false,
  notices,
  sources,
  spdx-license-list-data,
}:

let
  # What the two executables are called: `siphon`, or `siphon-dev`.
  # `daemon_path` in crates/ui/src/service.rs and installer/siphon.nsi know both.
  app = if test then "siphon-dev" else "siphon";

  # The name every artifact, and the portable zip's inner directory, is built
  # from: `siphon-0.5.1`, or `siphon-0.5.1-18b8dd2` off a branch.
  base = "${app}-${version}${label}";
in
stdenvNoCC.mkDerivation {
  # The label is part of the derivation name, so a tag build and a branch build
  # of one version are distinguishable in the store as well as in the file
  # names.
  name = "siphon-windows-${if test then "test" else "installer"}-${version}${label}";

  # The license texts, the fonts' OFL files, the NSIS script and the VC++
  # redistributable bootstrapper: the whole of what packaging reads, and
  # nothing else, so editing a note or the flake does not rebuild the setup.
  src = installerSrc;

  # Both the staged files' mtimes and the two zips are stamped with this, so a
  # rebuild is byte-identical.
  env.SOURCE_DATE_EPOCH = sources.sourceDateEpoch;

  nativeBuildInputs = [
    nsis
    zip
  ];

  buildPhase = ''
    runHook preBuild
    dist=$TMPDIR/dist
    stage=$dist/${base}
    mkdir -p "$stage" "$dist"

    # A build with the `debug-id` feature is a development build: installed, it
    # would come up without the user's settings, login and channels. A test
    # build without it would use the installed app's.
    for exe in siphon.exe siphon-daemon.exe; do
      if grep -aqF com.iken.siphon.debug "${windows}/bin/$exe"; then
        id=debug
      else
        id=release
      fi
      if [ "$id" != ${if test then "debug" else "release"} ]; then
        echo "$exe was built with the $id app id; it must not be packaged here" >&2
        exit 1
      fi
    done
    cp ${windows}/bin/siphon.exe "$stage/${app}.exe"
    cp ${windows}/bin/siphon-daemon.exe "$stage/${app}-daemon.exe"
    # FFmpeg, unmodified and dynamically linked, with its license: LGPL-3.0 is a
    # set of permissions on top of GPL-3.0, so both texts travel. The source
    # pointer is in THIRD-PARTY-NOTICES.txt.
    cp ${windows}/bin/{avcodec,avutil,swresample}-*.dll "$stage/"
    cp ${sources.ffmpegWindows}/LICENSE.txt "$stage/LICENSE-FFmpeg.txt"
    cp ${spdx-license-list-data.text}/text/GPL-3.0-only.txt "$stage/LICENSE-GPL-3.0.txt"

    # The Rust crates' notices; the C libraries' texts are copied below. Both
    # live beside the executables, which is where the tray's "Third-party
    # licenses" entry looks for this file.
    cp ${notices}/THIRD-PARTY-NOTICES.txt "$stage/"

    cp LICENSE-MIT LICENSE-APACHE README.md "$stage/"
    # The bundled face is OFL and its license text has to travel with it.
    cp crates/ui/fonts/Archivo-OFL.txt "$stage/LICENSE-Archivo-OFL.txt"

    # Everything linked into the executables travels with them. libplacebo is
    # LGPL and its meson install carries no license text, and the GLSL compiler
    # meson links into it is a static `shaderc_combined`: glslang, SPIRV-Tools
    # and SPIRV-Headers are in the same image, as are the fast_float and Vulkan
    # headers libplacebo vendors. README.md names each one and its text.
    cp ${sources.libplacebo}/LICENSE "$stage/LICENSE-libplacebo.txt"
    cp ${sources.libplacebo}/3rdparty/Vulkan-Headers/LICENSE.md "$stage/LICENSE-Vulkan-Headers.txt"
    cp ${sources.libplacebo}/3rdparty/fast_float/LICENSE-APACHE "$stage/LICENSE-fast_float.txt"
    cp ${sources.shaderc}/LICENSE "$stage/LICENSE-shaderc.txt"
    cp ${sources.shaderc}/third_party/glslang/LICENSE.txt "$stage/LICENSE-glslang.txt"
    cp ${sources.shaderc}/third_party/spirv-tools/LICENSE "$stage/LICENSE-SPIRV-Tools.txt"
    cp ${sources.shaderc}/third_party/spirv-headers/LICENSE "$stage/LICENSE-SPIRV-Headers.txt"

    # NSIS records the staged files' timestamps and zip stores them per entry,
    # so pin them: without this the setup differs in a handful of bytes and the
    # zips differ in their entry headers.
    epoch="$SOURCE_DATE_EPOCH"
    find "$stage" -exec touch -h -d "@$epoch" {} +

    # The manifest is what upgrades and the uninstaller delete by: one name per
    # line, and the payload is flat, so no name has a directory in it.
    find "$stage" -type f -printf '%P\n' | LC_ALL=C sort > "$TMPDIR/siphon-files.txt"
    touch -d "@$epoch" "$TMPDIR/siphon-files.txt"

    # `File` inside the script resolves against the script's own directory, so
    # every path handed to `makensis` has to be absolute.
    makensis -V2 ${lib.optionalString test "-DDEV "}-DVERSION=${version} -DPAYLOAD="$stage" \
      -DMANIFEST="$TMPDIR/siphon-files.txt" \
      -DVCRT_MINOR=${lib.versions.minor sources.crtVersion} \
      -DVCREDIST="$PWD/installer/vcredist.ps1" \
      -DOUTFILE="$dist/${base}-x64-setup.exe" "$PWD/installer/siphon.nsi"

    # Siphon 1.0.0 to 1.1.0 download no setup above 64 MiB, so a larger one would
    # keep them from updating. Later versions take 256 MiB.
    size="$(stat -c %s "$dist/${base}-x64-setup.exe")"
    if [ "$size" -gt $((64 * 1024 * 1024)) ]; then
      echo "the setup has $size bytes, more than the 64 MiB the first releases download" >&2
      exit 1
    fi

    # The portable copy is the same payload zipped under its directory: there is
    # no single exe to ship any more. The name deliberately does not end in
    # `-setup.exe`, so the updater never mistakes it for an installer. `-X`
    # drops the extra fields that carry more of the same timestamps, and the
    # sorted list keeps the entry order independent of the filesystem.
    ( cd "$dist" && find "${base}" | LC_ALL=C sort | zip -qX "${base}-x64-portable.zip" -@ )

    symbols="$dist/${base}-symbols"
    mkdir -p "$symbols"
    cp ${windows}/symbols/*.pdb "$symbols/"
    find "$symbols" -exec touch -h -d "@$epoch" {} +
    ( cd "$dist" && find "${base}-symbols" | LC_ALL=C sort | zip -qX "${base}-x64-symbols.zip" -@ )

    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    mkdir -p $out
    find $TMPDIR/dist -maxdepth 1 -type f -exec cp {} $out/ \;
    runHook postInstall
  '';

  # NSIS's own binaries and the payload are PE files, not ELF objects to patch.
  dontFixup = true;

  meta = {
    description = "Siphon Windows installer, portable zip and symbols zip";
    license = lib.licenses.mit;
    platforms = [ "x86_64-linux" ];
  };
}
