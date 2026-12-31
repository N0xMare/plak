# Runners

Pair a machine to let a Plak host (native [`plak-host`](self-hosting.md) or
Cloudflare) work in its checkouts. The host runs the agent loop and calls the
model through the gateway. `plak-runner` runs the file and shell tools in the
selected workspace. It connects out to the host's in-process relay (`plak-host`)
or the `runner-link` relay Worker (Cloudflare), so you don't need to open an
inbound port.

**Choose the runner user before pairing.** Commands run with that user's
full permissions, without an approval prompt. Workspace roots limit which
directories a host may select, not what a command can access. Keep the
gateway on a separate machine. See the [security model](known-limits-and-security-model.md).

Local `workerd` cannot pair runners: pairing answers `501` and runner presence
reads unknown. Native `plak-host` pairs runners through its in-process relay
using a one-line relay bearer (`runner-relay.token`, not a device token; see
[self-hosting.md](self-hosting.md#pair-a-runner)).
For Cloudflare, this guide assumes you [build from source](getting-started.md#build-from-source)
at the current revision. If you installed a tagged release such as `v0.0.7`,
follow the runner guide at that tag instead. Its protocol and commands may differ.

Run `plak-runner status` as the runner user. Check the home path and runner
protocol **11** before [pairing](#pair-a-runner-with-a-cloudflare-host).

## Verbs

| Verb | What it does |
| --- | --- |
| `serve` | Runs this machine's runner daemon in the foreground until it is idle, or until SIGTERM or Ctrl-C stops it and its jobs. |
| `connect --edge [--name EDGE \| --all]` | Runs the outbound edge uplink(s), reconnecting with backoff and shutting down cleanly on SIGINT/SIGTERM. Under `[edges.<name>]`, omitting `--name` (or passing `--all`) supervises every configured edge concurrently; `--name` runs one edge. Starts the shared daemon when an authenticated host asks to bind. |
| `connect --stdio` | Bridges standard input and output to the daemon, starting it detached when none answers. |
| `allow <host_id> [--edge-key KEY [--name EDGE]]` | Adds a host's home ID to this runner's allowlist in `runner.toml`, and with `--edge-key` pins that host's edge public key on `[edge]` or `[edges.<edge>]`. |
| `identity [--key-file FILE] [--json]` | Prints this machine's public fingerprint, existing `runner_id`, protocol, edge public key, and configured edge summaries without creating a runner ID or key. |
| `init-edge --home-id UUID --host-key KEY (--url URL \| --url-template URL) --token-file FILE [--key-file FILE] [--replace-key] [--root DIR]... [--name EDGE] [--runner-name ALIAS] [--force] [--json]` | Validates a private relay token file, creates or reuses the endpoint key, atomically updates `runner.toml` with `[edge]` (when `--name` is omitted) or `[edges.<edge>]` (when `--name` is set), host consent and roots, and prints the matching `plak-host runner pair` command. |
| `edge-key generate <file> [--replace]` | Creates a private endpoint key and prints its public key. `--replace` atomically replaces an existing key. |
| `edge-key public <file>` | Prints the public key of an existing key file. |
| `ps` | The lines and jobs this machine's daemon holds. |
| `stop` | Stops daemons of **all protocols** in this runner home. See [shutdown and upgrades](#versions-and-channels) before stopping active jobs. |
| `status` | The runner home, its build and protocol, `runner.toml` and its root and host counts, every configured edge (name, relay URL/host and running/consent state without secrets), then `ps`. |

`plak-runner runner <verb>` is accepted as the same verb.

## The runner home

The runner home is `$PLAK_HOME/runner/` (default `~/.plak/runner/`). It holds
`runner.toml`, the stable runner ID (`runner-id`), and per-build state. A
missing `runner.toml` is the empty configuration. Its keys are in
[Configuration](configuration.md#runnertoml). At minimum, name the workspace
roots hosts may use:

```toml
roots = ["/home/me/src"]
```

A session's workspace must lie under one of the roots. The daemon exits after
`idle_exit_seconds` (default 300) with nothing to keep.

## Pair a runner with a Cloudflare host

You need a deployed host ([host README](../../deploy/cloudflare/host/README.md#deploying))
and a deployed `runner-link` relay
([relay README](../../deploy/cloudflare/runner-link/README.md)), with a Cloudflare
Access service token for the runner role.

### 1. Choose the identities

- **The home ID**: a lowercase UUID the runner consents to. Generate one
  once and keep it as `PLAK_HOST_HOME_ID` in the production deployment env file:

  ```sh
  python3 -c 'import uuid; print(uuid.uuid4())'
  ```

- **The machine fingerprint**: run `plak-runner identity` (or
  `plak-runner identity --json`) on the runner machine. It prints the lowercase
  hexadecimal SHA-256 of the machine's OS identity (`/etc/machine-id` on Linux,
  `IOPlatformUUID` on macOS) without creating a runner ID or key. When using
  `plak-runner init-edge --url-template 'wss://.../v1/<deployment>/{fingerprint}/<home ID>'`,
  the runner substitutes `{fingerprint}` automatically.

- **The relay URL**: `wss://<relay host>/v1/<deployment>/<machine fingerprint>/<home ID>`,
  with no username, password, query or fragment. `<deployment>` is 1 to 63
  lowercase letters, digits and hyphens. Configure this exact path in the
  relay's `LINK_POLICY` with `"hosted": true`.

### 2. The host's edge key

Generate the hosted endpoint's key on a machine with `plak-runner`, in a
directory you own with mode `0700` and no symlinks on the path:

```sh
mkdir -p ~/host/edge && chmod 700 ~/host/edge
plak-runner edge-key generate ~/host/edge/host.key
```

It prints the host's public key. The Worker secret `RUNNER_EDGE_KEY` is the
base64url encoding, without padding, of that key file. Write it to a private
file and name that file as `PLAK_HOST_RUNNER_EDGE_KEY_FILE` in the env file:

```sh
(umask 077; python3 -c 'import base64, sys; print(base64.urlsafe_b64encode(open(sys.argv[1], "rb").read()).rstrip(b"=").decode())' ~/host/edge/host.key > ~/host/edge/host.key.b64)
```

Also set `PLAK_HOST_HOME_ID` and `PLAK_HOST_RUNNER_LINK_SCRIPT` (the relay Worker's script name),
then provision the secrets and deploy with `deploy.py secrets` and
`deploy.py deploy`.

### 3. The runner's key, token and consent

Save the runner's Access service token in `~/.plak/edge/access.token` (mode
`0600` in a `0700` directory), client ID on the first line and client secret
on the second. Then enroll in one atomic step with `init-edge` (pass `--force`
to update an existing `[edge]` section, or `--replace-key` to rotate the key):

```sh
plak-runner init-edge \
  --home-id "$HOME_ID" \
  --host-key "$HOST_PUBLIC_KEY" \
  --url-template "wss://relay.example.com/v1/<deployment>/{fingerprint}/$HOME_ID" \
  --token-file "$HOME/.plak/edge/access.token" \
  --runner-name build \
  --root /home/me/src
plak-runner status
plak-runner connect --edge
```

`init-edge` creates or reuses `~/.plak/edge/runner.key`, writes `roots`,
`[edge]`, `hosts` and `edge.host_keys` atomically to `~/.plak/runner/runner.toml`,
and prints the exact relay URL, runner public key, and a ready-to-run
`plak-host runner pair` command (used when pairing with a native `plak-host`).
You can also inspect the public key at any time with `plak-runner identity`.

The uplink refuses to start when the URL's fingerprint is not this machine's,
when the URL's home is this runner home's own host ID, or when the key or token
file is unsafe. Key and token files must be owned by you, mode `0600` or
`0400`, with one link, in a `0700` directory you own. Run the uplink under a
supervisor. On Linux, under a systemd user service, the daemon it starts on
demand runs as a separate transient service (systemd 254 or newer), so
restarting the uplink does not stop the daemon or its jobs. Run `sudo loginctl
enable-linger <user>` once, or that manager and the runner stop when the user
signs out and do not start with the machine; see the [unit for one Linux
machine](one-linux-machine.md#5-pair-the-runner). If the kernel kills one job
for memory, the daemon and the other jobs keep running. A systemd unit of your
own that runs `plak-runner serve` needs `OOMPolicy=continue` for that. Under
launchd on macOS, set `AbandonProcessGroup` to true or supervise `plak-runner
serve` separately.

### 4. Pair

Pairing is an owner request to `/admin/runners/<name>/pair`. A runner name is
1 to 32 characters: a lowercase letter, then lowercase letters, digits or
hyphens. Keep the owner's Access service token in a private curl config file
(for example `~/host/admin.curl`, mode `0600`):

```text
header = "CF-Access-Client-Id: <owner client id>"
header = "CF-Access-Client-Secret: <owner client secret>"
```

Then:

```sh
curl -K ~/host/admin.curl -X POST \
    --data '{"relay": "wss://relay.example.com/v1/<deployment>/<machine fingerprint>/<home ID>", "runner_key": "<runner public key>"}' \
    https://host.example.com/admin/runners/build/pair
```

The host binds over a fresh relay channel with the candidate key and saves the
pin only if the runner's key, machine, protocol and bind admission check out.
It answers `200` with
`{"pin": {"machine", "runner_key", "host_key"}, "runner_id", "relay"}`.
`422` carries the proof failure in `error`; `409` means the pin changed while
proving or the machine is already pinned under another name; `501` means the
deployment lacks `RUNNER_LINK`, `HOME_ID` or `RUNNER_EDGE_KEY`.

Lines reach a paired runner through the deployment's `RUNNERS` variable. Add
the pairing to it, keyed by the runner name, using the reply's `relay`,
`runner_id` and `pin.machine` and the runner public key, then deploy again:

```json
{"build": {"relay": "wss://relay.example.com/v1/<deployment>/<machine fingerprint>/<home ID>", "runner_key": "<runner public key>", "runner_id": "<runner_id>", "machine_id": "<pin.machine>"}}
```

After redeploying, [connect the CLI](cli.md#configure-a-host) and run
`plak status`. Check that `build` is online. If `/home/me/src/app` exists on
that machine, try `plak run --machine build --workspace /home/me/src/app
"How do I run this project's tests?"`. This sends a live model request.

`GET /api/runners/status` reports each paired runner's relay presence as
`{name, runner_id, online, channels, channel_cap, load, roots}`; `online` is
`null` when the host cannot tell. `channels` counts hosted channels in use and
`channel_cap` is how many the relay admits for that runner, `null` unless it
is online. `load` is what the runner last reported of its machine,
`{jobs, load1, mem_used, mem_total, sampled_at}` with memory in bytes and each
figure `null` when the machine reports none, or `null` without a report. `roots` is the list of roots the runner named in its last
directory listing, or `null` if the host has not listed it since pairing.

### Read what machines are doing

`GET /api/machines` lists every paired machine with its CPU, load, memory,
temperature and GPUs, and one state with its reason:

| State | Meaning |
| --- | --- |
| `free` | No heavy minute in the last hour. |
| `bursts` | Heavy minutes in the last hour, but not five in a row until now. |
| `busy` | 70% CPU or more for the last five minutes or longer. |
| `strained` | Work waits for memory, disk or CPU. |

`GET /api/machines/<name>` adds the CPU per thread, disks, networks, the last
hour and the busiest processes. A process an agent started names its session;
any other shows its program's name and no arguments. An agent's command is an
outline with `…` for values, such as `cargo nextest run -p … --all-features`,
and ends at the first redirection, quoted script, substitution, escape,
comment, `case` or `[[`. It does not look for secrets: a lower-case word after a program, as in
`docker login hunter`, or a value written like an option still shows. The
session's Activity view has the full command. `jobs` counts every Plak command that
runs, while `load.jobs` of the runner status counts background jobs alone.

Ask every two seconds while a view is open. The runner then reads its machine
every two seconds, and `live` is `true` once those readings arrive. Ten seconds
after the last request it goes back to once a minute. `null` means the machine
did not report that reading:

- Linux needs `/proc/pressure` for the waiting times. Without it, the state
  uses the load per CPU thread.
- NVIDIA GPUs need `nvidia-smi` on the runner's `PATH` or in its usual place.
  `gpus` is `null` when they cannot be read and `[]` when the machine has none.
- The state is `null` for up to half a minute after a runner starts on a busy
  machine, and while the CPU use cannot be read.
- `jobs` is `null` when the runner's daemon did not answer. Then no process
  names its session, whether an agent started it or not.
- A virtual machine often has no temperature sensor.
- A runner or relay older than these readings gives none.

The hour is kept in the uplink's memory, so it starts again when
`plak-runner connect --edge` restarts. Agents read the same facts with the
[`list_machines` tool](agents-and-orchestration.md#the-topology-tools).

### List directories

`POST /api/runners/<name>/dirs` lists directories on a paired runner so a
client can offer a workspace instead of asking for a typed path. It requires
a same-origin `Origin` and a JSON body, at most 16 KiB, with two optional
keys:

| Key | Meaning |
| --- | --- |
| `query` | Case-insensitive filter, at most 256 bytes. It matches a directory whose path below its root contains the text, or contains its characters in order. Name matches sort first. |
| `prefix` | An absolute path inside a root. The listing starts there instead of at every root. |

The runner lists only directories inside the `roots` of its `runner.toml`, at
most three levels below each root or the prefix and at most 200 entries. It
skips links, and neither lists nor enters `.git`, `.jj`, `node_modules`,
`target`, `.venv`, `__pycache__`, `dist`, `build`, `.next`, `.svelte-kit` and
`.cache`. It reads names only and runs no `git` or `jj`.

The answer is `200` with:

```json
{"runner": "build", "roots": ["/home/me/dev"], "truncated": false,
 "entries": [{"path": "/home/me/dev/plak", "name": "plak", "root": "/home/me/dev", "is_git": true, "is_jj": false}]}
```

`is_git` and `is_jj` say whether the directory holds a `.git` entry or a `.jj`
directory. `truncated` is `true` when a bound cut the listing short; narrow it
with `query` or `prefix`. When the runner cannot list, `roots` and `entries`
are empty and one more key says why:

| Key | When |
| --- | --- |
| `"unsupported": true` | The runner's build has no directory listing. Upgrade the runner. |
| `"unavailable": true` | The runner is offline, the deployment's `RUNNERS` has no route for it, or it did not answer. |
| `"refused": "<reason>"` | The runner refused `prefix`: `outside_roots`, `not_found`, `not_directory`, `not_canonical`, `invalid_path`, `product_home` or `permission_denied`. |

A runner name the host has not paired answers `404`. A body that is not such
an object, or is over its bounds, answers `400`.

### Projects

A project is a repository the host remembers: its address, its main folder on
each machine that has one, a default profile, and what it needs of a machine,
such as `macos` or `nvidia-gpu`. Save one with
`PUT /api/projects/<uuid>` and `If-Match: "0"`:

```json
{"name": "Plak", "repository": "https://github.com/N0xMare/plak",
 "folders": [{"runner_id": "<runner_id>", "path": "/home/me/dev/plak"}],
 "profile": "careful", "needs": ["macos"]}
```

`GET /api/runners/<name>/clones` suggests folders: the clones inside the
runner's roots, at most four levels down, with their remotes, worktrees and jj
workspaces. It leaves out a clone the runner refuses (see below). The machine
must be online when you save a folder, because the runner confirms that it is
the main folder of a clone of that repository. Later changes send the project's
current `revision` in `If-Match`. Deleting a project deletes no files.

`POST /api/runners/<name>/folder` with `{"path": "..."}` answers the folder's
branch, its number of uncommitted files and how far it is behind its remote
as last fetched. Plak never fetches, pulls, resets or stashes.

A project's folder must be an ordinary clone. The runner refuses one whose
git data leads elsewhere, and says why:

| Reason | What to look for |
| --- | --- |
| `linked_git` | `.git` or `.jj` is a link, or has one inside other than a hook; `.git` is kept in another folder, as a submodule has, or names one that is gone, outside the roots or reached over a link; a list of files in it names one elsewhere; or objects are shared with another clone. |
| `redirected_git` | `.git/config` includes another file, or sets `core.worktree`, `core.excludesFile` or `core.attributesFile`. Your global git configuration may set them. |
| `unchecked_git` | The git data is too large to check, or the runner cannot read it. |
| `no_checkout` | The repository is bare, or belongs to a user git does not trust. |

Git worktrees and jj workspaces of an ordinary clone are fine. A session can
still start in a refused folder when you name the folder itself. A repository
inside the folder that git does not ignore, such as a submodule that is checked
out, leaves the number of uncommitted files unknown: git would follow it
wherever it leads. In a jj workspace it is not counted.

`GET /api/runners/<name>/repositories` lists the GitHub repositories of the
machine's own `gh` login. The login stays on the machine.

A session of a project starts in its folder on the chosen machine, which must
be online: it confirms first that the folder is still a clone of the
repository. If the machine has none, the session first clones the repository into the runner's
first root, with the machine's own git credentials, and shows the clone as its
first step. The clone then becomes the project's folder there. If a folder of
that name already exists, save it as the project's folder or move it away.
A failed clone leaves nothing behind. If the runner itself is killed during
one, a hidden `.plak-clone-*` folder stays in the root; delete it by hand.

These answers carry `"kind"`: `answered`, `refused` with the runner's reason,
`unavailable` when the runner did not answer, or `unsupported` when its build
is too old. Upgrade the runner to use projects.

### Unpair

`POST` or `DELETE /admin/runners/<name>/unpair` removes the pin. It answers
`204`, `404` for an unknown runner, or `409` while a session placed on that
runner has a running turn or undelivered work. Idle sessions keep their
placement; new sessions need a new pin.

## Pair one runner with multiple hosts (`[edges.<name>]`)

One `plak-runner` machine can serve multiple Plak hosts (for example production
and staging, or Cloudflare alongside a native `plak-host`) while sharing a single
`PLAK_HOME`, one stable `runner-id`, one `roots` list and one local execution
daemon.

Use `[edges.<name>]` instead of singular `[edge]` (configuring both `[edge]` and
non-empty `[edges]` is refused). Edge names must be 1 to 64 lowercase ASCII
characters matching `[a-z0-9][a-z0-9_-]*`, and every edge must have a distinct
relay `url` and pinned `host_key`.

Enroll each host with `init-edge --name <edge>` (pass `--runner-name <alias>` if
both hosts should pair this machine under the same runner alias):

```sh
plak-runner init-edge \
  --name prod \
  --runner-name build \
  --home-id "$PROD_HOME_ID" \
  --host-key "$PROD_HOST_KEY" \
  --url-template "wss://relay-prod.example.com/v1/prod/{fingerprint}/$PROD_HOME_ID" \
  --token-file "$HOME/.plak/edge/prod.token" \
  --root /home/me/src

plak-runner init-edge \
  --name staging \
  --runner-name build \
  --home-id "$STAGING_HOME_ID" \
  --host-key "$STAGING_HOST_KEY" \
  --url-template "wss://relay-staging.example.com/v1/staging/{fingerprint}/$STAGING_HOME_ID" \
  --token-file "$HOME/.plak/edge/staging.token"
```

Adding `--name <edge>` fails closed if `runner.toml` already uses singular
`[edge]`; migrate or remove `[edge]` before switching to `[edges.<name>]`.
Named edges default to isolated per-edge endpoint keys
(`~/.plak/edge/<edge>.key`, versus `~/.plak/edge/runner.key` for singular
`[edge]`); `--replace-key` refuses to overwrite any key file shared with
another configured edge.

Inspect configured edges without printing tokens or private keys, then run all
configured edges in one supervisor process (or target a single edge):

```sh
plak-runner status
plak-runner identity
plak-runner connect --edge --all        # same as `plak-runner connect --edge`
plak-runner connect --edge --name prod  # run only one named edge
```

Each named edge takes its own lock (`edge-<name>.lock`, versus `edge.lock` for
singular `[edge]`), preventing `--all` and `--name <edge>` from racing the same
edge, and runs in an isolated reconnect task with its own token file, key file
and pinned `host_key`. Per-edge runtime, network, credential or auth failures
(such as an unreachable relay, bad token permissions or HTTP 401/503) never
interrupt healthy edges, while invalid `runner.toml` syntax or configuration
conflicts fail closed. SIGINT or SIGTERM stops all supervised edges cleanly
without stopping jobs held by the local daemon.

## Versions and channels

### Upgrade a runner

The host and runner must agree on the runner protocol. Current source
builds use **runner protocol 11**. This is separate
from the CLI's wire protocol 14. `plak-runner status` prints the protocol,
source revision and build flavor. Only the protocol needs to match.

An upgrade to a build of the same runner protocol keeps every job: the
running daemon goes on serving, and the new build reaches it. A build of
another protocol starts a daemon of its own, and a host binds only runners
of its own protocol, so upgrade the host and its runners together. Jobs the
old daemon still runs end as unknown in their sessions, even if they then
finish, and are never run again. Before such an upgrade, let jobs finish
until `plak-runner ps` lists none.

### Stop the daemons

`plak-runner ps` and `status` see only the current protocol. A daemon from
an earlier protocol can still hold jobs or unread results. **Before stopping
it**, let those jobs finish and collect the results. Daemons predating
protocol 11 exit without stopping their jobs. Check `pgrep -P <pid>` with
the daemon PID from its `run/s.lock` to find children before shutdown.

If you want the machine to stay offline, stop the `connect --edge` uplink
and any supervisor that restarts it or `serve`. Otherwise a new bind can
start a daemon again. With a current source build, stop **every protocol**
in the current runner home with:

```sh
plak-runner stop
```

It sends SIGTERM to each running daemon and waits up to 20 seconds for it to
exit, then says which daemons it stopped and which were already gone. A
daemon that is still running after the wait makes it fail, naming its process
ID. Each daemon records its process ID in `run/s.lock` in its protocol's
build directory, `$PLAK_HOME/runner/builds/v<protocol>-<key>/`, and holds a
lock on that file while it runs, so `stop` signals only a daemon that still
holds it and never a process that has since been given a dead daemon's ID.

On protocol 11, SIGTERM or Ctrl-C **to the daemon** stops its jobs within
15 seconds. A second signal ends cleanup immediately. The host reports
interrupted jobs as unknown. If `stop` warns that an older daemon left a
job running, the host can no longer read its output or stop it. After
confirming the job PID, use `kill -- -<job pid>` to stop its process group.

### Relay channels

Each hosted line opens its own relay channel. One uplink serves at most 128
channels at once; `PLAK_RUNNER_EDGE_CHANNELS` sets 1 to 128, and the uplink
declares its number to the relay. The relay admits 128 hosted legs per
machine unless its `MAX_CHANNELS` variable says otherwise (up to 256), and
never more than the runner declared; it counts a runner that declares
nothing, one built before the declaration, as 32. A line that finds every
channel in use is refused at once, logs `line configure: waiting for a free
channel on the line's runner`, tells its session once that it waits, and
tries again every second. A line gives its channel back 2 seconds after its
turn ends unless a next turn or a runner call is still unsettled. A line whose
background commands still run keeps its channel until they end, so
`plak stop` and a process stop reach them at any time. The session says which
ones you stopped. Deleting a session
gives its lines' channels back at once, even while their commands run.
[Limits and scaling](limits-and-scaling.md) covers how this paces bursts.

## How lines use the runner

Each `bash` call is journaled in the line's storage before it is sent and
answered from the journal afterwards. A retried call replays its key and gets
the runner's retained outcome, never a second run. A reset during a call
settles it as an unknown outcome. When a line goes idle it closes its channel
and its lease lapses; the runner then orphans the line and keeps its promoted
jobs.
