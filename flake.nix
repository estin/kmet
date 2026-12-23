{
  description = "kmet: terminal interface for a loyal worker";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (import nixpkgs {
            inherit system;
            overlays = [ (import rust-overlay) ];
          }) system
        );
      # Rust toolchain from rust-toolchain.toml.
      mkToolchain =
        pkgs:
        let
          toolchain = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain;
        in
        pkgs.rust-bin.fromRustupToolchain (
          toolchain
          // {
            components = pkgs.lib.unique ((toolchain.components or [ ]) ++ [ "rust-src" ]);
          }
        );
      packageVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
    in
    {
      homeManagerModules = {
        default = import ./nix/modules/kmet.nix;
        kmet = import ./nix/modules/kmet.nix;
      };

      checks.x86_64-linux.kmet-home-manager = import ./nix/tests/kmet-home-manager.nix {
        pkgs = import nixpkgs {
          system = "x86_64-linux";
          overlays = [ (import rust-overlay) ];
        };
        lib = nixpkgs.lib;
      };

      packages = forAllSystems (
        pkgs: _system:
        let
          rustToolchain = mkToolchain pkgs;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustToolchain;
            rustc = rustToolchain;
          };
          kmet = rustPlatform.buildRustPackage {
            pname = "kmet";
            version = packageVersion;
            src = ./.;
            cargoLock = {
              lockFile = ./Cargo.lock;
            };
            # nixpkgs's cargo hook otherwise forces aws-lc and zstd to
            # link against system libraries; use the vendored crates.
            dontCargoUseSystemLibs = true;
            meta = with pkgs.lib; {
              description = "Kmet: terminal interface for a loyal worker";
              homepage = "https://github.com/estin/kmet";
              mainProgram = "kmet";
            };
          };
        in
        {
          default = kmet;
          inherit kmet;
        }
      );

      # Rust toolchain from rust-toolchain.toml plus dev/CI tools.
      devShells = forAllSystems (
        pkgs: _system:
        let
          rustToolchain = mkToolchain pkgs;
        in
        {
          default = pkgs.mkShell {
            packages = [
              rustToolchain
              pkgs.binutils
              pkgs.cargo-edit
              pkgs.cargo-nextest
              # Zig 0.16 miscompiles zstd/aws-lc C relocation sections; use 0.15.
              (pkgs.cargo-zigbuild.override { zig = pkgs.zig_0_15; })
              pkgs.git
              pkgs.git-cliff
              pkgs.gnused
              pkgs.jq
              pkgs.just
              pkgs.zig_0_15
            ];
            RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
          };
        }
      );
    };
}
