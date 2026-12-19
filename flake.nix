{
  description = "Run Claude Code in a Ralph loop over GitHub issues or a local tracker, with a TUI";

  # Bare nixos-unstable, like tome, so `inputs.nixpkgs.follows = "nixpkgs"`
  # there collapses this to tome's single nixpkgs.
  inputs.nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.callPackage ./nix/package.nix { };
      });

      # What tome consumes: add `inputs.ralph.overlays.default` to
      # nixpkgs.overlays and the package is `pkgs.ralph`, built against
      # tome's nixpkgs (one Rust toolchain in the closure, not two).
      overlays.default = final: _prev: {
        ralph = final.callPackage ./nix/package.nix { };
      };

      # Deliberately no devShell: development happens in devenv (.envrc ->
      # devenv.nix). This flake exists to hand a built binary to tome.

      formatter = forAllSystems (pkgs: pkgs.nixfmt-rfc-style);
    };
}
