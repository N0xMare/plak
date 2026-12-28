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

  defaultStateDir = "${config.xdg.dataHome}/plak-runner";
  stateHome = "${cfg.stateDir}/state";

  execCommand =
    if cfg.mode == "edge" then
      "${lib.getExe cfg.package} connect --edge"
    else
      "${lib.getExe cfg.package} serve";
in
{
  options.services.plak-runner = {
    enable = lib.mkEnableOption "Plak workspace runner user service (Linux systemd --user)";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage pkgs;
      defaultText = lib.literalExpression "plak.packages.\${pkgs.stdenv.hostPlatform.system}.plak-runner";
      description = "The plak-runner package to run.";
    };

    extraPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [
        pkgs.git
        pkgs.jujutsu
      ];
      defaultText = lib.literalExpression "[ pkgs.git pkgs.jujutsu ]";
      description = "Packages prepended to the runner user service PATH and rendered into runner.toml `path` when `path` is unset (git and jj are included by default).";
    };
  }
  // common.mkRunnerConfigOptions {
    inherit defaultStateDir;
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = pkgs.stdenv.hostPlatform.isLinux;
        message = "services.plak-runner Home Manager module targets Linux systemd --user services only.";
      }
    ]
    ++ common.runnerSecretAssertions "services.plak-runner" cfg;

    home.packages = [ cfg.package ];

    systemd.user.services.plak-runner = {
      Unit = {
        Description = "Plak workspace runner";
        After = [ "network-online.target" ];
        Wants = [ "network-online.target" ];
      };

      Service = {
        Type = "simple";
        UMask = "0077";
        Environment = [
          "PLAK_HOME=${cfg.stateDir}"
          "XDG_STATE_HOME=${stateHome}"
          "PATH=${lib.makeBinPath cfg.extraPackages}:/run/current-system/sw/bin:/usr/bin:/bin"
        ]
        ++ lib.optional (cfg.edgeChannels != null) "PLAK_RUNNER_EDGE_CHANNELS=${toString cfg.edgeChannels}";

        # runner.toml is opened with O_NOFOLLOW inside $PLAK_HOME/runner/ (mode 0700),
        # so it must be installed as a regular owned file rather than a symlink.
        ExecStartPre = toString (
          pkgs.writeShellScript "plak-runner-prepare" ''
            set -euo pipefail
            ${pkgs.coreutils}/bin/install -d -m 0700 \
              ${lib.escapeShellArg cfg.stateDir} \
              ${lib.escapeShellArg "${cfg.stateDir}/runner"} \
              ${lib.escapeShellArg stateHome}
            ${pkgs.coreutils}/bin/install -m 0600 ${runnerToml} ${lib.escapeShellArg "${cfg.stateDir}/runner/runner.toml"}
          ''
        );
        ExecStart = execCommand;

        # In `serve` mode every session's jobs run in this unit. One job the
        # kernel kills for memory must not stop the others.
        OOMPolicy = "continue";
        KillSignal = "SIGTERM";
        TimeoutStopSec = 30;

        Restart = "on-failure";
        RestartSec = 5;
      };

      Install = {
        WantedBy = [ "default.target" ];
      };
    };
  };
}
