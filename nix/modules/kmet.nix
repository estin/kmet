{
  lib,
  pkgs,
  config,
  ...
}:

let
  cfg = config.programs.kmet;
  platform = pkgs.stdenv.hostPlatform;
  tomlFormat = pkgs.formats.toml { };
  workspaceVersion =
    (builtins.fromTOML (builtins.readFile "${cfg.source}/Cargo.toml")).workspace.package.version;
  releasePin = builtins.fromJSON (builtins.readFile ../release-pin.json);
  releaseVersion = releasePin.version;
  releaseUrl = "https://github.com/estin/kmet/releases/download/v${releaseVersion}/kmet-v${releaseVersion}-${platform.rust.rustcTarget}.tar.gz";

  releasePackage = pkgs.stdenv.mkDerivation {
    pname = "kmet";
    version = releaseVersion;
    src = pkgs.fetchurl {
      url = releaseUrl;
      hash = releasePin.sha256;
    };
    dontConfigure = true;
    dontBuild = true;
    dontStrip = true;
    sourceRoot = "kmet-v${releaseVersion}-${platform.rust.rustcTarget}";
    unpackPhase = ''
      runHook preUnpack
      tar -xzf "$src"
      runHook postUnpack
    '';
    installPhase = ''
      runHook preInstall
      install -Dm755 kmet "$out/bin/kmet"
      runHook postInstall
    '';
    meta = {
      description = "Kmet terminal coding agent (prebuilt GitHub release)";
      homepage = "https://github.com/estin/kmet";
      license = lib.licenses.mit;
      mainProgram = "kmet";
      platforms = [ "x86_64-linux" ];
    };
  };

  sourcePackage = pkgs.rustPlatform.buildRustPackage {
    pname = "kmet";
    version = workspaceVersion;
    src = cfg.source;
    cargoLock.lockFile = "${cfg.source}/Cargo.lock";
    # Use vendored aws-lc and zstd dependencies, as Kmet's release build does.
    dontCargoUseSystemLibs = true;
    meta = {
      description = "Kmet terminal coding agent built from source";
      homepage = "https://github.com/estin/kmet";
      license = lib.licenses.mit;
      mainProgram = "kmet";
    };
  };

  selectedPackage =
    if cfg.package != null then
      cfg.package
    else if cfg.buildFromSource then
      sourcePackage
    else
      releasePackage;
  renderPathProperties =
    property: paths:
    lib.concatMapStringsSep "\n" (path: ''
      path=${lib.escapeShellArg path}
      case "$path" in
        "~") path="$home_directory" ;;
        "~/"*) path="$home_directory/''${path#'~/'}" ;;
        /*) ;;
        *) echo "kmet-sandbox: paths must be absolute or start with ~/" >&2; exit 2 ;;
      esac
      properties+=("--property=${property}=-$path")
    '') paths;
  launcher = pkgs.writeShellScriptBin "kmet-launcher" ''
    set -euo pipefail
    exec ${selectedPackage}/bin/kmet "$@"
  '';
  sandbox = pkgs.writeShellScriptBin "kmet" ''
    set -euo pipefail

    working_directory="$(pwd -P)"
    home_directory="''${HOME:-}"
    if [[ -z "$home_directory" ]]; then
      echo "kmet-sandbox: HOME must be set" >&2
      exit 1
    fi
    if [[ ! -d "$home_directory" ]]; then
      echo "kmet-sandbox: HOME does not exist: $home_directory" >&2
      exit 1
    fi
    config_directory="''${XDG_CONFIG_HOME:-$home_directory/.config}/kmet"
    data_directory="''${XDG_DATA_HOME:-$home_directory/.local/share}/kmet"
    cache_directory="''${XDG_CACHE_HOME:-$home_directory/.cache}/kmet"
    mkdir -p -- "$config_directory" "$data_directory" "$cache_directory"

    properties=(
      --property=NoNewPrivileges=yes
      --property=ProtectSystem=strict
      --property=PrivateTmp=yes
      --property="ProtectHome=read-only"
      --property="WorkingDirectory=$working_directory"
      --property="ReadWritePaths=$working_directory"
      --property="ReadWritePaths=$config_directory"
      --property="ReadWritePaths=$data_directory"
      --property="ReadWritePaths=$cache_directory"
    )
    ${renderPathProperties "ReadOnlyPaths" cfg.sandbox.readOnlyPaths}
    ${renderPathProperties "ReadWritePaths" cfg.sandbox.readWritePaths}
    ${renderPathProperties "InaccessiblePaths" cfg.sandbox.inaccessiblePaths}

    environment=(
      --setenv="HOME=$home_directory"
      --setenv="PATH=''${PATH:-/usr/bin:/bin}"
    )
    for name in XDG_CONFIG_HOME XDG_DATA_HOME XDG_CACHE_HOME XDG_RUNTIME_DIR TERM COLORTERM LANG LC_ALL EDITOR VISUAL HERDR_ENV HERDR_TAB_ID HERDR_SOCKET_PATH HERDR_AGENT; do
      if [[ -v "$name" ]]; then
        environment+=("--setenv=$name=''${!name}")
      fi
    done

    exec ${pkgs.systemd}/bin/systemd-run --user --scope --pty --quiet \
      --expand-environment=no "''${properties[@]}" "''${environment[@]}" -- \
      ${launcher}/bin/kmet-launcher "$@"
  '';

in
{
  options.programs.kmet = {
    enable = lib.mkEnableOption "Kmet terminal coding agent";

    settings = lib.mkOption {
      type = tomlFormat.type;
      default = { };
      example = {
        provider = "openai-compatible";
        base_url = "http://127.0.0.1:8317/v1";
        model = "opencodego-fx:deepseek-v4.1-flash";
        context = {
          offload_output_bytes = 8192;
          environment.enabled = true;
        };
        mcp.enabled = true;
        keys."C-e" = "open_editor";
      };
      description = ''
        Declarative contents of `~/.config/kmet/config.toml`. When empty, no
        config file is installed. Do not put secrets such as `api_key` here;
        use environment variables or a secret-managed file instead.
      '';
    };

    package = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = null;
      description = "Override the selected Kmet package before the runtime wrapper";
    };

    scls = {
      enable = lib.mkEnableOption "Install the simple-completion-language-server for prompt completion";
      package = lib.mkOption {
        type = lib.types.package;
        default = pkgs.simple-completion-language-server;
        description = "simple-completion-language-server package used by Kmet prompt completion";
      };
    };

    buildFromSource = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Build Kmet from source instead of using the pinned GitHub release binary";
    };

    source = lib.mkOption {
      type = lib.types.path;
      default = ../../.;
      defaultText = lib.literalExpression "<kmet-repository-root>";
      description = "Kmet source tree. Defaults to this Home Manager module's repository";
    };

    sandbox = {
      enable = lib.mkEnableOption "the systemd-run sandbox for Kmet" // {
        default = true;
      };

      readOnlyPaths = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [
          "~/ai-notes"
          "/mnt/reference"
        ];
        description = ''
          Extra paths visible to Kmet as read-only. Paths must be absolute or
          start with ~/; nonexistent paths are ignored. Kmet's config, data,
          cache, and current working directory remain writable.
        '';
      };

      readWritePaths = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [ "~/ai-notes" ];
        description = ''
          Extra paths Kmet may write to inside its systemd sandbox. Paths must
          be absolute or start with ~/; nonexistent paths are ignored.
        '';
      };

      inaccessiblePaths = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [
          "~/secrets"
          "/run/user/1000/secret.sock"
        ];
        description = ''
          Paths hidden from Kmet inside its systemd sandbox. Paths must be
          absolute or start with ~/; nonexistent paths are ignored.
        '';
      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !cfg.buildFromSource || builtins.pathExists "${cfg.source}/Cargo.toml";
        message = "programs.kmet.source must point to a Kmet workspace with Cargo.toml";
      }
      {
        assertion = !cfg.sandbox.enable || pkgs.stdenv.hostPlatform.isLinux;
        message = "programs.kmet.sandbox.enable requires Linux and systemd user services";
      }
      {
        assertion =
          !cfg.sandbox.enable
          || builtins.all (path: path == "~" || lib.hasPrefix "~/" path || lib.hasPrefix "/" path) (
            cfg.sandbox.readOnlyPaths ++ cfg.sandbox.readWritePaths ++ cfg.sandbox.inaccessiblePaths
          );
        message = "programs.kmet.sandbox paths must be absolute or start with ~/";
      }
    ];

    home.packages =
      [ (if cfg.sandbox.enable then sandbox else launcher) ]
      ++ lib.optional cfg.scls.enable cfg.scls.package;

    xdg.configFile."kmet/config.toml" =
      let
        settings =
          if cfg.scls.enable then
            cfg.settings
            // {
              completion = (cfg.settings.completion or { }) // {
                enabled = true;
              };
            }
          else
            cfg.settings;
      in
      lib.mkIf (settings != { }) {
        source = tomlFormat.generate "kmet-config.toml" settings;
      };
  };
}
