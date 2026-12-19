# devenv.nix — the development environment for ralph.
#
# Stack: plain Rust. ratatui + crossterm draw the TUI, notify-rust talks to the
# desktop notification daemon over D-Bus (pure Rust via zbus, so no libdbus
# or other C libraries are needed at build time).
#
# At runtime ralph shells out to `claude`, `gh` and `git`. Those come from
# your system profile (tome), not from here, so the dev shell runs against the
# same versions the installed binary will.
#
# Docs: https://devenv.sh/basics/
{ pkgs, ... }:
{
  # --- Rust toolchain ------------------------------------------------------
  # `languages.rust.enable` puts cargo, rustc, clippy, rustfmt and
  # rust-analyzer on PATH, all from the same nixpkgs (one consistent
  # toolchain). It also sets RUST_SRC_PATH so rust-analyzer can do
  # go-to-definition into the standard library: handy for study.
  languages.rust.enable = true;

  # --- Extra tools ---------------------------------------------------------
  packages = [
    pkgs.just # task runner, see ./justfile
    pkgs.cargo-watch # `just watch`: re-run checks on save
    pkgs.git
  ];

  enterShell = ''
    echo "ralph dev shell | $(rustc --version)"
    just --list --unsorted
  '';
}
