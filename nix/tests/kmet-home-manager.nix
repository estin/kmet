{ pkgs, lib }:

let
  fakeKmet = pkgs.writeShellScriptBin "kmet" ''
    printf 'fake-kmet\n'
    printf '<%s>\n' "$@"
  '';
  fakeSystemd = pkgs.writeShellScriptBin "systemd-run" ''
    set -euo pipefail
    printf '%s\n' "$@" > "$KMET_SYSTEMD_ARGS"
    while (($#)) && [[ "$1" != -- ]]; do
      shift
    done
    if (($# == 0)); then
      echo "systemd-run: missing -- and command" >&2
      exit 2
    fi
    shift
    exec "$@"
  '';
  testPkgs = pkgs // {
    systemd = fakeSystemd;
  };
  evaluate =
    options:
    (lib.evalModules {
      specialArgs.pkgs = testPkgs;
      modules = [
        ../modules/kmet.nix
        ({ lib, ... }: {
          options.home.packages = lib.mkOption {
            type = lib.types.listOf lib.types.package;
            default = [ ];
          };
          options.assertions = lib.mkOption {
            type = lib.types.listOf lib.types.anything;
            default = [ ];
          };
          options.xdg.configFile = lib.mkOption {
            type = lib.types.attrsOf lib.types.anything;
            default = { };
          };
          config.programs.kmet = {
            enable = true;
            package = fakeKmet;
          }
          // options;
        })
      ];
    }).config;
  configured = evaluate {
    sandbox = {
      readOnlyPaths = [
        "~/ai-notes"
        "/mnt/reference"
      ];
      readWritePaths = [ "~/prj" ];
      inaccessiblePaths = [
        "~/secrets"
        "/run/user/1000/private.sock"
      ];
    };
  };
  defaults = evaluate { };
  unsandboxed = evaluate { sandbox.enable = false; };
  sclsConfigured = evaluate {
    scls.enable = true;
  };
  configuredSettings = evaluate {
    settings = {
      provider = "openai-compatible";
      model = "test-model";
      context.offload_output_bytes = 4096;
      keys."C-e" = "open_editor";
    };
  };
in
assert
  builtins.match "[0-9]+\\.[0-9]+\\.[0-9]+" (builtins.fromJSON (
    builtins.readFile ../release-pin.json
  )).version != null;
assert lib.hasPrefix "sha256-" (builtins.fromJSON (builtins.readFile ../release-pin.json)).sha256;
assert defaults.programs.kmet.sandbox.readOnlyPaths == [ ];
assert defaults.programs.kmet.sandbox.readWritePaths == [ ];
assert defaults.programs.kmet.sandbox.inaccessiblePaths == [ ];
assert !(defaults.xdg.configFile ? "kmet/config.toml");
assert sclsConfigured.xdg.configFile ? "kmet/config.toml";
assert lib.any (
  package: (package.pname or "") == "simple-completion-language-server"
) sclsConfigured.home.packages;
pkgs.runCommand "kmet-home-manager-module-test" { } ''
  set -euo pipefail
  export HOME="$TMPDIR/home"
  export XDG_CONFIG_HOME="$TMPDIR/config"
  export XDG_DATA_HOME="$TMPDIR/data"
  export XDG_CACHE_HOME="$TMPDIR/cache"
  export KMET_SYSTEMD_ARGS="$TMPDIR/systemd-args"
  export PATH="${pkgs.coreutils}/bin:$PATH"
  mkdir -p "$HOME" "$TMPDIR/work"
  cd "$TMPDIR/work"

  result="$(${builtins.head configured.home.packages}/bin/kmet --flag 'two words')"
  [[ "$result" == $'fake-kmet\n<--flag>\n<two words>' ]]
  direct_result="$(${builtins.head unsandboxed.home.packages}/bin/kmet-launcher --direct)"
  [[ "$direct_result" == $'fake-kmet\n<--direct>' ]]
  grep -Fx -- "--property=WorkingDirectory=$TMPDIR/work" "$KMET_SYSTEMD_ARGS"
  grep -Fx -- "--property=ReadWritePaths=$TMPDIR/work" "$KMET_SYSTEMD_ARGS"
  grep -Fx -- "--property=ReadWritePaths=$XDG_CONFIG_HOME/kmet" "$KMET_SYSTEMD_ARGS"
  grep -Fx -- "--property=ReadWritePaths=$XDG_DATA_HOME/kmet" "$KMET_SYSTEMD_ARGS"
  grep -Fx -- "--property=ReadWritePaths=$XDG_CACHE_HOME/kmet" "$KMET_SYSTEMD_ARGS"
  grep -Fx -- "--property=ReadOnlyPaths=-$HOME/ai-notes" "$KMET_SYSTEMD_ARGS"
  grep -Fx -- "--property=ReadOnlyPaths=-/mnt/reference" "$KMET_SYSTEMD_ARGS"
  grep -Fx -- "--property=ReadWritePaths=-$HOME/prj" "$KMET_SYSTEMD_ARGS"
  grep -Fx -- "--property=InaccessiblePaths=-$HOME/secrets" "$KMET_SYSTEMD_ARGS"
  grep -Fx -- "--property=InaccessiblePaths=-/run/user/1000/private.sock" "$KMET_SYSTEMD_ARGS"
  config=${configuredSettings.xdg.configFile."kmet/config.toml".source}
  grep -Fx 'provider = "openai-compatible"' "$config"
  grep -Fx 'model = "test-model"' "$config"
  grep -Fx 'offload_output_bytes = 4096' "$config"
  grep -Fx 'C-e = "open_editor"' "$config"
  touch "$out"
''
