{
  description = "Poimen reproducible Linux development shell (#3)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f:
        nixpkgs.lib.genAttrs systems (system:
          let
            pkgs = import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
            };
            # Read the pinned development toolchain directly from rust-toolchain.toml
            # so Nix and rustup can never drift apart.
            rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          in
          f { inherit pkgs system rustToolchain; });
    in
    {
      devShells = forAllSystems ({ pkgs, rustToolchain, ... }: {
        default = pkgs.mkShell {
          name = "poimen-dev";

          # Native packages restricted strictly to the core Linux targets actually built
          # (x86_64-unknown-linux-gnu and x86_64-unknown-linux-musl) and repository checks.
          packages = with pkgs; [
            rustToolchain
            gcc
            pkg-config
            git
            python3
            musl
          ];

          RUST_BACKTRACE = "1";
        };
      });
    };
}
