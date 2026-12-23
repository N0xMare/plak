{ defaultPackage }:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.plak-host;
  common = import ../common.nix { inherit lib; };
  tomlFormat = pkgs.formats.toml { };
  hostToml = tomlFormat.generate "host.toml" (common.renderHostConfig cfg);

  defaultConfigDir = "${config.home.homeDirectory}/.plak/host";
  defaultStateDir = "${config.home.homeDirectory}/.plak/host/state";
in
{
  options.services.plak-host = {
    enable = lib.mkEnableOption "Plak native actor host user service (Linux systemd --user)";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage pkgs;
      defaultText = lib.literalExpression "plak.packages.\${pkgs.stdenv.hostPlatform.system}.plak-host";
      description = "The plak-host package to run.";
    };
  }
  // common.mkHostConfigOptions {
    inherit defaultStateDir defaultConfigDir;
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = pkgs.stdenv.hostPlatform.isLinux;
        message = "services.plak-host Home Manager module targets Linux systemd --user services only.";
      }
    ]
    ++ common.hostSecretAssertions "services.plak-host" cfg;

    home.packages = [ cfg.package ];

    systemd.user.services.plak-host = {
      Unit = {
        Description = "Plak native actor host";
        After = [ "network-online.target" ];
        Wants = [ "network-online.target" ];
      };

      Service = {
        Type = "notify";
        UMask = "0077";

        ExecStartPre = toString (
          pkgs.writeShellScript "plak-host-prepare" ''
            set -euo pipefail
            ${pkgs.coreutils}/bin/install -d -m 0700 \
              ${lib.escapeShellArg cfg.configDir} \
              ${lib.escapeShellArg cfg.stateDir}
          ''
        );
        ExecStart = "${lib.getExe cfg.package} serve --config ${hostToml}";

        # SIGTERM triggers orderly 1012 WebSocket close, active-turn quiesce,
        # and SQLite wal_checkpoint(TRUNCATE) before releasing host.lock.
        KillSignal = "SIGTERM";
        TimeoutStopSec = 90;

        # Accommodate per-session SQLite WAL FDs plus live `VACUUM INTO` backups.
        LimitNOFILE = 8192;

        Restart = "on-failure";
        RestartSec = 5;
      };

      Install = {
        WantedBy = [ "default.target" ];
      };
    };
  };
}
