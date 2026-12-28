{
  nixpkgs,
  pkgs,
  packages,
  nixosModules,
  homeManagerModules,
}:

let
  inherit (pkgs) lib;
  isLinux = pkgs.stdenv.hostPlatform.isLinux;
  tomlFormat = pkgs.formats.toml { };
  common = import ./modules/common.nix { inherit lib; };

  # Valid RFC-8410 Ed25519 SPKI public key (12-byte DER prefix + 32 zero bytes,
  # base64url unpadded = 59 chars; strictly an offline schema-validation fixture).
  fixtureEd25519PubKey = "MCowBQYDK2VwAyEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
  fixtureHomeId = "00000000-0000-4000-8000-000000000001";
  fixtureMachineHash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

  # Pure NixOS module evaluation across all three nixosModules.
  nixosEval = nixpkgs.lib.nixosSystem {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [
      nixosModules.plak-host
      nixosModules.plak-gateway
      nixosModules.plak-runner
      {
        system.stateVersion = "25.05";
        boot.loader.grub.enable = false;
        fileSystems."/" = {
          device = "nodev";
          fsType = "tmpfs";
        };

        services.plak-host = {
          enable = true;
          webOrigin = "https://plak.example.test";
          listen = "127.0.0.1:8787";
          gatewayUrl = "http://127.0.0.1:8181";
          gatewayKeyFile = "/var/lib/plak-host/config/gateway.key";
          runnerEdgeKeyFile = "/var/lib/plak-host/config/runner-edge.key";
          runnerRelayTokenFile = "/var/lib/plak-host/config/runner-relay.token";
          tokensFile = "/var/lib/plak-host/config/tokens.toml";
          cookieKeyFile = "/var/lib/plak-host/config/cookie.key";
          lineWarmMs = 60000;
          maxOpenActors = 64;
          workerShards = 4;
          codeModeHeapMib = {
            javascript = 64;
            python = 128;
          };
          runners.build = {
            relay = "wss://plak.example.test/v1/private/${fixtureMachineHash}/${fixtureHomeId}";
            runnerKey = fixtureEd25519PubKey;
            runnerId = "r-00000000-0000-4000-8000-000000000002";
            machineId = fixtureMachineHash;
            os = "linux";
          };
        };

        services.plak-gateway = {
          enable = true;
          listenTcp = "127.0.0.1:8181";
          auditRetentionDays = 30;
          maxInflight = 256;
          maxInflightPerCaller = 128;
          maxInflightPerAccount = 16;
          openaiCompat.baseUrl = "http://127.0.0.1:8080/v1";
          mcp.docs.url = "https://mcp.example.test/mcp";
          environmentFiles = [ "/var/lib/plak-gateway/providers.env" ];
        };

        services.plak-runner = {
          enable = true;
          uid = 994;
          roots = [ "/srv/workspaces" ];
          hosts = [ fixtureHomeId ];
          idleExitSeconds = 300;
          edgeChannels = 64;
          edge = {
            url = "wss://plak.example.test/v1/private/${fixtureMachineHash}/${fixtureHomeId}";
            keyFile = "/var/lib/plak-runner/edge/runner.key";
            tokenFile = "/var/lib/plak-runner/edge/relay.token";
            hostKeys.${fixtureHomeId} = fixtureEd25519PubKey;
          };
        };
      }
    ];
  };

  # Negative security check: secret paths inside /nix/store must fail assertions.
  storeSecretEval = nixpkgs.lib.nixosSystem {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [
      nixosModules.plak-host
      {
        system.stateVersion = "25.05";
        boot.loader.grub.enable = false;
        fileSystems."/" = {
          device = "nodev";
          fsType = "tmpfs";
        };
        services.plak-host = {
          enable = true;
          webOrigin = "https://plak.example.test";
          gatewayKeyFile = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-secret";
        };
      }
    ];
  };

  # Minimal Home Manager option stubs so homeManagerModules evaluate purely
  # inside `nix flake check` without adding home-manager as a flake input.
  hmStubModule = {
    options = {
      assertions = lib.mkOption {
        type = lib.types.listOf lib.types.attrs;
        default = [ ];
      };
      home = {
        homeDirectory = lib.mkOption {
          type = lib.types.str;
          default = "/home/me";
        };
        packages = lib.mkOption {
          type = lib.types.listOf lib.types.package;
          default = [ ];
        };
      };
      xdg = {
        configHome = lib.mkOption {
          type = lib.types.str;
          default = "/home/me/.config";
        };
        dataHome = lib.mkOption {
          type = lib.types.str;
          default = "/home/me/.local/share";
        };
        stateHome = lib.mkOption {
          type = lib.types.str;
          default = "/home/me/.local/state";
        };
      };
      systemd.user.services = lib.mkOption {
        type = lib.types.attrsOf lib.types.attrs;
        default = { };
      };
    };
  };

  hmEval = lib.evalModules {
    specialArgs = { inherit pkgs; };
    modules = [
      hmStubModule
      homeManagerModules.plak-host
      homeManagerModules.plak-gateway
      homeManagerModules.plak-runner
      {
        services.plak-host = {
          enable = true;
          webOrigin = "http://127.0.0.1:8787";
          gatewayUrl = "http://127.0.0.1:8181";
          gatewayKeyFile = "/home/me/.plak/host/gateway.key";
        };

        services.plak-gateway = {
          enable = true;
          listenTcp = "127.0.0.1:8181";
          openaiCompat.baseUrl = "http://127.0.0.1:8080/v1";
        };

        services.plak-runner = {
          enable = true;
          roots = [ "/home/me/src" ];
          hosts = [ fixtureHomeId ];
          edge = {
            url = "ws://127.0.0.1:8787/v1/private/${fixtureMachineHash}/${fixtureHomeId}";
            keyFile = "/home/me/.plak/edge/runner.key";
            tokenFile = "/home/me/.plak/edge/relay.token";
            hostKeys.${fixtureHomeId} = fixtureEd25519PubKey;
          };
        };
      }
    ];
  };

  failedAssertions =
    eval: map (a: a.message) (builtins.filter (a: !a.assertion) eval.config.assertions);

  nixosRunnerRendered = common.renderRunnerConfig {
    cfg = nixosEval.config.services.plak-runner;
    defaultPath = "${lib.makeBinPath nixosEval.config.services.plak-runner.extraPackages}:/run/current-system/sw/bin:/usr/bin:/bin";
  };
  hmRunnerRendered = common.renderRunnerConfig {
    cfg = hmEval.config.services.plak-runner;
    defaultPath = "${lib.makeBinPath hmEval.config.services.plak-runner.extraPackages}:/run/current-system/sw/bin:/usr/bin:/bin";
  };

  nixosHostToml = tomlFormat.generate "nixos-host.toml" (
    common.renderHostConfig nixosEval.config.services.plak-host
  );
  nixosGatewayToml = tomlFormat.generate "nixos-gateway.toml" (
    common.renderGatewayConfig nixosEval.config.services.plak-gateway
  );
  nixosRunnerToml = tomlFormat.generate "nixos-runner.toml" nixosRunnerRendered;
  hmHostToml = tomlFormat.generate "hm-host.toml" (
    common.renderHostConfig hmEval.config.services.plak-host
  );
  hmGatewayToml = tomlFormat.generate "hm-gateway.toml" (
    common.renderGatewayConfig hmEval.config.services.plak-gateway
  );
  hmRunnerToml = tomlFormat.generate "hm-runner.toml" hmRunnerRendered;
