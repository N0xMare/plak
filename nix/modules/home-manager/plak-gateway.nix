{ defaultPackage }:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.plak-gateway;
  common = import ../common.nix { inherit lib; };
  tomlFormat = pkgs.formats.toml { };
  gatewayToml = tomlFormat.generate "gateway.toml" (common.renderGatewayConfig cfg);

  defaultStateDir = "${config.xdg.dataHome}/plak-gateway";
  stateRoot = common.effectiveGatewayStateRoot cfg;
in
{
  options.services.plak-gateway = {
    enable = lib.mkEnableOption "Plak credential gateway user service (Linux systemd --user)";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage pkgs;
      defaultText = lib.literalExpression "plak.packages.\${pkgs.stdenv.hostPlatform.system}.plak-gateway";
      description = "The plak-gateway package to run.";
    };
  }
  // common.mkGatewayConfigOptions {
    inherit defaultStateDir;
    # Null lets plak-gateway resolve $XDG_RUNTIME_DIR/plak/gateway.sock dynamically.
    defaultSocket = null;
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = pkgs.stdenv.hostPlatform.isLinux;
        message = "services.plak-gateway Home Manager module targets Linux systemd --user services only.";
      }
    ]
    ++ common.gatewaySecretAssertions "services.plak-gateway" cfg;

    home.packages = [ cfg.package ];

    systemd.user.services.plak-gateway = {
      Unit = {
        Description = "Plak credential gateway";
        After = [ "network-online.target" ];
        Wants = [ "network-online.target" ];
      };

      Service = {
        Type = "simple";
        UMask = "0077";
        Environment = [
          "PLAK_HOME=${cfg.stateDir}"
          "XDG_STATE_HOME=${stateRoot}"
        ];

        ExecStartPre = toString (
          pkgs.writeShellScript "plak-gateway-prepare" ''
            set -euo pipefail
            ${pkgs.coreutils}/bin/install -d -m 0700 \
              ${lib.escapeShellArg cfg.stateDir} \
              ${lib.escapeShellArg stateRoot}
            ${pkgs.coreutils}/bin/install -m 0600 ${gatewayToml} ${lib.escapeShellArg "${cfg.stateDir}/gateway.toml"}
          ''
        );
        ExecStart = "${lib.getExe cfg.package} serve";

        KillSignal = "SIGTERM";
        TimeoutStopSec = 60;

        Restart = "on-failure";
        RestartSec = 5;
      }
      // lib.optionalAttrs (cfg.environmentFiles != [ ]) {
        EnvironmentFile = cfg.environmentFiles;
      };

      Install = {
        WantedBy = [ "default.target" ];
      };
    };
  };
}
