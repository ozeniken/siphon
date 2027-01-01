# The cargo plumbing both platforms share: the vendored sources, the dependency
# layer, a binary on top of it, and the lint.
#
# `pname` here is the *project* name, not the output name: crane appends
# `-deps` and `-clippy` itself, so `siphon` becomes `siphon-deps-0` and
# `siphon-clippy-0.5.1`. A platform supplies the rest of `commonArgs` — its
# inputs, environment and target — plus, on Windows, an install hook.
{
  lib,
  jq,
  craneLib,
  cargoHashes,
  depsSrc,
  self,
}:
let
  # Baked in by `siphon-shared`, so the daemon's `--help` and the logs name the
  # commit the binary came from. It goes on the binaries, not on `commonArgs`,
  # because the dependency layer must not change with the commit -- CI caches
  # that layer under a key made of its derivation hash, and it would never hit if
  # every commit produced a new dependency derivation. A modified tree says so.
  commit = self.dirtyRev or self.rev or "local";
in
{
  # Vendored from the versionless tree, so a release bump re-vendors nothing.
  vendorDeps = craneLib.vendorCargoDeps {
    src = depsSrc;
    outputHashes = cargoHashes;
    # Vello reserves 165 MiB of video memory for any window that draws one icon.
    overrideVendorCargoPackage =
      p: drv:
      if p.name == "vello_encoding" then
        drv.overrideAttrs { patches = [ ./patches/vello-buffer-sizes.patch ]; }
      else
        drv;
  };

  # The dependency layer. Built from `depsSrc` at a fixed version, so it is
  # keyed on the dependency *set* rather than on the release version.
  #
  # `tests` adds the artifacts `mkTests` links. Cargo ignores the profile's
  # `panic = "abort"` for a test harness, so its dependencies are a third
  # compile of their own, next to the `check` and the `build` one.
  mkDeps =
    {
      commonArgs,
      tests ? false,
    }:
    craneLib.buildDepsOnly (
      commonArgs
      // {
        version = "0";
        src = depsSrc;
        doCheck = tests;
        # `buildDepsOnly` runs `cargo check` and then `cargo build`, and both
        # passes earn their place: Cargo keeps a dependency's `check` artifacts
        # apart from its `build` ones, and the lint can only reuse the former.
        # One layer with both is one cache entry per platform. `--all-targets`
        # has to match what `cargoClippy` selects, dev-dependencies included.
        cargoCheckExtraArgs = "--all-targets";
      }
    );

  # One binary on top of the layer. An install hook replaces crane's log-driven
  # one (the Windows PDB has to be normalised beside the executable and then
  # moved out of `bin/`).
  mkBin =
    {
      commonArgs,
      deps,
      pname,
      cargoExtraArgs,
      installPhaseCommand ? null,
    }:
    craneLib.buildPackage (
      commonArgs
      // {
        inherit pname;
        cargoArtifacts = deps;
        # Keep the platform's target and locking flags, and append this crate.
        cargoExtraArgs = "${commonArgs.cargoExtraArgs} ${cargoExtraArgs}";
        env = commonArgs.env // {
          SIPHON_COMMIT = commit;
        };
      }
      // lib.optionalAttrs (installPhaseCommand != null) {
        doNotPostBuildInstallCargoBinaries = true;
        inherit installPhaseCommand;
      }
    );

  # The workspace lint, on the same dependency layer the binaries use.
  mkClippy =
    {
      commonArgs,
      deps,
      pname,
    }:
    craneLib.cargoClippy (
      commonArgs
      // {
        inherit pname;
        cargoArtifacts = deps;
      }
    );

  # The workspace's tests, built and not run: `command` is the `cargo build` that
  # the layer ran too, and the install phase reads what it made from
  # `messages.json`.
  mkTestPrograms =
    {
      commonArgs,
      deps,
      pname,
      command,
      installPhaseCommand,
    }:
    craneLib.mkCargoDerivation (
      commonArgs
      // {
        inherit pname installPhaseCommand;
        nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ jq ];
        cargoArtifacts = deps;
        buildPhaseCargoCommand = "${command} --message-format json-render-diagnostics > messages.json";
        doInstallCargoArtifacts = false;
      }
    );

  # The workspace's tests, on a layer built with `tests = true`. A test that
  # needs `captures/`, which is not in the store, prints a skip line. The
  # workspace's own crates get their debug assertions, which some tests expect
  # to fire; setting it per package keeps the layer's dependencies valid.
  mkTests =
    {
      commonArgs,
      deps,
      pname,
      env ? { },
    }:
    craneLib.cargoTest (
      commonArgs
      // {
        inherit pname;
        env = (commonArgs.env or { }) // env;
        cargoArtifacts = deps;
        doCheck = true;
        cargoTestExtraArgs = lib.concatStringsSep " " (
          [ "--workspace --no-fail-fast" ]
          ++ map (crate: "--config profile.release.package.${crate}.debug-assertions=true") [
            "daemon"
            "siphon-shared"
            "siphon-ui"
          ]
        );
        # Only the result is wanted, not another copy of the target directory.
        doInstallCargoArtifacts = false;
      }
    );
}
