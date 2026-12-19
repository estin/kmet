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
          f (
            import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
            }
          ) system
        );
      muslTargets = {
        x86_64-linux = "x86_64-unknown-linux-musl";
        aarch64-linux = "aarch64-unknown-linux-musl";
      };
      # Rust toolchain from rust-toolchain.toml, plus optional cross targets.
      mkToolchain =
        pkgs: targets:
        let
          toolchain = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain;
          allTargets = pkgs.lib.unique ((toolchain.targets or [ ]) ++ targets);
        in
        pkgs.rust-bin.fromRustupToolchain (
          toolchain
          // {
            components = pkgs.lib.unique ((toolchain.components or [ ]) ++ [ "rust-src" ]);
          }
          // pkgs.lib.optionalAttrs (allTargets != [ ]) {
            targets = allTargets;
          }
        );
      packageVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
    in
    {
      packages = forAllSystems (
        pkgs: _system:
        let
          rustToolchain = mkToolchain pkgs [ ];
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
        pkgs: system:
        let
          muslTarget = muslTargets.${system} or null;
          rustToolchain = mkToolchain pkgs (
            if muslTarget == null then [ ] else [ muslTarget ]
          );
          muslTools =
            if muslTarget == null
            then [ ]
            else [
              (pkgs.writeShellScriptBin "musl-gcc" ''
                exec ${pkgs.pkgsStatic.stdenv.cc}/bin/${muslTarget}-gcc "$@"
              '')
              pkgs.file
            ];
        in
        {
          default = pkgs.mkShell {
            packages = [
              rustToolchain
              pkgs.cargo-edit
              pkgs.cargo-nextest
              pkgs.git
              pkgs.git-cliff
              pkgs.gnused
              pkgs.jq
              pkgs.just
            ]
            ++ muslTools;
            RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
          };
        }
      );
    };
}
