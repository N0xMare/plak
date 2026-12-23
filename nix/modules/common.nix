# Shared option definitions, validation helpers, and TOML renderers for
# Plak NixOS and Home Manager modules.
#
# Every TOML key emitted here maps 1-to-1 to the closed serde structs
# (`#[serde(deny_unknown_fields)]`) in:
#   - crates/hosting/plakd-native/src/config.rs      (host.toml)
#   - crates/hosting/plakd-gateway/src/server_config.rs (gateway.toml)
#   - crates/hosting/plakd-runner/src/home.rs + edge.rs (runner.toml)
{ lib }:

let
  inherit (lib) mkOption types filterAttrs optionalAttrs;

  # Secret file paths MUST be runtime strings, never Nix `path` values (which
  # would copy the file world-readably into /nix/store during evaluation).
  isStorePath =
    value:
    value != null
    && (
      lib.hasPrefix "/nix/store/" (toString value)
      || lib.hasPrefix "${builtins.storeDir}/" (toString value)
    );

  assertNotStorePath = name: value: {
    assertion = !(isStorePath value);
    message = "${name} must be a runtime file path outside /nix/store (never store secrets in the Nix store).";
  };

  assertAbsolutePath = name: value: {
    assertion = value == null || lib.hasPrefix "/" value;
    message = "${name} must be an absolute path.";
  };

  touchesHome =
    paths:
    builtins.any (
      p:
      p != null
      && (p == "/home" || p == "/root" || lib.hasPrefix "/home/" p || lib.hasPrefix "/root/" p)
    ) paths;

  compactAttrs = filterAttrs (_: v: v != null);

  # --- host.toml (crates/hosting/plakd-native/src/config.rs) ---

  hostMcpServerType = types.submodule {
    options = {
      url = mkOption {
        type = types.str;
        description = "Streamable HTTP MCP server endpoint URL.";
      };
      binding = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional service binding name.";
      };
      bearerSecret = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Deployment secret name holding the bearer token (name only, never a value).";
      };
      headers = mkOption {
        type = types.attrsOf types.str;
        default = { };
        description = "Non-secret headers sent on every MCP request.";
      };
      tools = mkOption {
        type = types.nullOr (types.listOf types.str);
        default = null;
        description = "Optional allowlist of tool names exposed by this MCP server.";
      };
      gateway = mkOption {
        type = types.bool;
        default = false;
        description = "Whether the credential gateway holds the bearer under account mcp-<id>.";
      };
      exposure = mkOption {
        type = types.enum [
          "deferred"
          "eager"
        ];
        default = "deferred";
        description = "How lines present this MCP server's tools.";
      };
    };
  };

  hostTemplateToolsType = types.submodule {
    options = {
      externalAgents = mkOption {
        type = types.nullOr types.bool;
        default = null;
        description = "Override root_external_agents for this template's root lines.";
      };
      mcp = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = "MCP server IDs enabled for this template.";
      };
      exposure = mkOption {
        type = types.attrsOf (
          types.enum [
            "deferred"
            "eager"
          ]
        );
        default = { };
        description = "Tool exposure override per namespace (sessions, web, image, amp, or mcp:<id>).";
      };
    };
  };

  hostRunnerEntryType = types.submodule {
    options = {
      relay = mkOption {
        type = types.str;
        description = "Exact relay route URL (wss://... or loopback ws://127.0.0.1:...).";
      };
      runnerKey = mkOption {
        type = types.str;
        description = "Runner's printed Ed25519 public key (base64url SPKI).";
      };
      runnerId = mkOption {
        type = types.str;
        description = "Runner's stable identity returned by pairing.";
      };
      machineId = mkOption {
        type = types.str;
        description = "Runner's physical machine identity hash returned by pairing.";
      };
      os = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional runner OS tag for the line prompt.";
      };
    };
  };

  mkHostConfigOptions =
    { defaultStateDir, defaultConfigDir }:
    {
      stateDir = mkOption {
        type = types.str;
        default = defaultStateDir;
        description = "Absolute directory holding actor SQLite stores, host.lock, and backups/ (mode 0700).";
      };
      configDir = mkOption {
        type = types.str;
        default = defaultConfigDir;
        description = "Absolute directory holding runtime private key/token files (mode 0700).";
      };
      listen = mkOption {
        type = types.str;
        default = "127.0.0.1:8787";
        description = "TCP bind address (<ip>:<port>) for HTTP/WebSocket ingress; wildcard binds are refused.";
      };
      adminSocket = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional absolute path for the owner-only (0600) Unix admin socket (defaults to <stateDir>/admin.sock).";
      };
      webOrigin = mkOption {
        type = types.str;
        example = "https://plak.example.com";
        description = "Canonical browser origin (https://<host>[:<port>] or loopback http://127.0.0.1:<port>).";
      };
      gatewayUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "http://127.0.0.1:8181";
        description = "Optional credential gateway endpoint (https:// or loopback/private/tailnet http://).";
      };
      gatewayKeyFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Runtime path to the 0600/0400 gateway caller key file (never in /nix/store). Defaults to <configDir>/gateway.key when gatewayUrl is set.";
      };
      runnerEdgeKeyFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Runtime path to the 0600/0400 host Ed25519 runner edge private key file (never in /nix/store). Defaults to <configDir>/runner-edge.key.";
      };
      runnerRelayTokenFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Runtime path to the 0600/0400 runner-link relay bearer token file (never in /nix/store). Defaults to <configDir>/runner-relay.token.";
      };
      tokensFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Runtime path to tokens.toml (mode 0600, never in /nix/store). Defaults to <configDir>/tokens.toml.";
      };
      cookieKeyFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Runtime path to cookie.key (mode 0600, never in /nix/store). Defaults to <configDir>/cookie.key.";
      };
      assetsDir = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional absolute path to a static web assets directory.";
      };
      lineWarmMs = mkOption {
        type = types.nullOr (types.ints.between 0 86400000);
        default = null;
        description = "Idle warm retention for open Line actors in milliseconds (0..=86400000).";
      };
      maxOpenActors = mkOption {
        type = types.nullOr (types.ints.between 1 16384);
        default = null;
        description = "Maximum concurrently open actor SQLite stores before LRU eviction (1..=16384).";
      };
      workerShards = mkOption {
        type = types.nullOr (types.ints.between 1 64);
        default = null;
        description = "Number of single-threaded LocalSet actor worker shards (1..=64).";
      };
      codeModeHeapMib = {
        javascript = mkOption {
          type = types.nullOr (types.ints.between 1 4096);
          default = null;
          description = "Code Mode JavaScript cell heap cap in MiB (1..=4096).";
        };
        python = mkOption {
          type = types.nullOr (types.ints.between 1 4096);
          default = null;
          description = "Code Mode Python cell heap cap in MiB (1..=4096).";
        };
      };
      lineTools = {
        rootExternalAgents = mkOption {
          type = types.bool;
          default = false;
          description = "Offer external agent tools on every root line unless overridden by template.";
        };
        externalAgentDefaultMode = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "Default agent_mode for external_agent_spawn when omitted.";
        };
        templates = mkOption {
          type = types.attrsOf hostTemplateToolsType;
          default = { };
          description = "Per-template line tool configuration.";
        };
        mcp = mkOption {
          type = types.attrsOf hostMcpServerType;
          default = { };
          description = "Streamable HTTP MCP servers keyed by server ID.";
        };
      };
      runners = mkOption {
        type = types.attrsOf hostRunnerEntryType;
        default = { };
        description = "Paired runners keyed by alias (from /admin/runners/<alias>/pair).";
      };
    };

  renderHostConfig =
    cfg:
    let
      heap = compactAttrs {
        inherit (cfg.codeModeHeapMib) javascript python;
      };
      renderMcp =
        _: m:
        compactAttrs {
          inherit (m) url;
          binding = if m.binding != null && m.binding != "" then m.binding else null;
          bearer_secret = m.bearerSecret;
          headers = if m.headers != { } then m.headers else null;
          inherit (m) tools;
          gateway = if m.gateway then true else null;
          exposure = if m.exposure != "deferred" then m.exposure else null;
        };
      renderTemplate =
        _: t:
        compactAttrs {
          external_agents = t.externalAgents;
          mcp = if t.mcp != [ ] then t.mcp else null;
          exposure = if t.exposure != { } then t.exposure else null;
        };
      lineTools = compactAttrs {
        root_external_agents = if cfg.lineTools.rootExternalAgents then true else null;
        external_agent_default_mode = cfg.lineTools.externalAgentDefaultMode;
        templates =
          if cfg.lineTools.templates != { } then lib.mapAttrs renderTemplate cfg.lineTools.templates else null;
        mcp = if cfg.lineTools.mcp != { } then lib.mapAttrs renderMcp cfg.lineTools.mcp else null;
      };
      renderRunner =
        _: r:
        compactAttrs {
          inherit (r) relay;
          runner_key = r.runnerKey;
          runner_id = r.runnerId;
          machine_id = r.machineId;
          inherit (r) os;
        };
    in
    compactAttrs {
      state_dir = cfg.stateDir;
      config_dir = cfg.configDir;
      inherit (cfg) listen;
      admin_socket = cfg.adminSocket;
      web_origin = cfg.webOrigin;
      gateway_url = cfg.gatewayUrl;
      gateway_key_file = cfg.gatewayKeyFile;
      runner_edge_key_file = cfg.runnerEdgeKeyFile;
      runner_relay_token_file = cfg.runnerRelayTokenFile;
      tokens_file = cfg.tokensFile;
      cookie_key_file = cfg.cookieKeyFile;
      assets_dir = cfg.assetsDir;
      line_warm_ms = cfg.lineWarmMs;
      max_open_actors = cfg.maxOpenActors;
      worker_shards = cfg.workerShards;
      code_mode_heap_mib = if heap != { } then heap else null;
      line_tools = if lineTools != { } then lineTools else null;
      runners = if cfg.runners != { } then lib.mapAttrs renderRunner cfg.runners else null;
    };

  hostSecretAssertions = prefix: cfg: [
    (assertNotStorePath "${prefix}.gatewayKeyFile" cfg.gatewayKeyFile)
    (assertNotStorePath "${prefix}.runnerEdgeKeyFile" cfg.runnerEdgeKeyFile)
    (assertNotStorePath "${prefix}.runnerRelayTokenFile" cfg.runnerRelayTokenFile)
    (assertNotStorePath "${prefix}.tokensFile" cfg.tokensFile)
    (assertNotStorePath "${prefix}.cookieKeyFile" cfg.cookieKeyFile)
    (assertAbsolutePath "${prefix}.stateDir" cfg.stateDir)
    (assertAbsolutePath "${prefix}.configDir" cfg.configDir)
    (assertAbsolutePath "${prefix}.adminSocket" cfg.adminSocket)
    (assertAbsolutePath "${prefix}.gatewayKeyFile" cfg.gatewayKeyFile)
    (assertAbsolutePath "${prefix}.runnerEdgeKeyFile" cfg.runnerEdgeKeyFile)
    (assertAbsolutePath "${prefix}.runnerRelayTokenFile" cfg.runnerRelayTokenFile)
    (assertAbsolutePath "${prefix}.tokensFile" cfg.tokensFile)
    (assertAbsolutePath "${prefix}.cookieKeyFile" cfg.cookieKeyFile)
    (assertAbsolutePath "${prefix}.assetsDir" cfg.assetsDir)
  ];

  # --- gateway.toml (crates/hosting/plakd-gateway/src/server_config.rs) ---

  gatewayMcpType = types.submodule {
    options = {
      url = mkOption {
        type = types.str;
        description = "Exact pinned MCP server URL (https:// or loopback http://127.0.0.1 / [::1]).";
      };
    };
  };

  mkGatewayConfigOptions =
    {
      defaultStateDir,
      defaultSocket,
    }:
    {
      stateDir = mkOption {
        type = types.str;
        default = defaultStateDir;
        description = "Product home (PLAK_HOME) holding gateway.toml, gateway/, and secrets/ (mode 0700).";
      };
      stateRoot = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "XDG_STATE_HOME / state_root holding plak/subscriptions/ (defaults to <stateDir>/state).";
      };
      socket = mkOption {
        type = types.nullOr types.str;
        default = defaultSocket;
        description = "Absolute Unix admin/local socket path. When null, plak-gateway uses $XDG_RUNTIME_DIR/plak/gateway.sock.";
      };
      listenTcp = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "127.0.0.1:8181";
        description = "Optional TCP listener (<ip>:<port>); must be loopback or Tailnet unless allowNonTailnet is true.";
      };
      auditRetentionDays = mkOption {
        type = types.nullOr (types.ints.between 1 365);
        default = null;
        description = "Audit log retention in days (1..=365, default 30).";
      };
      maxInflight = mkOption {
        type = types.nullOr (types.ints.between 1 4294967295);
        default = null;
        description = "Maximum total in-flight relays across all callers (1..=4294967295, default 256).";
      };
      maxInflightPerCaller = mkOption {
        type = types.nullOr (types.ints.between 1 4294967295);
        default = null;
        description = "Maximum in-flight relays per caller (1..=4294967295, default 128).";
      };
      maxInflightPerAccount = mkOption {
        type = types.nullOr (types.ints.between 1 64);
        default = null;
        description = "Maximum in-flight model relays per gateway account (1..=64, default 16).";
      };
      maxRequestBodyBytes = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = "Maximum accepted HTTP request body size in bytes.";
      };
      allowNonTailnet = mkOption {
        type = types.bool;
        default = false;
        description = "Allow listenTcp on non-loopback, non-Tailnet private addresses (wildcard binds remain refused).";
      };
      openaiCompat = {
        baseUrl = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "http://127.0.0.1:8080/v1";
          description = "Optional base URL for the openai-compat Chat Completions relay.";
        };
      };
      mcp = mkOption {
        type = types.attrsOf gatewayMcpType;
        default = { };
        description = "MCP servers whose bearer tokens the gateway holds (keyed by line tool ID [a-z][a-z0-9_]*).";
      };
      environmentFiles = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = "Runtime EnvironmentFile paths (e.g. from agenix/sops-nix) supplying optional provider API key overrides (never in /nix/store).";
      };
    };

  effectiveGatewayStateRoot =
    cfg: if cfg.stateRoot != null then cfg.stateRoot else "${cfg.stateDir}/state";

  renderGatewayConfig =
    cfg:
    compactAttrs {
      inherit (cfg) socket;
      listen_tcp = cfg.listenTcp;
      state_root = effectiveGatewayStateRoot cfg;
      audit_retention_days = cfg.auditRetentionDays;
      max_inflight = cfg.maxInflight;
      max_inflight_per_caller = cfg.maxInflightPerCaller;
      max_inflight_per_account = cfg.maxInflightPerAccount;
      max_request_body_bytes = cfg.maxRequestBodyBytes;
      allow_non_tailnet = if cfg.allowNonTailnet then true else null;
      openai_compat =
        if cfg.openaiCompat.baseUrl != null then { base_url = cfg.openaiCompat.baseUrl; } else null;
      mcp = if cfg.mcp != { } then lib.mapAttrs (_: m: { inherit (m) url; }) cfg.mcp else null;
    };

  gatewaySecretAssertions =
    prefix: cfg:
    [
      (assertAbsolutePath "${prefix}.stateDir" cfg.stateDir)
      (assertAbsolutePath "${prefix}.stateRoot" cfg.stateRoot)
      (assertAbsolutePath "${prefix}.socket" cfg.socket)
    ]
    ++ map (f: assertNotStorePath "${prefix}.environmentFiles" f) cfg.environmentFiles
    ++ map (f: assertAbsolutePath "${prefix}.environmentFiles" f) cfg.environmentFiles;

  # --- runner.toml (crates/hosting/plakd-runner/src/home.rs + edge.rs) ---

  runnerEdgeType = types.submodule {
    options = {
      url = mkOption {
        type = types.str;
        example = "wss://plak.example.com/v1/private/<machine-sha256>/<home-uuid>";
        description = "Canonical relay route URL (wss://... or loopback ws://127.0.0.1:...).";
      };
      keyFile = mkOption {
        type = types.str;
        description = "Runtime path to the runner's 0600/0400 Ed25519 private key file in a 0700 directory (never in /nix/store).";
      };
      tokenFile = mkOption {
        type = types.str;
        description = "Runtime path to the 0600/0400 relay bearer token file in a 0700 directory (never in /nix/store).";
      };
      hostKeys = mkOption {
        type = types.attrsOf types.str;
        default = { };
        description = "Pinned host Ed25519 public keys keyed by lowercase host home UUID.";
      };
    };
  };

  mkRunnerConfigOptions =
    { defaultStateDir }:
    {
      stateDir = mkOption {
        type = types.str;
        default = defaultStateDir;
        description = "Product home (PLAK_HOME) whose runner/ subdirectory holds runner.toml and build state (mode 0700).";
      };
      roots = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "/srv/workspaces" ];
        description = "Absolute workspace root directories hosts are permitted to select.";
      };
      copies = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional absolute directory for mirrored workspace copies carried from another runner.";
      };
      path = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional PATH string exported to commands spawned by the runner daemon.";
      };
      home = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional HOME path exported to commands spawned by the runner daemon.";
      };
      hosts = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = "Allowlisted lowercase host home UUIDs permitted to bind this runner.";
      };
      idleExitSeconds = mkOption {
        type = types.nullOr types.ints.unsigned;
        default = null;
        description = "Seconds an idle runner daemon stays alive after its last host disconnects (default 300).";
      };
      edge = mkOption {
        type = types.nullOr runnerEdgeType;
        default = null;
        description = "Optional outbound edge relay uplink configuration ([edge] in runner.toml).";
      };
      edgeChannels = mkOption {
        type = types.nullOr (types.ints.between 1 128);
        default = null;
        description = "Optional hosted relay channel cap exported via PLAK_RUNNER_EDGE_CHANNELS (1..=128).";
      };
      mode = mkOption {
        type = types.enum [
          "edge"
          "serve"
        ];
        default = "edge";
        description = "Service execution mode: `edge` (recommended persistent mode) runs `plak-runner connect --edge` and spawns the daemon on demand; `serve` runs `plak-runner serve` directly until idle exit or SIGTERM.";
      };
    };

  renderRunnerConfig =
    {
      cfg,
      defaultPath ? null,
    }:
    let
      effectivePath = if cfg.path != null then cfg.path else defaultPath;
    in
    compactAttrs {
      inherit (cfg) roots copies home;
      path = effectivePath;
      hosts = if cfg.hosts != [ ] then cfg.hosts else null;
      idle_exit_seconds = cfg.idleExitSeconds;
      edge =
        if cfg.edge != null then
          compactAttrs {
            inherit (cfg.edge) url;
            key_file = cfg.edge.keyFile;
            token_file = cfg.edge.tokenFile;
            host_keys = if cfg.edge.hostKeys != { } then cfg.edge.hostKeys else null;
          }
        else
          null;
    };

  runnerSecretAssertions =
    prefix: cfg:
    [
      (assertAbsolutePath "${prefix}.stateDir" cfg.stateDir)
      (assertAbsolutePath "${prefix}.copies" cfg.copies)
      {
        assertion = cfg.roots != [ ];
        message = "${prefix}.roots must list at least one absolute workspace root directory.";
      }
      {
        assertion = cfg.mode != "edge" || cfg.edge != null;
        message = "${prefix}.edge must be configured when ${prefix}.mode = \"edge\".";
      }
    ]
    ++ map (r: assertAbsolutePath "${prefix}.roots" r) cfg.roots
    ++ lib.optionals (cfg.edge != null) [
      (assertNotStorePath "${prefix}.edge.keyFile" cfg.edge.keyFile)
      (assertNotStorePath "${prefix}.edge.tokenFile" cfg.edge.tokenFile)
      (assertAbsolutePath "${prefix}.edge.keyFile" cfg.edge.keyFile)
      (assertAbsolutePath "${prefix}.edge.tokenFile" cfg.edge.tokenFile)
    ];
in
{
  inherit
    isStorePath
    assertNotStorePath
    assertAbsolutePath
    touchesHome
    mkHostConfigOptions
    renderHostConfig
    hostSecretAssertions
    mkGatewayConfigOptions
    effectiveGatewayStateRoot
    renderGatewayConfig
    gatewaySecretAssertions
    mkRunnerConfigOptions
    renderRunnerConfig
    runnerSecretAssertions
    ;
}
