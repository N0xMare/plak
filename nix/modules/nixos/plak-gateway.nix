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

  defaultStateDir = "/var/lib/plak-gateway";
  defaultRuntimeDir = "/run/plak-gateway";
  defaultSocket = "${defaultRuntimeDir}/gateway.sock";
  stateRoot = common.effectiveGatewayStateRoot cfg;

  outsideStateTree = p: p != null && p != defaultStateDir && !(lib.hasPrefix "${defaultStateDir}/" p);
  socketDir = if cfg.socket != null then builtins.dirOf cfg.socket else null;
  outsideRuntimeTree =
    p: p != null && p != defaultRuntimeDir && !(lib.hasPrefix "${defaultRuntimeDir}/" p);

  customReadWritePaths = lib.unique (
    lib.optional (outsideStateTree cfg.stateDir) cfg.stateDir
    ++ lib.optional (outsideStateTree stateRoot) stateRoot
    ++ lib.optional (outsideStateTree socketDir && outsideRuntimeTree socketDir) "-${socketDir}"
  );

  usesHome = common.touchesHome (
    [
      cfg.stateDir
      stateRoot
      cfg.socket
    ]
    ++ cfg.environmentFiles
  );
in
{
  options.services.plak-gateway = {
    enable = lib.mkEnableOption "Plak credential gateway (plak-gateway)";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage pkgs;
      defaultText = lib.literalExpression "plak.packages.\${pkgs.stdenv.hostPlatform.system}.plak-gateway";
      description = "The plak-gateway package to run.";
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "plakgw";
      description = "Unprivileged system user running plak-gateway.";
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "plakgw";
      description = "System group for plak-gateway.";
    };
  }
  // common.mkGatewayConfigOptions {
    inherit defaultStateDir defaultSocket;
  };

  config = lib.mkIf cfg.enable {
    assertions = common.gatewaySecretAssertions "services.plak-gateway" cfg;

    users.users.${cfg.user} = lib.mkIf (cfg.user == "plakgw") {
      isSystemUser = true;
      group = cfg.group;
      home = cfg.stateDir;
      description = "Plak credential gateway service user";
    };

    users.groups.${cfg.group} = lib.mkIf (cfg.group == "plakgw") { };

    systemd.services.plak-gateway = {
      description = "Plak credential gateway";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      wantedBy = [ "multi-user.target" ];

      environment = {
        PLAK_HOME = cfg.stateDir;
        XDG_STATE_HOME = stateRoot;
        XDG_RUNTIME_DIR = defaultRuntimeDir;
      };

      serviceConfig = {
        Type = "simple";
        User = cfg.user;
        Group = cfg.group;
        UMask = "0077";

        StateDirectory = [
          "plak-gateway"
          "plak-gateway/state"
        ];
        StateDirectoryMode = "0700";
        RuntimeDirectory = "plak-gateway";
        RuntimeDirectoryMode = "0700";

        ExecStartPre = pkgs.writeShellScript "plak-gateway-prepare" ''
          set -euo pipefail
          ${pkgs.coreutils}/bin/install -d -m 0700 ${lib.escapeShellArg cfg.stateDir} ${lib.escapeShellArg stateRoot}
          ${pkgs.coreutils}/bin/install -m 0600 ${gatewayToml} ${lib.escapeShellArg "${cfg.stateDir}/gateway.toml"}
        '';
        ExecStart = "${lib.getExe cfg.package} serve";

        # SIGTERM triggers bounded drain of in-flight relays before releasing the holder lock.
        KillSignal = "SIGTERM";
        TimeoutStopSec = 60;

        Restart = "on-failure";
        RestartSec = 5;

        # Service hardening.
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = !usesHome;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        LockPersonality = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        CapabilityBoundingSet = "";
        AmbientCapabilities = "";
      }
      // lib.optionalAttrs (customReadWritePaths != [ ]) {
        ReadWritePaths = customReadWritePaths;
      }
      // lib.optionalAttrs (cfg.environmentFiles != [ ]) {
        EnvironmentFile = cfg.environmentFiles;
      };
    };
  };
}
