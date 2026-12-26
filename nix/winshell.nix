# The Windows cross shell: the same rust toolchain, MSVC CRT/SDK, libplacebo
# prefix and environment the `.#windows` package builds with, exported so a
# plain cargo command targets Windows.
#
# `CARGO_BUILD_TARGET` is set here, so `cargo build`/`clippy` cross-compile
# without a `--target`:
#
#   nix develop .#windows -c cargo clippy --workspace --all-targets --features siphon-ui/video
#   nix develop .#windows -c cargo build --release --workspace --bin siphon
{
  mkShell,
  rustToolchain,
  pkg-config,
  python3,
  msvc,
  sources,
}:

mkShell {
  nativeBuildInputs = [
    rustToolchain
    pkg-config
    # `stylo`'s build script regenerates its property tables with Python.
    python3
  ]
  ++ msvc.nativeBuildInputs;

  # `mkShell` exports every `env` entry, so cargo, `cc` and bindgen see exactly
  # what the package derivation puts in front of them.
  env = msvc.env // {
    SIPHON_CHILLAX_TTF = sources.chillaxTtf;
  };

  # Compiler caching, when this machine has it: kache's single-executable
  # launcher finds the real `clang-cl` on `PATH` (msvc.nativeBuildInputs puts
  # nix's there) and forwards the arguments unchanged.
  shellHook = ''
    if command -v kache-clang-cl > /dev/null; then
      export CC_x86_64_pc_windows_msvc=kache-clang-cl
      export CXX_x86_64_pc_windows_msvc=kache-clang-cl
    fi
  '';
}
