# Runners

A hosted session runs on a paired runner. The line's model runs in the host;
its `bash` and file tools run on the runner machine, in the session's
workspace, as the user who runs `plak-runner`. `plak-runner` holds no
provider credential and runs no model. A Cloudflare host reaches a runner through the
`runner-link` relay Worker; the runner dials out, so it needs no listener.

The local host cannot pair runners: its relay admits runners only through
Cloudflare Access, so pairing answers `501` and runner presence reads unknown.

## Verbs

| Verb | What it does |
| --- | --- |
| `serve` | Runs this machine's runner daemon in the foreground until it is idle, or until SIGTERM or Ctrl-C stops it and its jobs. |
| `connect --edge` | Runs the outbound edge uplink to the relay, reconnecting with backoff. It starts the daemon when an authenticated host asks to bind. |
| `connect --stdio` | Bridges standard input and output to the daemon, starting it detached when none answers. |
| `allow <host_id> [--edge-key KEY]` | Adds a host's home ID to this runner's allowlist in `runner.toml`, and with `--edge-key` pins that host's edge public key. |
| `edge-key generate <file> [--replace]` | Creates a private endpoint key and prints its public key. `--replace` atomically replaces an existing key. |
| `edge-key public <file>` | Prints the public key of an existing key file. |
| `ps` | The lines and jobs this machine's daemon holds. |
| `stop` | Stops this machine's runner daemon of every protocol and waits for each to exit; a daemon of this build stops its jobs first. |
| `status` | The runner home, its build and protocol, `runner.toml` and its root and host counts, the edge relay URL, then `ps`. |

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
  once and keep it as `HOME_ID` in the deployment env file:

  ```sh
  python3 -c 'import uuid; print(uuid.uuid4())'
  ```

- **The machine fingerprint**: the lowercase hexadecimal SHA-256 of the
  runner machine's OS identity, lowercased and without a trailing newline. On
  Linux it comes from `/etc/machine-id`:

  ```sh
  printf %s "$(tr 'A-F' 'a-f' < /etc/machine-id)" | sha256sum
  ```

  On macOS it comes from `IOPlatformUUID`:

  ```sh
  printf %s "$(ioreg -rd1 -c IOPlatformExpertDevice | awk -F'"' '/IOPlatformUUID/ { print tolower($4) }')" | shasum -a 256
  ```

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
file and name that file as `RUNNER_EDGE_KEY_FILE` in the env file:

```sh
(umask 077; python3 -c 'import base64, sys; print(base64.urlsafe_b64encode(open(sys.argv[1], "rb").read()).rstrip(b"=").decode())' ~/host/edge/host.key > ~/host/edge/host.key.b64)
```

Also set `HOME_ID` and `RUNNER_LINK_SCRIPT` (the relay Worker's script name),
then provision the secrets and deploy with `deploy.py secrets` and
`deploy.py deploy`.

### 3. The runner's key, token and consent

On the runner machine, generate its own key and write the relay Access
service token's client ID and client secret on two lines of a private file:

```sh
mkdir -p ~/.plak/edge && chmod 700 ~/.plak/edge
plak-runner edge-key generate ~/.plak/edge/runner.key
```

Keep the printed runner public key. Add the edge table to `runner.toml`, with
absolute paths:

```toml
roots = ["/home/me/src"]

[edge]
url = "wss://relay.example.com/v1/<deployment>/<machine fingerprint>/<home ID>"
key_file = "/home/me/.plak/edge/runner.key"
token_file = "/home/me/.plak/edge/access.token"
```

Then consent to the home, pinning the host's public key, and start the
uplink:

```sh
plak-runner allow <home ID> --edge-key <host public key>
plak-runner connect --edge
```

`allow --edge-key` refuses until `[edge]` is configured. The uplink refuses
to start when the URL's fingerprint is not this machine's, when the URL's
home is this runner home's own host ID, or when the key or token file is
unsafe. Key and token files must be owned by you, mode `0600` or `0400`, with
one link, in a `0700` directory you own. Run the uplink under a supervisor.
On Linux, under a systemd user service, the daemon it starts on demand runs as
a separate transient service (systemd 254 or newer), so restarting the uplink
does not stop the daemon or its jobs. Under launchd on macOS, set
`AbandonProcessGroup` to true or supervise `plak-runner serve` separately.
SIGTERM or Ctrl-C stops the daemon and every job it runs, within 15 seconds;
a second signal, sent once the first has arrived, ends that cleanup at once.
Hosts then report those jobs as of unknown outcome.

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

`GET /api/runners/status` reports each paired runner's relay presence as
`{name, runner_id, online, channels, channel_cap, load, roots}`; `online` is
`null` when the host cannot tell. `channels` counts hosted channels in use and
`channel_cap` is how many the relay admits for that runner, `null` unless it
is online. `load` is what the runner last reported of its machine,
`{jobs, load1, mem_used, mem_total, sampled_at}` with memory in bytes and each
figure `null` when the machine reports none, or `null` without a report. `roots` is the list of roots the runner named in its last
directory listing, or `null` if the host has not listed it since pairing.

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

### Unpair

`POST` or `DELETE /admin/runners/<name>/unpair` removes the pin. It answers
`204`, `404` for an unknown runner, or `409` while a session placed on that
runner has a running turn or undelivered work. Idle sessions keep their
placement; new sessions need a new pin.

## Versions and channels

Runners bind on the runner protocol version; the source revision and build
flavor in the bind are evidence only. A runner built before protocol binding
still compares the exact triple: until every such runner is upgraded, build
the host with `PLAK_SOURCE_REVISION` and `PLAK_HOSTED_FLAVOR` set to those
runners' values. `plak-runner status` prints the runner's triple.

An upgrade to a build of the same runner protocol keeps every job: the
running daemon goes on serving, and the new build reaches it. A build of
another protocol starts a daemon of its own, and a host binds only runners
of its own protocol, so upgrade the host and its runners together. Jobs the
old daemon still runs end as unknown in their sessions, even if they then
finish, and are never run again. Before such an upgrade, let jobs finish
until `plak-runner ps` lists none.

An old daemon that still holds jobs or unread results keeps running, and the
new build's `plak-runner ps` and `status` do not see it. `plak-runner stop`
stops the daemon of every protocol in the runner home, the old one included:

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

A daemon built before the daemon handled the stop signal, as every protocol
10 daemon was, exits at once on it and stops none of its jobs; `stop` cannot
change that and says so. Stop such a daemon only once its jobs have finished:
`pgrep -P <pid>`, with the process ID from its `s.lock`, lists the processes
it still runs. A job it leaves keeps running on its own, with no time limit,
and no host can read its output or stop it any more. Each job leads its own
process group, so stop one with `kill -- -<job pid>`. Results no host has
read are lost.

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
`plak stop` and a process stop reach them at any time. Deleting a session
gives its lines' channels back at once, even while their commands run.
[Limits and scaling](limits-and-scaling.md) covers how this paces bursts.

## How lines use the runner

Each `bash` call is journaled in the line's storage before it is sent and
answered from the journal afterwards. A retried call replays its key and gets
the runner's retained outcome, never a second run. A reset during a call
settles it as an unknown outcome. When a line goes idle it closes its channel
and its lease lapses; the runner then orphans the line and keeps its promoted
jobs.
