# Run the native Plak host

`plak-host` runs Home, Tree and Line on one machine. It needs neither
Cloudflare nor `workerd`. The host holds conversations and can direct work
on paired machines. Run it as a dedicated, unprivileged user. Keep provider
credentials on a separate [gateway](gateway.md) and checkouts on
[runners](runners.md). Even on one box, use separate accounts: a runner
shell can read everything its OS user can read. To set up all of it on one
Linux machine, follow [Plak on one Linux machine](one-linux-machine.md).

## Build and initialize

Use one release tag or checkout for all four binaries (`plak-host`, `plak`,
`plak-gateway`, and `plak-runner`). For releases that publish the separate
`plak-host` archive, install all four with the matching tagged installer
(`--with-host` / `PLAK_WITH_HOST=1`); for `v0.0.8` (which predates the
`plak-host` archive and `plak-runner init-edge`), build from source below or
use the [Nix flake](nix.md):

```sh
# Release installer (for releases publishing the separate plak-host archive)
curl -fsSL https://raw.githubusercontent.com/N0xMare/plak/v<version>/install.sh | PLAK_VERSION=<version> PLAK_WITH_HOST=1 sh
```

Or build `plak-host` separately from source with the pinned Rust toolchain
([Getting started](getting-started.md#build-from-source)):

```bash
# Linux x86_64 with the musl target and musl-gcc
bash -c 'source tools/musl/musl-toolchain.sh && cargo build --release --locked -p plak-host --target x86_64-unknown-linux-musl'
# Or Apple Silicon macOS
cargo build --release --locked -p plak-host --target aarch64-apple-darwin
```

Put `plak-host` on the service user's PATH (the service examples below use
`/usr/local/bin/plak-host`). Run the following as that user, with `PLAK_HOME`
unset. For a different location use `init --config-dir DIR --state-dir DIR`
and pass `--config DIR/host.toml` to subsequent commands, including the
service. For declarative NixOS or Home Manager deployments, see
[Nix flake, NixOS, and Home Manager](nix.md).

### Gateway

On a fresh gateway machine, as the gateway user:

```sh
umask 077
plak-gateway init --tcp 127.0.0.1:8181
plak-gateway serve
```

In another gateway terminal, [configure the account](getting-started.md#sign-in-to-an-account)
and issue a caller key scoped to that account and the host's source IP:

```sh
umask 077
plak-gateway caller add native-host --source 127.0.0.1/32 --relay openai --key-out "$HOME/native-host.key"
plak-gateway check
```

For a remote gateway substitute its assigned Tailnet IP for the listener,
the **host's** Tailnet IP with `/32` for the source and the gateway's
`http://100.x.y.z:8181` for the URL below. Restrict that port to the host
in the tailnet policy. Plain HTTP here relies on loopback or the encrypted
private network; never expose this port publicly.

### Host and device tokens

Initialize the host. `plak-host init` automatically generates a lowercase
UUID v4 Home ID when `--home-id` is omitted (pass `--home-id UUID` only when
recreating a specific Home identity, such as during fleet migration). For
Tailnet access set `origin` to the actual `https://<box>.<tailnet>.ts.net`
**before** initialization; otherwise keep the loopback origin for local
clients.

```sh
umask 077
origin=http://127.0.0.1:8787
plak-host init --listen 127.0.0.1:8787 --web-origin "$origin" \
  --deployment private --gateway-url http://127.0.0.1:8181
```

Securely transfer **only** the caller key to the host user's
`~/.plak/host/gateway.key` (mode `0600`). Do not copy the gateway home. Review
`~/.plak/host/host.toml`. It uses absolute paths; keep configuration and state
private, outside checkout roots and any web assets directory. The host comes
without a web page. To serve your own build set `assets_dir` to its absolute
path; the host then shows a sign-in page to a browser that is not signed in.

Create one token per device. Pass `--out PATH` to write each raw bearer
atomically to an `0600` private file (`O_NOFOLLOW`, owner-only `0700` parent,
outside host-managed paths and `state_dir`) without printing it to stdout.
Keep the owner token separate from clients.

```sh
umask 077
mkdir -m 700 "$HOME/plak-devices"
plak-host token add --name laptop --principal local@localhost --role user --out "$HOME/plak-devices/laptop"
plak-host token add --name operator --principal operator --role owner --out "$HOME/plak-devices/operator"
plak-host status --dry-run
plak-host serve
```

`serve` runs in the foreground. Use a second terminal as the same user to
check health and push the initial settings document over `admin.sock`:

```sh
plak-host status
plak-host doctor
plak-host settings init --principal local@localhost --account openai=lead \
  --out "$HOME/plak-devices/settings.json" --push
plak-host settings get
```

`settings init` accepts repeatable `--principal` and `--account KIND=NAME`
(or `KIND=NAME:MODEL`) flags and validates the generated JSON before writing
or pushing. For later edits, run `plak-host settings push FILE` (or `-` for
stdin). Pass `--preserve-principals` to deploy a shared settings document
across hosts while keeping the target host's existing `principals` under
`If-Match` compare-and-swap (refusing if the target has no settings yet). It
replaces the settings the host holds at that moment, or only the
revision that `--if-match REV` names, and refuses to overwrite newer ones. Both commands refuse a template that
no session could start from, such as one with a model or an effort that its
[route](providers-and-accounts.md#hosted-routes) does not have. They cannot check
what only the provider's live catalog tells, as for a `codex` or `openrouter`
model. A `push` only warns about such a template when the host already holds it
with the same account, model, effort and tier, so an old one does not block
other edits. The warning names the first thing wrong with it; a second one that
the push adds is not reported. A push is still refused when it lets a profile
reach such a template that it could not reach before (as its root, in its
working set or through `spawns`), or when it makes one that the profile could
already reach its root. For a session that you start from a template by name,
outside any profile, you get only the warning.

The `0600` `admin.sock` checks the peer UID and grants owner access. Never
proxy it. You can also check gateway readiness directly on it:

```sh
sock="$HOME/.plak/host/state/admin.sock"
curl --fail --unix-socket "$sock" http://localhost/admin/gateway/status
```

## Private HTTPS and clients

For a Tailnet origin, enable HTTPS for your tailnet, limit access to the
intended devices and point Tailscale Serve at the loopback listener:

```sh
tailscale serve --https=443 --bg http://127.0.0.1:8787
tailscale serve status
```

Use Serve, not public Funnel. Keep the backend on loopback. The advertised
HTTPS origin must match `web_origin` exactly. Serve supplies transport,
not login: Plak trusts no proxy headers. Preserve the original Host and
Origin and allow WebSocket upgrades. Use a private device token even on the
tailnet. Option 2b authentication works as follows:

- **CLI:** transfer the laptop token privately to the client, mode `0600`.
  Set `origin` there to the same HTTP loopback or HTTPS origin as above.
  Run `plak host add personal "$origin" --bearer-file "$HOME/plak-devices/laptop" --default`,
  then `plak status`. Use a separate owner file with `--admin-file` only for
  [owner commands](cli.md#configure-a-host).
- **Native macOS or Android clients:** issue a distinct `user` token for
  each, store it in Keychain or Keystore-backed storage, and use bearer
  authentication for API calls and the `/wire` upgrade. Send the exact web
  Origin on the upgrade and writes. Never put tokens in URLs.
- **Web:** open the configured origin and enter the device's `user` token on
  the sign-in page. Owner tokens cannot sign in. The page sends it to
  `POST /auth/login`, which takes `Content-Type: application/json` and a
  JSON object whose `token` field contains the user bearer. The browser then
  sends the HMAC-signed `HttpOnly; SameSite=Strict` cookie, including on
  `/wire`. `POST /auth/logout` clears it. After that, or once the token is
  revoked, the sign-in page returns.

`tokens.toml` stores hashes. Use `plak-host token list` and, for a lost
laptop, `plak-host token revoke laptop`. This invalidates its cookies and
closes the principal's active wire sockets with `1008`; other devices of
that principal can reconnect with their own valid tokens.

## Pair a runner

Dynamic runners are stored in `<state_dir>/runners.toml` (`0600`, `O_NOFOLLOW`,
configurable via `runners_file` in `host.toml`) and merged with static
`[runners.*]` tables in `host.toml`, where static entries always take
precedence. Pairing and removal hot-reload immediately with **zero host
restart**, even when `host.toml` itself is read-only (such as in `/nix/store`).

1. On the host, generate non-secret pairing metadata and the ready-to-run
   enrollment command (pass `--relay-base` if the runner connects over a
   different origin than `web_origin`, such as loopback `ws://127.0.0.1:8787`):

   ```sh
   plak-host runner invite build --deployment private
   ```

   Securely transfer `~/.plak/host/runner-relay.token` to the runner machine as
   `~/.plak/edge/relay.token` (`0600` inside a `0700` directory). This is
   **not** a device token or either endpoint's private key.

2. On the runner, run the printed `plak-runner init-edge` command, replacing
   `<path/to/runner-relay.token>` with `~/.plak/edge/relay.token` and adding
   one or more `--root` workspace directories:

   ```sh
   plak-runner init-edge \
     --home-id <home-id> \
     --host-key <host-public-key> \
     --url-template 'wss://<box>.<tailnet>.ts.net/v1/private/{fingerprint}/<home-id>' \
     --token-file "$HOME/.plak/edge/relay.token" \
     --runner-name build \
     --root /home/me/src
   ```

   `init-edge` creates or reuses `~/.plak/edge/runner.key`, writes `[edge]` and
   the pinned host key atomically to `~/.plak/runner/runner.toml`, and prints
   the matching `plak-host runner pair` command. Start the outbound uplink and
   keep it running under a supervisor:

   ```sh
   plak-runner connect --edge
   ```

   Plain `ws://` is limited to literal `127.0.0.1` or `[::1]`; the pinned
   TLS 1.3 runner carrier still authenticates and encrypts the inner channel.

3. On the live host, run the printed `plak-host runner pair` command (add
   `--os linux` or `--os macos` if desired) and verify presence:

   ```sh
   plak-host runner pair build --relay <printed-relay-url> --runner-key <runner-public-key>
   plak-host runner list
   ```

   `runner pair` proves the Ed25519 TLS 1.3 handshake over `admin.sock`,
   persists the entry to `runners.toml`, and hot-reloads the live host without
   restarting. Remove a dynamic runner live with `plak-host runner rm build`
   (refuses static `host.toml` entries and runners with active sessions). Do
   not grant a template runner tools until `plak-host runner list` shows the
   expected machine online.

## Run under a service manager

Drain any foreground instance first. A second process cannot take the same
`host.lock`. Adapt the username and absolute paths to your installation.

### Linux: systemd

[Plak on one Linux machine](one-linux-machine.md) has the users and the units
of the host, the gateway and the runner. Check `systemctl status plak-host`;
readiness comes from `sd_notify`. On startup `plak-host serve` also raises its
soft `RLIMIT_NOFILE` up to `max(8192, max_open_actors * 20)` within the hard
limit, and `plak-host doctor` checks the daemon's effective open-file ceiling.

### macOS: launchd

Save as `~/Library/LaunchAgents/local.plak.host.plist` under the service
user, replacing the home path. This LaunchAgent runs in a logged-in session.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>Label</key><string>local.plak.host</string>
  <key>ProgramArguments</key><array>
    <string>/usr/local/bin/plak-host</string><string>serve</string>
    <string>--config</string><string>/Users/me/.plak/host/host.toml</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
</dict></plist>
```

```sh
plist="$HOME/Library/LaunchAgents/local.plak.host.plist"
plutil -lint "$plist"
launchctl bootstrap "gui/$(id -u)" "$plist"
```

## Back up and upgrade

By default the host keeps the three newest snapshots per backup directory.
Automatic snapshots labeled `pre-migrate-*` count toward the same limit as
manual backups. Copy any snapshot you need to keep outside that directory.

1. Stop submitting work. Check `plak-host status` and `plak-runner ps` and
   let turns and jobs settle. Run `plak-host backup --label before-upgrade`.
   Copy the resulting snapshot off-machine securely. It contains private
   actor databases, not host keys or config; protect those separately. Save
   `plak-host settings get` too. For a [format cut](troubleshooting.md#upgrading-the-host)
   or moving a settled fleet across hosts, use `plak export-all <dir>` and
   `plak import-all <dir>` ([The `plak` command line](cli.md#fleet-migration))
   into a fresh host initialized with the same `--home-id`, or pass
   `--preserve-principals --adopt` when migrating into a host with a distinct
   Home UUID or principals.
2. Install the matching new binaries alongside the old ones (`install.sh --with-host`,
   Nix profile/NixOS rebuild, or source build), then switch the launch paths
   atomically. Do not overwrite running executables. Ensure the service
   managers won't respawn an old build on a clean exit.
3. As the gateway user run `plak-gateway drain`, wait for exit, restart
   `plak-gateway serve` and verify `plak-gateway check` before proceeding.
4. As the host user run `plak-host drain`. Expect `/wire` close `1012`
   (service restart). Wait for exit: the host checkpoints WALs with
   `wal_checkpoint(TRUNCATE)` before releasing its lock. Do not delete the
   lock or WAL files. For a stopped-host snapshot use `plak-host backup --offline`.
   To restore a verified snapshot while the host is stopped (preserving
   `runners.toml` and `backups/` and refusing corrupt or secret-tainted
   snapshots):

   ```sh
   plak-host restore /path/to/snapshot
   ```

5. Start `plak-host serve` again on the same state, or use
   `sudo systemctl start plak-host` or
   `launchctl kickstart "gui/$(id -u)/local.plak.host"`. Startup snapshots
   databases under `<state>/backups/` before advancing an older Home schema.
   Check `plak-host status` and `plak-host doctor`. If admission fails,
   preserve the state and backup; don't open upgraded files with an older build.
6. Restart each `plak-runner connect --edge` uplink using the new binary.
   Check [runner version changes](runners.md#upgrade-a-runner) before
   stopping any daemon. Verify `plak-host runner list` and `plak status` before
   resuming submissions. Reconnect clients; don't resubmit uncertain work.
7. Update `plak` on each client last: a new `plak` needs
   [the new host](cli.md#install) to tell how a prompt ended.
