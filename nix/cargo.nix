# The cargo plumbing both platforms share: the vendored sources, the dependency
# layer, a binary on top of it, and the lint.
#
# `pname` here is the *project* name, not the output name: crane appends
# `-deps` and `-clippy` itself, so `siphon` becomes `siphon-deps-0` and
# `siphon-clippy-0.5.1`. A platform supplies the rest of `commonArgs` — its
# inputs, environment and target — plus, on Windows, an install hook.
{
  lib,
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
  };

  # The dependency layer. Built from `depsSrc` at a fixed version, so it is
  # keyed on the dependency *set* rather than on the release version.
  mkDeps =
    commonArgs:
    craneLib.buildDepsOnly (
      commonArgs
      // {
        version = "0";
        src = depsSrc;
        doCheck = false;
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
}
