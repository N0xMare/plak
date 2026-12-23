# Nix flake, NixOS, and Home Manager

Plak ships a first-class Nix flake (`flake.nix`) supporting `x86_64-linux` and
`aarch64-darwin`. It reads `./rust-toolchain.toml` and `./Cargo.lock` directly
so toolchain and crate versions never drift from the repository.

## Packages

Each binary builds in its own isolated Cargo package resolution (`-p <pkg>`)
preserving Spec 06 §6.1 linkage isolation. On `x86_64-linux`, all four
executables build as static-PIE musl ELFs (`x86_64-unknown-linux-musl`); on
`aarch64-darwin`, they build natively in release mode.

| Output | Binary | Role |
| --- | --- | --- |
| `.#default` / `.#plak` | `plak` | Command-line client |
| `.#plak-host` | `plak-host` | Standalone native actor host |
| `.#plak-gateway` | `plak-gateway` | Standalone credential gateway |
| `.#plak-runner` | `plak-runner` | Standalone workspace runner |

Install the CLI into your Nix profile:

```sh
nix profile install github:N0xMare/plak
```

Or install individual service binaries:

```sh
nix profile install github:N0xMare/plak#plak-host
nix profile install github:N0xMare/plak#plak-gateway
nix profile install github:N0xMare/plak#plak-runner
```

Run a one-off CLI command without installing:

```sh
nix run github:N0xMare/plak -- --version
```

Build locally from a checkout:

```sh
nix build .#plak .#plak-host .#plak-gateway .#plak-runner
```

## Development shell

Enter the repository dev shell with the pinned Rust toolchain from
`./rust-toolchain.toml`, `clippy`, `rustfmt`, `llvm-tools`, the
`wasm32-unknown-unknown` target (plus `x86_64-unknown-linux-musl` on Linux),
unwrapped Clang exported as `CC_wasm32_unknown_unknown` (for `ring` on
`wasm32`), `musl-gcc` / `rust-lld` on Linux, `just`, `jj`, `python3`,
`nodejs`, `pkg-config`, and `git`:

```sh
nix develop
```

Exact pins for `workerd`, `ruff`, `cargo-nextest`, `cargo-deny`,
`wasm-bindgen-cli`, and `wasm-opt` stay exclusively in
`tools/gate/dev-tools.pins` (not duplicated in `flake.nix`). Note that
`nix develop` provides Rust `1.100.0` and the `wasm32-unknown-unknown` /
`x86_64-unknown-linux-musl` targets directly without `rustup`, so `cargo`,
`cargo clippy`, and musl/wasm builds work immediately inside the shell.
`just dev-tools install` currently expects `rustup` on `PATH` when installing
the pinned gate binaries into `.dev-tools/`; if you run the full gate suite
inside `nix develop`, point `PLAK_DEV_TOOLS` at an existing `.dev-tools`
prefix or install the pins listed in `tools/gate/dev-tools.pins`.

## Consuming as a flake input

