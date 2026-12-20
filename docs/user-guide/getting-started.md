# Getting started

This page sets up a self-hosted Plak host on one machine: install `plak`,
`plak-gateway` and `plak-runner`, start the gateway, sign in to an account,
run the local host against the gateway, push a settings document and connect
the `plak` command line. For a Cloudflare deployment, follow the
[host README](../../deploy/cloudflare/host/README.md#deploying) and then
[Runners](runners.md) to pair a runner.

> The local host cannot pair runners yet: its pairing route answers `501`.
> A hosted session needs a paired runner, so on the local host you can
> configure settings, check the gateway and connect a wire client, but you
> cannot create a session. Sessions need the Cloudflare deployment.

## Install the executables

`install.sh` installs the `plak` command line (see [The `plak` command
line](cli.md)), `plak-gateway` and `plak-runner` from GitHub Releases for
`aarch64-apple-darwin` and `x86_64-unknown-linux-musl`. It refuses every other
platform. Use the script from the release tag you install, with
`PLAK_VERSION` set to that release:

```sh
curl -fsSL https://raw.githubusercontent.com/N0xMare/plak/v0.0.7/install.sh | PLAK_VERSION=0.0.7 sh
```

For another release, change both version numbers. Without `PLAK_VERSION`
the script resolves the latest release. It downloads
the release tarball and `SHA256SUMS`, refuses a checksum mismatch, and verifies
the GitHub build attestation when `gh` is installed and signed in
(`PLAK_SKIP_ATTESTATION=1` skips that check). A release that still ships
`plakd` instead of these executables is refused with the URL of that release's
own installer.

Each release unpacks into `~/.local/lib/plak/release/<version>-<triple>`, with
`plak`, `plak-gateway` and `plak-runner` links in `~/.local/bin`. Nothing needs `sudo`.
Put `~/.local/bin` on your `PATH`. Updating means running the installer again
with the new version.

To remove the links and the unpacked releases, run from a checkout or the
release tag's script:

```sh
sh install.sh uninstall --dry-run
sh install.sh uninstall
```

Uninstall removes only links that point into `~/.local/lib/plak` (including
links an older install made for `plakd` and its retired evaluators) and the
`release`, `maintainer` and `sidecars` roots there. It never deletes the
product home or credentials.

### Build from source

With Rust 1.100.0 (pinned by `rust-toolchain.toml`) and a C toolchain:

```sh
git clone https://github.com/N0xMare/plak.git
cd plak
cargo build --release --locked -p plak -p plak-gateway -p plak-runner
```

The executables are `target/release/plak`, `target/release/plak-gateway` and
`target/release/plak-runner`.

## Start the gateway

The gateway keeps its files in the product home (`$PLAK_HOME`, default
`~/.plak`) and its subscription logins under `$XDG_STATE_HOME/plak/`
(default `~/.local/state/plak/`). The local host reaches it over loopback TCP,
so initialize it with a TCP listener:

```sh
plak-gateway init --tcp 127.0.0.1:7878
```

This writes `~/.plak/gateway.toml` and refuses to replace an existing one.
Then serve it in its own terminal, or under your own service manager. `serve`
stays in the foreground until a signal or `plak-gateway drain`:

```sh
plak-gateway serve
```

In another terminal, check it:

```sh
plak-gateway check
```

## Sign in to an account

Subscription accounts sign in through the running gateway. Each login first
asks you to accept that account's compatibility notice:

```sh
plak-gateway login codex
plak-gateway login claude
plak-gateway login grok
```

Codex prints a URL and a one-time code and waits for you to approve it in a
browser. Claude and Grok print a URL and read the provider's response, which
you paste with echo off.

API-key accounts store a key you type with echo off:

```sh
plak-gateway key set openai
```

`plak-gateway accounts` lists every account the gateway holds and its
credential state. See [Providers and accounts](providers-and-accounts.md).

## Run the local host

The local host serves the same Worker bundle under the pinned `workerd`, with
no Cloudflare account. It runs on macOS and glibc Linux. Building the bundle
needs Rust 1.100.0, `just` and a Clang that targets
`wasm32-unknown-unknown`. On macOS, `just dev-tools install` installs
Rust's `llvm-ar` and checks both tools. If your Clang lacks that target,
install LLVM Clang and name it in `CC_wasm32_unknown_unknown`. From a
checkout, install the pinned tools (they go into the checkout's
`.dev-tools/bin`) and put them on `PATH`:

```sh
just dev-tools install
export PATH="$PWD/.dev-tools/bin:$PATH"
```

Issue the host a caller key. Without `--relay` the key may relay every account
the gateway holds; repeat `--relay <account>` to narrow it:

```sh
plak-gateway caller add local-host --source 127.0.0.1/32 --key-out ~/host-key
```

Start the host with that gateway port and key:

```sh
sh deploy/cloudflare/host/local/run.sh --gateway 7878 --gateway-key-file ~/host-key
```

The first start builds the bundle into the state directory. `run.sh` takes:

| Flag | Meaning |
| --- | --- |
| `--state DIR` | State directory, default `$XDG_STATE_HOME/plak-local` (`~/.local/state/plak-local`). |
| `--port PORT` | Loopback HTTP port, default `8788`. Port 80 is refused. |
| `--bundle DIR` | Serve a bundle built by `deploy/cloudflare/host/build.sh` instead of building one. |
| `--rebuild` | Rebuild the state directory's bundle from this checkout before serving. Not with `--bundle`. |
| `--web DIR` | Serve a web client build after the ingress checks. A path with a file extension is a file; any other path gets `index.html`. |
| `--gateway PORT` | The gateway's loopback TCP port. Needs `--gateway-key-file`. |
| `--gateway-key-file FILE` | The caller key the gateway issued for this host. |
| `--principal NAME` | The browser principal, default `local@localhost`. |

The state directory keeps each object's SQLite storage under `durable/`, so
settings and history survive restarts and rebuilds. Back it up with `workerd`
stopped. A second `run.sh` on the same state directory is refused while the
first runs. Without `--gateway`, the gateway status reads `unconfigured` and
lines refuse admission.

`run.sh` prints a sign-in URL of the form
`http://127.0.0.1:8788/?token=<browser-token>`. Opening it sets the browser
token as an `HttpOnly`, `SameSite=Strict` cookie and redirects to `/`. The
token and the separate owner token are `0600` files in the state directory:
`browser-token` and `owner-token`.

## Push settings

A first start has no settings, and the host admits no browser principal until
the settings document names it. Write a settings document to `settings.json`.
This minimal one has one root template on the OpenAI API account:

```json
{
  "revision": 1,
  "default_profile": { "root": "lead", "working_set": [], "root_composition": null },
  "profiles": {},
  "templates": {
    "lead": {
      "account": "openai",
      "model": "gpt-5.6-luna",
      "effort": "low",
      "processing_tier": null,
      "composition": "direct",
      "protocol": "auto",
      "description": "Lead",
      "max_tier": "mutate",
      "tools": [],
      "spawns": [],
      "runner": null,
      "may_adopt": false,
      "delegation": "explicit",
      "cost_tier": null,
      "max_turns": null,
      "compaction_trigger_percent": null,
      "requires_native_mint": false,
      "show_model": false
    }
  },
  "prompts": { "variant": "parity" },
  "tools": {
    "web_search_max_uses": 1,
    "web_search_allowed_domains": [],
    "web_search_blocked_domains": [],
    "x_search_allowed_handles": []
  },
  "principals": ["local@localhost"],
  "subagents": false,
  "max_model_rounds": 16,
  "compaction_enabled": false,
  "compaction_trigger_percent": null
}
```

Push it as the owner. `curl -K -` reads the header from standard input, so the
owner token stays out of the process list. `If-Match: "0"` is the revision
before the first push:

```sh
state=~/.local/state/plak-local
printf 'header = "Authorization: Bearer %s"\n' "$(cat "$state/owner-token")" |
    curl -K - -X PUT -H 'If-Match: "0"' --data @settings.json http://127.0.0.1:8788/admin/settings
```

A successful push answers `204` with the new revision as its `ETag`. Read the
current document and its `ETag` with `GET /admin/settings`; send that tag as
`If-Match` on the next push. A stale tag answers `412` and an invalid document
`400`. Every key is described in [Configuration](configuration.md).

## Check the gateway from the host

With settings pushed, the browser principal can read the gateway view:

```sh
state=~/.local/state/plak-local
printf 'header = "Authorization: Bearer %s"\n' "$(cat "$state/browser-token")" |
    curl -K - http://127.0.0.1:8788/api/gateway/status
```

It answers `200` with `"gateway": "reachable"` and one row per account the
host's caller key may relay, or `503` with `unconfigured`, `unreachable`,
`refused` or `incompatible`. The owner can read the same view before any
settings exist at `GET /admin/gateway/status` with the owner token.

## Connect the `plak` command line

Add the local host to `plak` with its browser token and make it the
default:

```sh
plak host add local http://127.0.0.1:8788 \
    --bearer-file ~/.local/state/plak-local/browser-token --default
plak status
```

`plak status` prints the host's protocol and build, gateway readiness and
machine presence, and `plak profiles` the profiles and templates a session
could use. Running a prompt, with `plak run` or the `plak_run` tool of
`plak mcp`, needs a host with a paired runner; see
[The `plak` command line](cli.md).

## Next

- Drive sessions from a shell or an agent: [The `plak` command line](cli.md).
- Understand the moving parts: [Architecture](architecture.md).
- Write your own client: [Integrating](integrating.md).
- Deploy on Cloudflare: the [host README](../../deploy/cloudflare/host/README.md#deploying).
- Pair a runner with a Cloudflare host: [Runners](runners.md).
- Configure templates and spawning: [Agents and orchestration](agents-and-orchestration.md).