in
lib.optionalAttrs isLinux {
  # Verify NixOS modules evaluate cleanly with expected systemd security,
  # service-owned directories, edge-runner linger wiring, and graceful drain.
  nixos-modules =
    let
      hostUnit = nixosEval.config.systemd.services.plak-host.serviceConfig;
      gwUnit = nixosEval.config.systemd.services.plak-gateway.serviceConfig;
      runnerSvc = nixosEval.config.systemd.services.plak-runner;
      runnerUnit = runnerSvc.serviceConfig;
      runnerUser = nixosEval.config.users.users.plakrunner;
      failures = failedAssertions nixosEval;
      storeSecretFailures = failedAssertions storeSecretEval;
    in
    assert failures == [ ];
    assert storeSecretFailures != [ ];
    assert hostUnit.Type == "notify";
    assert hostUnit.TimeoutStopSec == 90;
    assert hostUnit.LimitNOFILE == 8192;
    assert hostUnit.UMask == "0077";
    assert hostUnit.User == "plakhost";
    assert hostUnit.NoNewPrivileges == true;
    assert hostUnit.ProtectSystem == "strict";
    assert hostUnit.PrivateTmp == true;
    assert
      hostUnit.StateDirectory == [
        "plak-host"
        "plak-host/state"
        "plak-host/config"
      ];
    assert hostUnit.StateDirectoryMode == "0700";
    assert !(hostUnit ? ConfigurationDirectory);
    assert nixosEval.config.environment.etc."plak-host/host.toml".source != null;
    assert gwUnit.Type == "simple";
    assert gwUnit.UMask == "0077";
    assert gwUnit.User == "plakgw";
    assert gwUnit.NoNewPrivileges == true;
    assert gwUnit.ProtectSystem == "strict";
    assert gwUnit.PrivateTmp == true;
    assert
      gwUnit.StateDirectory == [
        "plak-gateway"
        "plak-gateway/state"
      ];
    assert gwUnit.StateDirectoryMode == "0700";
    assert !(gwUnit ? ConfigurationDirectory);
    assert runnerUnit.Type == "simple";
    assert runnerUnit.UMask == "0077";
    assert runnerUnit.OOMPolicy == "continue";
    assert runnerUnit.User == "plakrunner";
    assert runnerUnit.NoNewPrivileges == true;
    assert runnerUnit.ProtectSystem == "strict";
    assert runnerUnit.ProtectHome == "read-only";
    assert runnerUnit.PrivateTmp == true;
    assert runnerUser.linger == true;
    assert builtins.elem "user@994.service" runnerSvc.after;
    assert builtins.elem "-/srv/workspaces" runnerUnit.ReadWritePaths;
    assert nixosRunnerRendered ? path;
    pkgs.runCommand "check-nixos-modules" { } ''
      # Verify generated TOML files parse cleanly with the real binaries.
      ${lib.getExe packages.plak-host} status --dry-run --config ${nixosHostToml} >/dev/null

      tmp_gw="$TMPDIR/gw-home"
      mkdir -m 0700 "$tmp_gw"
      install -m 0600 ${nixosGatewayToml} "$tmp_gw/gateway.toml"
      PLAK_HOME="$tmp_gw" XDG_STATE_HOME="${common.effectiveGatewayStateRoot nixosEval.config.services.plak-gateway}" \
        ${lib.getExe packages.plak-gateway} status --dry-run >/dev/null

      tmp_runner="$TMPDIR/runner-home"
      mkdir -m 0700 "$tmp_runner" "$tmp_runner/runner"
      install -m 0600 ${nixosRunnerToml} "$tmp_runner/runner/runner.toml"
      PLAK_HOME="$tmp_runner" XDG_STATE_HOME="$tmp_runner/state" \
        ${lib.getExe packages.plak-runner} status >/dev/null

      touch "$out"
    '';

  # Verify Home Manager modules evaluate cleanly and emit valid systemd user
  # units and schema-compliant TOML configs.
  home-manager-modules =
    let
      hostSvc = hmEval.config.systemd.user.services.plak-host.Service;
      gwSvc = hmEval.config.systemd.user.services.plak-gateway.Service;
      runnerSvc = hmEval.config.systemd.user.services.plak-runner.Service;
      failures = failedAssertions hmEval;
    in
    assert failures == [ ];
    assert hostSvc.Type == "notify";
    assert hostSvc.TimeoutStopSec == 90;
    assert hostSvc.LimitNOFILE == 8192;
    assert hostSvc.UMask == "0077";
    assert gwSvc.Type == "simple";
    assert gwSvc.UMask == "0077";
    assert runnerSvc.Type == "simple";
    assert runnerSvc.UMask == "0077";
    assert runnerSvc.OOMPolicy == "continue";
    assert hmRunnerRendered ? path;
    pkgs.runCommand "check-home-manager-modules" { } ''
      ${lib.getExe packages.plak-host} status --dry-run --config ${hmHostToml} >/dev/null

      tmp_gw="$TMPDIR/hm-gw-home"
      mkdir -m 0700 "$tmp_gw"
      install -m 0600 ${hmGatewayToml} "$tmp_gw/gateway.toml"
      PLAK_HOME="$tmp_gw" XDG_STATE_HOME="${common.effectiveGatewayStateRoot hmEval.config.services.plak-gateway}" \
        ${lib.getExe packages.plak-gateway} status --dry-run >/dev/null

      tmp_runner="$TMPDIR/hm-runner-home"
      mkdir -m 0700 "$tmp_runner" "$tmp_runner/runner"
      install -m 0600 ${hmRunnerToml} "$tmp_runner/runner/runner.toml"
      PLAK_HOME="$tmp_runner" XDG_STATE_HOME="$tmp_runner/state" \
        ${lib.getExe packages.plak-runner} status >/dev/null

      touch "$out"
    '';

  # Verify all four x86_64-linux binaries are static-PIE musl ELFs and report --version.
  static-pie-binaries =
    pkgs.runCommand "check-static-pie-binaries"
      {
        nativeBuildInputs = [ pkgs.file ];
      }
      ''
        for bin in \
          ${lib.getExe packages.plak} \
          ${lib.getExe packages.plak-host} \
          ${lib.getExe packages.plak-gateway} \
          ${lib.getExe packages.plak-runner}
        do
          info="$(file -b "$bin")"
          echo "$bin: $info"
          case "$info" in
            *"static-pie linked"*) ;;
            *)
              echo "ERROR: expected static-pie linked ELF for $bin, got: $info" >&2
              exit 1
              ;;
          esac
          "$bin" --version >/dev/null
        done
        touch "$out"
      '';
}