Add Plak to your NixOS or Home Manager `flake.nix`:

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    plak = {
      url = "github:N0xMare/plak";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { nixpkgs, plak, ... }: {
    nixosConfigurations.example = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        plak.nixosModules.plak-host
        plak.nixosModules.plak-gateway
        plak.nixosModules.plak-runner
        ./configuration.nix
      ];
    };
  };
}
```

## Secret-file discipline (zero secrets in `/nix/store`)

Plak never reads inline secrets from `host.toml`, `gateway.toml`, or
`runner.toml`, and every NixOS and Home Manager module enforces the same rule
at evaluation time:

- All credential options (`gatewayKeyFile`, `runnerEdgeKeyFile`,
  `runnerRelayTokenFile`, `tokensFile`, `cookieKeyFile`, `edge.keyFile`,
  `edge.tokenFile`, `environmentFiles`) accept **runtime file path strings**
  only — never Nix path literals — and fail evaluation if a path points into
  `/nix/store`.
- Plak enforces strict local file custody (`O_NOFOLLOW` with ancestor symlink
  rejection, single-link regular file `nlink == 1`, owned by the service UID,
  mode `0400` or `0600`, inside an owned `0700` parent directory). Because of
  these checks:
  - Do **not** point Plak at symlinked paths such as `/run/agenix/<name>` or
    `/run/secrets/<name>`, or at root-owned directories/files such as
    `/run/agenix.d/*` or systemd `LoadCredential=` files in
    `$CREDENTIALS_DIRECTORY`.
  - With **`agenix`**, set `symlink = false` and write directly into the
    service-owned `0700` directory:

    ```nix
    age.secrets.plak-gateway-key = {
      file = ./secrets/plak-gateway-key.age;
      path = "/var/lib/plak-host/config/gateway.key";
      owner = "plakhost";
      group = "plakhost";
      mode = "0400";
      symlink = false;
    };
    ```

  - With **`sops-nix`**, `sops.secrets.<name>.path` creates a symlink into
    `/run/secrets.d/<gen>/` (and `/run/secrets` itself is a symlink), both of
    which Plak's `O_NOFOLLOW` custody check refuses. Stage a regular `0400`
    copy owned by the service user inside its `0700` directory via a NixOS
    activation script or a privileged (`+`) systemd `ExecStartPre` drop-in:

    ```sh
    install -d -o plakhost -g plakhost -m 0700 /var/lib/plak-host/config
    install -o plakhost -g plakhost -m 0400 /run/secrets/plak-gateway-key /var/lib/plak-host/config/gateway.key
    ```
- Never place `plak-host`, `plak-gateway`, and `plak-runner` under the same OS
  user. The NixOS modules default to separate unprivileged system users
  (`plakhost`, `plakgw`, `plakrunner`) with `UMask=0077`, service-owned `0700`
  state directories, `NoNewPrivileges=true`, `ProtectSystem=strict`, and
  `PrivateTmp=true`.

## NixOS modules

Three independent modules are exported under `nixosModules`:
`plak-host`, `plak-gateway`, and `plak-runner`. Follow the trust split in
[self-hosting.md](self-hosting.md) — run `plak-gateway` on a dedicated
credential host when possible, and keep `plak-runner` isolated from host and
gateway state.

### `nixosModules.plak-host`

By default, `plak-host` stores actor SQLite databases in
`/var/lib/plak-host/state` and runtime key/token files in
`/var/lib/plak-host/config` (both created under `StateDirectory=` with mode
`0700` owned by `plakhost`). A read-only symlink to the rendered `host.toml`
is published at `/etc/plak-host/host.toml` for operator commands.

```nix
{
  services.plak-host = {
    enable = true;
    listen = "127.0.0.1:8787";
    webOrigin = "https://plak.example.com";

    gatewayUrl = "http://127.0.0.1:8181";
    gatewayKeyFile = "/var/lib/plak-host/config/gateway.key";
    runnerEdgeKeyFile = "/var/lib/plak-host/config/runner-edge.key";
    runnerRelayTokenFile = "/var/lib/plak-host/config/runner-relay.token";
    tokensFile = "/var/lib/plak-host/config/tokens.toml";
    cookieKeyFile = "/var/lib/plak-host/config/cookie.key";

    lineWarmMs = 3600000;
    maxOpenActors = 128;
    workerShards = 4;
    codeModeHeapMib = {
      javascript = 64;
      python = 128;
    };

    # Populate after pairing via POST /admin/runners/<alias>/pair:
    # runners.build = {
    #   relay = "wss://plak.example.com/v1/private/<machine-sha256>/<home-uuid>";
    #   runnerKey = "<runner-ed25519-public-key>";
    #   runnerId = "r-...";
    #   machineId = "<machine-sha256>";
    #   os = "linux";
    # };
  };
}
```

Run operator verbs as the `plakhost` user using the published config symlink:

```sh
sudo -u plakhost plak-host status --config /etc/plak-host/host.toml
sudo -u plakhost plak-host doctor --config /etc/plak-host/host.toml
```

Even though `/etc/plak-host/host.toml` points into the read-only `/nix/store`,
`plak-host` stores dynamically paired runners in `runners_file` (default
`/var/lib/plak-host/state/runners.toml`, mode `0600`), which is already
writable under `StateDirectory = [ "plak-host" "plak-host/state" "plak-host/config" ]`. You can
pair and remove runners live with **zero host restart** via
`sudo -u plakhost plak-host runner invite|pair|list|rm --config /etc/plak-host/host.toml`
(see [Native self-hosting](self-hosting.md#pair-a-runner)); any static
`services.plak-host.runners.*` entries in `host.toml` always take precedence.

### `nixosModules.plak-gateway`

```nix
{
  services.plak-gateway = {
    enable = true;
    listenTcp = "127.0.0.1:8181";
    auditRetentionDays = 30;
    maxInflight = 256;
    maxInflightPerCaller = 128;
    maxInflightPerAccount = 16;

    # Optional local/LAN OpenAI-compatible Chat Completions endpoint:
    # openaiCompat.baseUrl = "http://127.0.0.1:8080/v1";

    # Optional MCP servers whose bearer tokens the gateway holds:
    # mcp.docs.url = "https://mcp.example.com/mcp";

    # Optional runtime EnvironmentFile (never in /nix/store) for API key overrides:
    # environmentFiles = [ "/var/lib/plak-gateway/providers.env" ];
  };
}
```

Run operator verbs as the `plakgw` user with the same environment:

```sh
sudo -u plakgw env \
  PLAK_HOME=/var/lib/plak-gateway \
  XDG_STATE_HOME=/var/lib/plak-gateway/state \
  XDG_RUNTIME_DIR=/run/plak-gateway \
  plak-gateway check
```

### `nixosModules.plak-runner`

```nix
{
  services.plak-runner = {
    enable = true;
    # Optional fixed UID (choose an unused UID on your host) so systemd orders
    # plak-runner after user@<uid>.service:
    uid = 994;
    roots = [ "/srv/workspaces" ];
    hosts = [ "00000000-0000-4000-8000-000000000001" ];
    idleExitSeconds = 300;
    edgeChannels = 64;

    edge = {
      url = "wss://plak.example.com/v1/private/<machine-sha256>/00000000-0000-4000-8000-000000000001";
      keyFile = "/var/lib/plak-runner/edge/runner.key";
      tokenFile = "/var/lib/plak-runner/edge/relay.token";
      hostKeys = {
        "00000000-0000-4000-8000-000000000001" = "<host-ed25519-public-key>";
      };
    };
  };
}
```

Important NixOS `plak-runner` details:

- **`O_NOFOLLOW` and declarative `runner.toml`:** `plak-runner` opens
  `runner.toml` with `O_NOFOLLOW`, so `ExecStartPre` installs the rendered
  file with mode `0600` inside `/var/lib/plak-runner/runner/runner.toml` on
  every service start. Declare `hosts` and `edge.hostKeys` in Nix rather than
  editing `runner.toml` imperatively with `plak-runner allow`.
- **Managed edge daemon (`mode = "edge"`):** Under systemd on Linux,
  `plak-runner connect --edge` spawns the on-demand `plak-runner serve` daemon
  as a transient user service (`systemd-run --user`) so active jobs survive
  uplink restarts. The module enables `users.users.<user>.linger = true`,
  exports `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` for the runner UID,
  and orders after `systemd-logind.service` (and `user@<uid>.service` when
  `uid` is set). Because workspace jobs run in that lingering `plakrunner`
  user manager rather than inside the uplink unit's `ProtectSystem` sandbox,
  always keep `plakrunner` as a dedicated OS user separate from `plakhost` and
  `plakgw`.
- **`extraPackages` and `path`:** When `path` is unset, `extraPackages`
  (defaulting to `[ pkgs.git pkgs.jujutsu ]`) is rendered into `runner.toml`'s
  `path` key so workspace commands inherit `git`, `jj`, and any extra toolchains
  without depending on a login-shell probe.
- **`mode = "serve"`:** Runs `plak-runner serve` directly, which exits with
  status `0` after `idleExitSeconds` when idle. Use `mode = "edge"` for a
  persistent outbound runner service.

## Home Manager modules (Linux `systemd --user`)

Three Linux user-service modules are exported under `homeManagerModules`:
`plak-host`, `plak-gateway`, and `plak-runner`. They share the exact same TOML
schemas, `UMask=0077`, secret-path assertions, and graceful `SIGTERM` drain
behavior as the NixOS modules, using `systemd.user.services`. (macOS
`darwinModules` are intentionally omitted.)

**Preserve the three-way trust split:** Do not enable `plak-gateway`,
`plak-host`, and `plak-runner` under the same OS user account. A runner shell
can read everything its OS user can read, so run each role under its own user
or machine.

### Example: runner-only Home Manager account

```nix
{ plak, ... }:
{
  imports = [ plak.homeManagerModules.plak-runner ];

  services.plak-runner = {
    enable = true;
    roots = [ "/home/me/src" ];
    hosts = [ "00000000-0000-4000-8000-000000000001" ];
    edge = {
      url = "wss://plak.example.com/v1/private/<machine-sha256>/00000000-0000-4000-8000-000000000001";
      keyFile = "/home/me/.plak/edge/runner.key";
      tokenFile = "/home/me/.plak/edge/relay.token";
      hostKeys = {
        "00000000-0000-4000-8000-000000000001" = "<host-ed25519-public-key>";
      };
    };
  };
}
```

### Example: host-only Home Manager account

```nix
{ plak, ... }:
{
  imports = [ plak.homeManagerModules.plak-host ];

  services.plak-host = {
    enable = true;
    webOrigin = "https://plak.example.com";
    gatewayUrl = "http://100.64.0.10:8181";
    gatewayKeyFile = "/home/me/.plak/host/gateway.key";
  };
}
```

### Example: gateway-only Home Manager account

```nix
{ plak, ... }:
{
  imports = [ plak.homeManagerModules.plak-gateway ];

  services.plak-gateway = {
    enable = true;
    listenTcp = "100.64.0.10:8181";
  };
}
```

## Graceful upgrades with `nixos-rebuild switch`

Both the NixOS and Home Manager `plak-host` units set:

- `Type=notify` (`plak-host` emits `sd_notify("READY=1")` only after acquiring
  `host.lock`, opening stores, and binding its TCP and Unix admin listeners,
  and emits `sd_notify("STOPPING=1")` at the start of drain).
- `KillSignal=SIGTERM` and `TimeoutStopSec=90`.
- `LimitNOFILE=8192` (and `plak-host serve` also raises its soft `RLIMIT_NOFILE`
  up to `max(8192, max_open_actors * 20)` within the hard limit on startup;
  `plak-host doctor` inspects the effective ceiling).

When `nixos-rebuild switch` (or `systemctl restart plak-host`) restarts the
service, `SIGTERM` triggers `plak-host`'s orderly drain sequence:

1. Stop accepting new TCP connections (late requests receive `503`).
2. Close active `/wire` WebSockets with close code `1012` (`service restart`).
3. Wait up to the drain timeout for active Line turns to quiesce.
4. Shut down actor threads and checkpoint all SQLite WALs with
   `PRAGMA wal_checkpoint(TRUNCATE)`.
5. Remove `admin.sock`, release `host.lock`, and exit cleanly so systemd starts
   the new generation without lock contention or uncommitted WAL state.

Before a format cut or major upgrade, take an explicit snapshot with
`plak-host backup --label before-upgrade` as described in
[self-hosting.md](self-hosting.md#back-up-and-upgrade).
