# Getting started

Choose a path before installing:

- To **run your first prompt** on an existing host (native `plak-host` or
  Cloudflare), install the executables below, then
  [configure the CLI](cli.md#configure-a-host). Ask the owner for a paired
  machine name and a workspace path on it.
- To **run everything on one Linux machine**, follow
  [Plak on one Linux machine](one-linux-machine.md).
- To **self-host natively on Linux or macOS** (for example over a private
  Tailnet with `tailscale serve`), follow [Native self-hosting](self-hosting.md)
  or use the [Nix flake and NixOS/Home Manager modules](nix.md) to run
  `plak-host` with a separate `plak-gateway` and paired runners.
- To **try a disposable native stack from a checkout** (loopback gateway,
  `plak-host`, paired `plak-runner` and `plak`, offline with a fake upstream),
  run `just doctor` then `just dev-host` (or `just dev-host --smoke` for an
  automated readiness check and teardown).
- To **host on Cloudflare**, set up a [private gateway](gateway.md#private-workers-vpc-binding),
  [deploy on Cloudflare](../../deploy/cloudflare/host/README.md#deploying),
  [configure access and templates](configuration.md#reading-and-pushing) and
  [pair a runner](runners.md#pair-a-runner-with-a-cloudflare-host).
- To **check the Cloudflare bundle locally**, follow this page through
  `plak status`. You'll run a gateway and local `workerd` in separate terminals
  and use a third for the CLI. Local `workerd` cannot pair runners (`501`) or
  create sessions. Leave `plak-runner` stopped and keep workspace machines
  separate from the gateway. See the [security model](known-limits-and-security-model.md).

Upgrading? This checkout uses wire protocol 14, runner protocol 11 and
runtime epoch 44. It upgrades epoch 43 in place. Older stores and their
exports cannot cross the epoch-43 cut.
Read [persisted versions](../spec/00-overview.md#persisted-versions) and
[runner upgrades](runners.md#versions-and-channels) first.

## Install the executables

Use the same revision for the host, executables and guide: for this checkout,
[build from source](#build-from-source); for a tagged release installed below,
deploy the matching tag's host and follow that tag's guide (for example,
`v0.0.7` runners speak protocol 10 while this checkout's host speaks protocol
11).

`install.sh` installs the `plak` command line (see [The `plak` command
line](cli.md)), `plak-gateway` and `plak-runner` from GitHub Releases for
`aarch64-apple-darwin` and `x86_64-unknown-linux-musl`. Pass `--with-host`
(or set `PLAK_WITH_HOST=1`) to also install `plak-host` from its separate
release archive. It refuses every other platform. Use the script from the
release tag you install, with `PLAK_VERSION` set to that release:

```sh
curl -fsSL https://raw.githubusercontent.com/N0xMare/plak/v0.0.8/install.sh | PLAK_VERSION=0.0.8 sh
export PATH="$HOME/.local/bin:$PATH"
```

For releases that publish the separate `plak-host` archive, pass
`PLAK_WITH_HOST=1` (or `sh install.sh --with-host`) to also install
`plak-host` alongside the primary executables (for `v0.0.8`, which predates
the `plak-host` archive, [build from source](#build-from-source) or use the
[Nix flake](nix.md)):

```sh
curl -fsSL https://raw.githubusercontent.com/N0xMare/plak/v<version>/install.sh | PLAK_VERSION=<version> PLAK_WITH_HOST=1 sh
```

Nix users can install any binary directly from the public flake instead; see
[Nix flake, NixOS, and Home Manager](nix.md).

For another release, change both version numbers. Without `PLAK_VERSION`
the script resolves the latest release. It downloads
the release tarball(s) and `SHA256SUMS`, refuses a checksum mismatch, and verifies
the GitHub build attestation when `gh` is installed and signed in
(`PLAK_SKIP_ATTESTATION=1` skips that check). A release that still ships
`plakd` instead of these executables is refused with the URL of that release's
own installer.

Each release unpacks into `~/.local/lib/plak/release/<version>-<triple>`, with
`plak`, `plak-gateway`, `plak-runner` (and `plak-host` when `--with-host` or
`PLAK_WITH_HOST=1` is used) links in `~/.local/bin`. Nothing needs `sudo`.
Keep `~/.local/bin` on `PATH` in each terminal. The installer does not start
services.

To remove the links and the unpacked releases, run from a checkout or the
release tag's script:

```sh
sh install.sh uninstall --dry-run
sh install.sh uninstall
```

Uninstall removes only links that point into `~/.local/lib/plak` (including
`plak-host` and links an older install made for `plakd` and its retired
evaluators) and the `release`, `maintainer` and `sidecars` roots there. It
never deletes the product home or credentials.

### Build from source

With Rust 1.100.0 (pinned by `rust-toolchain.toml`) and a C toolchain, check
your local prerequisites with `just doctor` (or run `just dev-tools install`
to fetch pinned tools, reused automatically across linked Git worktrees):

```sh
git clone https://github.com/N0xMare/plak.git
cd plak
just doctor
CARGO_PROFILE_RELEASE_STRIP=debuginfo cargo build --release --locked -p plak -p plak-gateway -p plak-runner
```

To self-host natively, build `plak-host` separately for your supported target
(Linux x86_64 musl or Apple Silicon macOS) as shown in
[Native self-hosting](self-hosting.md#build-and-initialize), or run an isolated
offline native sandbox directly from the checkout:

```sh
just dev-host --smoke   # bring up loopback gateway, host, runner and CLI, verify, and tear down
just dev-host           # keep the disposable native sandbox running until Ctrl-C
```

Add `--assets-dir PATH` to serve a web build from the sandbox's host.

From the checkout root in each terminal, run
`export PATH="$PWD/target/release:$PATH"` to use the release binaries.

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

Choose **one account**. The settings and caller key below use the OpenAI API.
Enter the key when prompted, with echo off:

```sh
plak-gateway key set openai
```

For a subscription instead, run just the matching command and accept the
account's compatibility notice:

```sh
plak-gateway login codex
plak-gateway login claude
plak-gateway login grok
```

Codex prints a URL and a one-time code and waits for you to approve it in a
browser. Claude and Grok print a URL and read the provider's response, which
you paste with echo off.

Check the credential state with `plak-gateway accounts`. If you chose a
different account, change `--relay` below and use a matching `account`,
`model` and `effort` in [settings](#push-settings). See
[hosted routes](providers-and-accounts.md#hosted-routes).

## Run the local host

The local host serves the same Worker bundle under the pinned `workerd`, with
no Cloudflare account. It runs on macOS and glibc Linux. Building the bundle
needs Rust 1.100.0, `just` and a Clang that targets
`wasm32-unknown-unknown`. On macOS, `just dev-tools install` installs
Rust's `llvm-ar` and checks both tools. If your Clang lacks that target,
install LLVM Clang and name it in `CC_wasm32_unknown_unknown`. From a
checkout root, install the pinned tools and Wasm target. If you used
`install.sh`, first clone the repository at the installed tag with
`git clone --branch vX.Y.Z https://github.com/N0xMare/plak.git` (replace
`vX.Y.Z`), then `cd plak`.

```sh
just dev-tools install
export PATH="$PWD/.dev-tools/bin:$PATH"
```

Issue the host a caller key. Without `--relay` the key may relay every account
the gateway holds; repeat `--relay <account>` to narrow it:

```sh
plak-gateway caller add local-host --source 127.0.0.1/32 --relay openai --key-out ~/host-key
```

Start the host with that gateway port and key. Leave it running and use
another terminal for the remaining steps:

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
This example uses one root template on the OpenAI API account. If you set
`--principal`, replace `local@localhost` with that name.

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
state="${XDG_STATE_HOME:-$HOME/.local/state}/plak-local"
printf 'header = "Authorization: Bearer %s"\n' "$(cat "$state/owner-token")" |
    curl -i -K - -X PUT -H 'If-Match: "0"' --data @settings.json http://127.0.0.1:8788/admin/settings
```

A successful push answers `204` with the new revision as its `ETag`. Read the
current document and its `ETag` with `GET /admin/settings`; send that tag as
`If-Match` on the next push. A stale tag answers `412` and an invalid document
`400`. Every key is described in [Configuration](configuration.md).

## Check the gateway from the host

With settings pushed, the browser principal can read the gateway view:

```sh
state="${XDG_STATE_HOME:-$HOME/.local/state}/plak-local"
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
state="${XDG_STATE_HOME:-$HOME/.local/state}/plak-local"
plak host add local http://127.0.0.1:8788 --bearer-file "$state/browser-token" --default
plak status
```

`plak status` prints the host's protocol and build, gateway readiness and
machine presence, and `plak profiles` the profiles and templates a session
could use. Running a prompt, with `plak run` or the `plak_run` tool of
`plak mcp`, needs a host with a paired runner; see
[The `plak` command line](cli.md).

## Next

- Self-host natively on Linux or macOS: [Native self-hosting](self-hosting.md).
- Install or deploy with Nix: [Nix flake, NixOS, and Home Manager](nix.md).
- Drive sessions from a shell or an agent: [The `plak` command line](cli.md).
- Understand the moving parts: [Architecture](architecture.md).
- Write your own client: [Integrating](integrating.md).
- Deploy on Cloudflare: the [host README](../../deploy/cloudflare/host/README.md#deploying).
- Pair a runner with a Cloudflare host: [Runners](runners.md).
- Configure templates and spawning: [Agents and orchestration](agents-and-orchestration.md).
