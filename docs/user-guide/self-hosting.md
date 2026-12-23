# Run the native Plak host

`plak-host` runs Home, Tree and Line on one machine. It needs neither
Cloudflare nor `workerd`. The host holds conversations and can direct work
on paired machines. Run it as a dedicated, unprivileged user. Keep provider
credentials on a separate [gateway](gateway.md) and checkouts on
[runners](runners.md). Even on one box, use separate accounts: a runner
shell can read everything its OS user can read.

## Build and initialize

Use one checkout and version for all four binaries (`plak-host`, `plak`,
`plak-gateway`, and `plak-runner`). Until a tagged release ships a matching
native host and loopback-capable runner, build all four from this checkout
([Getting started](getting-started.md#build-from-source)) and build `plak-host`
separately with the pinned Rust toolchain. From the repository root:

```bash
# Linux x86_64 with the musl target and musl-gcc
bash -c 'source tools/musl/musl-toolchain.sh && cargo build --release --locked -p plak-host --target x86_64-unknown-linux-musl'
# Or Apple Silicon macOS
cargo build --release --locked -p plak-host --target aarch64-apple-darwin
```

Put the resulting `target/<target>/release/plak-host` on the service user's
PATH. The service examples use `/usr/local/bin/plak-host`. Run the following
as that user, with `PLAK_HOME` unset. For a different location use
`init --config-dir DIR --state-dir DIR` and pass `--config DIR/host.toml`
to subsequent commands, including the service.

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

Choose a permanent home ID and save it and the printed **public** edge key
for pairing. For Tailnet access set `origin` to the actual
`https://<box>.<tailnet>.ts.net` **before** initialization. Otherwise keep
the loopback origin for local clients.

```sh
umask 077
origin=http://127.0.0.1:8787
home_id=$(python3 -c 'import uuid; print(uuid.uuid4())')
plak-host init --listen 127.0.0.1:8787 --web-origin "$origin" \
  --home-id "$home_id" --deployment private --gateway-url http://127.0.0.1:8181
```

Securely transfer **only** the caller key to the host user's
`~/.plak/host/gateway.key` (mode `0600`). Do not copy the gateway home.
Review `~/.plak/host/host.toml`. It uses absolute paths; keep configuration
and state private, outside checkout roots and any web assets directory.
There is no bundled web UI. To serve your own build set `assets_dir` to its
absolute path.

Create one token per device. `token add` prints the bearer **once**; use a
private destination, not terminal logs, shell arguments or a synced folder.
Keep the owner token separate from clients.

```sh
umask 077
mkdir -m 700 "$HOME/plak-devices"
plak-host token add --name laptop --principal local@localhost --role user > "$HOME/plak-devices/laptop"
plak-host token add --name operator --principal operator --role owner > "$HOME/plak-devices/operator"
plak-host status --dry-run
plak-host serve
```

`serve` runs in the foreground. Use a second terminal as the same user:

```sh
plak-host status
plak-host doctor
sock="$HOME/.plak/host/state/admin.sock"
curl --fail --unix-socket "$sock" http://localhost/admin/gateway/status
```

The `0600` socket checks the peer UID and grants owner access. Never proxy
it. Copy the [settings example](getting-started.md#push-settings) into a
private `settings.json`, matching the account and the **user principal**
(`local@localhost` here). On a fresh Home:

```sh
curl --fail -i --unix-socket "$sock" -X PUT -H 'If-Match: "0"' \
  -H 'Content-Type: application/json' --data-binary @settings.json \
  http://localhost/admin/settings
```

Expect `204`. For later updates read `GET /admin/settings` and use the
returned ETag. A `412` means read again and reconcile changes.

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
- **Web:** from the configured origin, `POST /auth/login` with
  `Content-Type: application/json` and a JSON object whose `token` field
  contains the user bearer. Discard the input after login. The browser sends
  the HMAC-signed `HttpOnly; SameSite=Strict` cookie, including on `/wire`.
  `POST /auth/logout` clears it. Owner tokens cannot sign in to the web UI.

`tokens.toml` stores hashes. Use `plak-host token list` and, for a lost
laptop, `plak-host token revoke laptop`. This invalidates its cookies and
closes the principal's active wire sockets with `1008`; other devices of
that principal can reconnect with their own valid tokens.

## Pair a runner

1. On the runner, [compute the machine fingerprint](runners.md#1-choose-the-identities).
   Use the host's saved home ID and public edge key. Generate a distinct
   endpoint key with `plak-runner edge-key generate ~/.plak/edge/runner.key`
   after creating that private directory. Save its printed public key.
   Transfer the host's `~/.plak/host/runner-relay.token` securely to the
   runner as `~/.plak/edge/relay.token` (`0600`, one raw bearer line).
   This is **not** a device token or either endpoint's private key.
2. Set `~/.plak/runner/runner.toml` as below, replacing paths and route
   components. Use the same URL throughout pairing. For a colocated runner
   use `ws://127.0.0.1:8787/v1/private/<fingerprint>/<home-id>` instead.
   Plain WS is limited to literal `127.0.0.1` or `[::1]`; the pinned TLS 1.3
   runner carrier still authenticates and encrypts the inner channel.

   ```toml
   roots = ["/home/me/src"]
   [edge]
   url = "wss://<box>.<tailnet>.ts.net/v1/private/<fingerprint>/<home-id>"
   key_file = "/home/me/.plak/edge/runner.key"
   token_file = "/home/me/.plak/edge/relay.token"
   ```

3. On the runner set `home_id` and `host_public_key` to the host values,
   run `plak-runner allow "$home_id" --edge-key "$host_public_key"`, then
   keep `plak-runner connect --edge` running. Check `plak-runner status`.
4. On the host submit the runner public key and route for proof. For example,
   create `pair.json` with fields `relay` (exact URL) and `runner_key`
   (printed runner public key), then run:

   ```sh
   curl --fail --unix-socket "$sock" -H 'Content-Type: application/json' \
     --data-binary @pair.json http://localhost/admin/runners/build/pair
   ```

5. Verify the returned machine and pins. Add the proven values to `host.toml`:

   ```toml
   [runners.build]
   relay = "<reply relay>"
   runner_key = "<reply pin.runner_key>"
   runner_id = "<reply runner_id>"
   machine_id = "<reply pin.machine>"
   ```

   Drain and restart the host to load the table. Verify presence with
   `GET /api/runners/status` as a user. Do not grant a template runner tools
   until the expected machine is online.

## Run under a service manager

Drain any foreground instance first. A second process cannot take the same
`host.lock`. Adapt the username and absolute paths to your installation.

### Linux: systemd

Save as `/etc/systemd/system/plak-host.service`:

```ini
[Unit]
Description=Plak actor host
After=network-online.target

[Service]
Type=notify
User=plakhost
UMask=0077
ExecStart=/usr/local/bin/plak-host serve --config /var/lib/plakhost/.plak/host/host.toml
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Run `sudo systemctl daemon-reload` and `sudo systemctl enable --now plak-host`.
Check `systemctl status plak-host`; readiness comes from `sd_notify`.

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
   `GET /admin/settings` too. For a [format cut](troubleshooting.md#upgrading-the-host),
   follow the reset procedure instead of attempting an in-place upgrade.
2. Install the matching new binaries alongside the old ones, then switch the
   launch paths atomically. Do not overwrite running executables. Ensure the
   service managers won't respawn an old build on a clean exit.
3. As the gateway user run `plak-gateway drain`, wait for exit, restart
   `plak-gateway serve` and verify `plak-gateway check` before proceeding.
4. As the host user run `plak-host drain`. Expect `/wire` close `1012`
   (service restart). Wait for exit: the host checkpoints WALs with
   `wal_checkpoint(TRUNCATE)` before releasing its lock. Do not delete the
   lock or WAL files. For a stopped-host snapshot use `plak-host backup --offline`.
5. Start `plak-host serve` again on the same state, or use
   `sudo systemctl start plak-host` or
   `launchctl kickstart "gui/$(id -u)/local.plak.host"`. Startup snapshots
   databases under `<state>/backups/` before advancing an older Home schema.
   Check `plak-host status` and `plak-host doctor`. If admission fails,
   preserve the state and backup; don't open upgraded files with an older build.
6. Restart each `plak-runner connect --edge` uplink using the new binary.
   Check [runner version changes](runners.md#upgrade-a-runner) before
   stopping any daemon. Verify runner presence and `plak status` before
   resuming submissions. Reconnect clients; don't resubmit uncertain work.
