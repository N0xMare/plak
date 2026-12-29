{ defaultPackage }:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.plak-runner;
  common = import ../common.nix { inherit lib; };
  tomlFormat = pkgs.formats.toml { };

  defaultPath =
    if cfg.extraPackages != [ ] then
      "${lib.makeBinPath cfg.extraPackages}:/run/current-system/sw/bin:/usr/bin:/bin"
    else
      null;

  runnerToml = tomlFormat.generate "runner.toml" (
    common.renderRunnerConfig {
      inherit cfg defaultPath;
    }
  );

  defaultStateDir = "/var/lib/plak-runner";
  stateHome = "${cfg.stateDir}/state";

  # Prefix workspace roots with `-` so systemd does not fail with 226/NAMESPACE
  # on first boot before an operator creates a root directory.
  readWritePaths = lib.unique (
    map (r: "-${r}") cfg.roots
    ++ lib.optional (cfg.copies != null) "-${cfg.copies}"
    ++ lib.optional (cfg.stateDir != defaultStateDir) cfg.stateDir
  );

  usesHome = common.touchesHome (
    cfg.roots
    ++ [
      cfg.stateDir
      cfg.copies
    ]
    ++ lib.optionals (cfg.edge != null) [
      cfg.edge.keyFile
      cfg.edge.tokenFile
    ]
  );

  # Under systemd on Linux, `plak-runner connect --edge` spawns the on-demand
  # `plak-runner serve` daemon via `systemd-run --user` (so active jobs survive
  # uplink restarts). Resolve the service user's lingering runtime bus here.
  edgeStartScript = pkgs.writeShellScript "plak-runner-edge-start" ''
    set -euo pipefail
    uid="$(${pkgs.coreutils}/bin/id -u)"
    export XDG_RUNTIME_DIR="/run/user/$uid"
    export DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus"
    exec ${lib.getExe cfg.package} connect --edge
  '';

  execCommand =
    if cfg.mode == "edge" then
      toString edgeStartScript
    else
      "${lib.getExe cfg.package} serve";
in
{
  options.services.plak-runner = {
    enable = lib.mkEnableOption "Plak workspace runner (plak-runner)";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage pkgs;
      defaultText = lib.literalExpression "plak.packages.\${pkgs.stdenv.hostPlatform.system}.plak-runner";
      description = "The plak-runner package to run.";
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "plakrunner";
      description = "Unprivileged system user running plak-runner.";
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "plakrunner";
      description = "System group for plak-runner.";
    };

    uid = lib.mkOption {
      type = lib.types.nullOr lib.types.ints.positive;
      default = null;
      description = "Optional fixed UID for the runner user so systemd orders plak-runner after user@<uid>.service in edge mode.";
    };

    extraPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [
        pkgs.git
        pkgs.jujutsu
      ];
      defaultText = lib.literalExpression "[ pkgs.git pkgs.jujutsu ]";
      description = "Packages added to the runner service PATH and rendered into runner.toml `path` when `path` is unset (git and jj are included by default).";
    };
  }
  // common.mkRunnerConfigOptions {
    inherit defaultStateDir;
  };

  config = lib.mkIf cfg.enable {
    assertions = common.runnerSecretAssertions "services.plak-runner" cfg;

    users.users.${cfg.user} =
      lib.mkMerge [
        (lib.mkIf (cfg.user == "plakrunner") {
          isSystemUser = true;
          group = cfg.group;
          home = cfg.stateDir;
          description = "Plak workspace runner service user";
        })
        (lib.mkIf (cfg.uid != null) {
          uid = cfg.uid;
        })
        # Edge mode uses `systemd-run --user` to launch the detached job daemon
        # in the runner user's manager so active jobs survive uplink restarts.
        (lib.mkIf (cfg.mode == "edge") {
          linger = lib.mkDefault true;
        })
      ];

    users.groups.${cfg.group} = lib.mkIf (cfg.group == "plakrunner") { };

    systemd.services.plak-runner = {
      description = "Plak workspace runner";
      after =
        [ "network-online.target" ]
        ++ lib.optional (cfg.mode == "edge") "systemd-logind.service"
        ++ lib.optional (cfg.mode == "edge" && cfg.uid != null) "user@${toString cfg.uid}.service";
      wants =
        [ "network-online.target" ]
        ++ lib.optional (cfg.mode == "edge") "systemd-logind.service"
        ++ lib.optional (cfg.mode == "edge" && cfg.uid != null) "user@${toString cfg.uid}.service";
      wantedBy = [ "multi-user.target" ];

      path = cfg.extraPackages ++ lib.optional (cfg.mode == "edge") pkgs.systemd;

      environment = {
        PLAK_HOME = cfg.stateDir;
        XDG_STATE_HOME = stateHome;
      }
      // lib.optionalAttrs (cfg.edgeChannels != null) {
        PLAK_RUNNER_EDGE_CHANNELS = toString cfg.edgeChannels;
      };

      serviceConfig = {
        Type = "simple";
        User = cfg.user;
        Group = cfg.group;
        UMask = "0077";

        StateDirectory = [
          "plak-runner"
          "plak-runner/runner"
          "plak-runner/edge"
          "plak-runner/state"
        ];
        StateDirectoryMode = "0700";

        # runner.toml is opened with O_NOFOLLOW inside $PLAK_HOME/runner/ (mode 0700),
        # so it is installed as a regular owned file (overwriting any imperative edits).
        ExecStartPre = pkgs.writeShellScript "plak-runner-prepare" ''
          set -euo pipefail
          ${pkgs.coreutils}/bin/install -d -m 0700 \
            ${lib.escapeShellArg cfg.stateDir} \
            ${lib.escapeShellArg "${cfg.stateDir}/runner"} \
            ${lib.escapeShellArg "${cfg.stateDir}/edge"} \
            ${lib.escapeShellArg stateHome}
          ${pkgs.coreutils}/bin/install -m 0600 ${runnerToml} ${lib.escapeShellArg "${cfg.stateDir}/runner/runner.toml"}
        '';
        ExecStart = execCommand;

        # In `serve` mode every session's jobs run in this unit. One job the
        # kernel kills for memory must not stop the others.
        OOMPolicy = "continue";
        KillSignal = "SIGTERM";
        TimeoutStopSec = 30;

        Restart = "on-failure";
        RestartSec = 5;

        # Hardening for the uplink/service process.
        # In `edge` mode, `ProtectHome = true` would hide `/run/user/$uid/bus`
        # (per systemd.exec(5)), blocking `systemd-run --user`; `"read-only"`
        # keeps `/home` and `/root` read-only while allowing Unix socket connect
        # to `/run/user/$uid/bus`. Note also that the on-demand job daemon runs
        # in the lingering `plakrunner` user manager rather than inside this
        # unit's ProtectSystem sandbox.
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome =
          if usesHome then
            false
          else if cfg.mode == "edge" then
            "read-only"
          else
            true;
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
        ReadWritePaths = readWritePaths;
      };
    };
  };
}
