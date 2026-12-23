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

  defaultBaseDir = "/var/lib/plak-host";
  defaultStateDir = "${defaultBaseDir}/state";
  defaultConfigDir = "${defaultBaseDir}/config";

  outsideStateTree = p: p != null && p != defaultBaseDir && !(lib.hasPrefix "${defaultBaseDir}/" p);

  adminSocketDir = if cfg.adminSocket != null then builtins.dirOf cfg.adminSocket else null;

  customReadWritePaths = lib.unique (
    lib.optional (outsideStateTree cfg.stateDir) cfg.stateDir
    ++ lib.optional (outsideStateTree cfg.configDir) cfg.configDir
    ++ lib.optional (outsideStateTree adminSocketDir) "-${adminSocketDir}"
  );

  usesHome = common.touchesHome [
    cfg.stateDir
    cfg.configDir
    cfg.adminSocket
    cfg.gatewayKeyFile
    cfg.runnerEdgeKeyFile
    cfg.runnerRelayTokenFile
    cfg.tokensFile
    cfg.cookieKeyFile
    cfg.assetsDir
  ];
in
{
  options.services.plak-host = {
    enable = lib.mkEnableOption "Plak native actor host (plak-host)";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage pkgs;
      defaultText = lib.literalExpression "plak.packages.\${pkgs.stdenv.hostPlatform.system}.plak-host";
      description = "The plak-host package to run.";
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "plakhost";
      description = "Unprivileged system user running plak-host.";
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "plakhost";
      description = "System group for plak-host.";
    };
  }
  // common.mkHostConfigOptions {
    inherit defaultStateDir defaultConfigDir;
  };

  config = lib.mkIf cfg.enable {
    assertions = common.hostSecretAssertions "services.plak-host" cfg;

    users.users.${cfg.user} = lib.mkIf (cfg.user == "plakhost") {
      isSystemUser = true;
      group = cfg.group;
      home = defaultBaseDir;
      description = "Plak native actor host service user";
    };

    users.groups.${cfg.group} = lib.mkIf (cfg.group == "plakhost") { };

    # Publish a stable read-only symlink for operator commands:
    # `sudo -u plakhost plak-host status --config /etc/plak-host/host.toml`
    environment.etc."plak-host/host.toml".source = hostToml;

    systemd.services.plak-host = {
      description = "Plak native actor host";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      wantedBy = [ "multi-user.target" ];

      serviceConfig = {
        Type = "notify";
        User = cfg.user;
        Group = cfg.group;
        UMask = "0077";

        # StateDirectory entries are owned by User= with mode 0700 and writable
        # under ProtectSystem=strict (unlike ConfigurationDirectory, which stays
        # root-owned and read-only under ProtectSystem=strict).
        StateDirectory = [
          "plak-host"
          "plak-host/state"
          "plak-host/config"
        ];
        StateDirectoryMode = "0700";

        ExecStartPre = pkgs.writeShellScript "plak-host-prepare" ''
          set -euo pipefail
          ${pkgs.coreutils}/bin/install -d -m 0700 \
            ${lib.escapeShellArg cfg.stateDir} \
            ${lib.escapeShellArg cfg.configDir}
        '';
        ExecStart = "${lib.getExe cfg.package} serve --config ${hostToml}";

        # SIGTERM triggers orderly 1012 WebSocket close, active-turn quiesce,
        # and SQLite wal_checkpoint(TRUNCATE) before releasing host.lock.
        KillSignal = "SIGTERM";
        TimeoutStopSec = 90;

        # Accommodate per-session SQLite WAL FDs plus live `VACUUM INTO` backups.
        LimitNOFILE = 8192;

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
      };
    };
  };
}
