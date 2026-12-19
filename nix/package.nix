# The ralph package. Called from flake.nix via callPackage, so it builds
# against whichever nixpkgs the *caller* uses (tome's, through the overlay).
#
# Runtime dependencies (`claude`, `gh`, `git`) are deliberately NOT wrapped in:
# ralph uses whatever is on your PATH, i.e. the versions tome already installs
# and that you're logged into. Wrapping a second `claude` in here would also
# mean a second login state to keep in sync.
{
  lib,
  rustPlatform,
  git,
}:

let
  cargoToml = lib.importTOML ../Cargo.toml;
in
rustPlatform.buildRustPackage {
  pname = cargoToml.package.name;
  inherit (cargoToml.package) version;

  # Only what the build needs, so editing README/justfile/devenv files
  # doesn't trigger a rebuild.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
    ];
  };

  # Nix builds offline, so every crate must be pinned up front. Reading the
  # hashes from Cargo.lock means no separate `cargoHash` to keep updated.
  cargoLock.lockFile = ../Cargo.lock;

  # `cargo test` runs in the build (checkPhase); the guard test drives real
  # git against a throwaway repo.
  nativeCheckInputs = [ git ];

  meta = {
    inherit (cargoToml.package) description;
    homepage = "https://github.com/Xarlasar/ralph";
    mainProgram = "ralph";
    platforms = lib.platforms.linux;
  };
}
