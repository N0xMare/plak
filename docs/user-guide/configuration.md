# Configuration

plakd keeps editable preferences in config.toml and agent templates under
agents/. These are ordinary TOML files; credentials and durable session state
are separate and must not be copied as configuration. Comments, multi-line
strings and arrays are supported, and configuration saves preserve unrelated
formatting.

Before upgrading to 0.0.4, remove `[tui]` and all its keys and subtables from
`config.toml`. The public terminal client and its configuration are gone;
plakd refuses leftover terminal settings rather than ignoring or converting
them. Leave `reload_requests` out of `[host]` until the old build is retired:
the previous 0.0.3/U27 build rejects that new key. The new build defaults to
allowing host reload requests when it is unset.

For the exhaustive list of keys — type, default, constraint, meaning — see
[`../spec/07-config-reference.md`](../spec/07-config-reference.md), or read
`docs/reference-config/config.toml` in this repo, which is the same list as a
commented file you can copy.

## Your plakd home

```
~/.plak/
  config.toml          # preferences
  agents/<name>.toml   # one agent template per file
  secrets/             # credentials; nothing here is in config.toml
```

Optionally create a commented reference template (no defaults are pinned):

```sh
plakd config init          # writes a commented template; pins no defaults
plakd config show          # prints the resolved file, its path, and origins
plakd config edit          # opens it in $VISUAL, then $EDITOR
plakd config set <key> <value>
```

`PLAK_HOME` overrides the location and must be absolute, with no operator-placed
symlinked ancestor. macOS system aliases such as `/tmp` and `/var` are allowed. That is how you keep a throwaway home for experiments:

```sh
PLAK_HOME="$HOME/plak-scratch" plakd config init
```

`config edit` chooses `VISUAL`, then `EDITOR`, as a program plus arguments (for example
`EDITOR="code --wait"`). Quotes and escapes group arguments; unmatched quotes
are refused. No shell runs: variables, substitutions and shell operators are
not expanded. The config path is appended as one argument. Without either, it uses `vi` only at a terminal;
headless callers must set an editor explicitly.

Deleting a key from the file restores its default. Deleting `config.toml`
restores all of them. A key you never wrote stays out of the file: saving one
setting does not fill the rest of the schema in around it.

plakd reads the file and refuses to start on anything it did not fully
understand. A typo, a duplicate key, a value of the wrong type and a key that
does not exist are all errors that name the file, and the line and column
wherever there is one to name.

## Automatic compaction

To compact earlier, add this to your home `config.toml`:

```toml
[compaction]
trigger_percent = 85
```

Use an integer from 1 to 100. You can set the same key in an agent template;
its value wins over the home setting for that agent. Remove both keys to use
the route default. The setting only moves compaction earlier: it cannot raise
the route's trigger or spend the room reserved for the next summary. Already
open sessions read changes at their next compaction fence, without a rebind.
This setting does not turn compaction on if `compaction.enabled` is false.

## Environment variables

plakd never loads a `.env` file. Set these in the process environment yourself.
Never commit, paste, log, or share a real key value. Provider base URLs are
not environment variables: a custom route requires typed configuration with an
explicit origin-bound credential policy.

`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENROUTER_API_KEY` and `XAI_API_KEY`
are the only credential variables plakd reads. Each corresponds to one API-key
account (`openai`, `anthropic`, `openrouter`, `xai-api`). The process
environment wins over the key file written by `plakd key set`. When the
variable is set, the stored file is shadowed and `plakd key clear` cannot unset
it. Leave the variable unset to use the file store. A variable that is set but
empty, larger than 16 KiB, or not valid UTF-8 is an error: plakd refuses the
account and does not fall back to the file store. OAuth subscription sign-ins
are not API keys. `plakd login` stores them in plakd's own store; they must never
be put in these variables.

`PLAK_HOME` overrides the product home and defaults to `$HOME/.plak`. It must
be an absolute path; a relative value is rejected. It holds `config.toml`,
`agents/`, the store and the logs.

`PLAK_LOG` is a `tracing` filter directive, for example `info` or
`plakd=debug,info`. When it is set and non-empty, plakd writes
`$PLAK_HOME/logs/plak.log`. When it is unset, no log file is written, except
that a maintainer build always writes that log at `info`. An unparseable
directive is an error, not a fallback.

`PLAK_JS_HOST` and `PLAK_PY_HOST` are absolute paths to the evaluator sidecars.
`PLAK_JS_HOST` names `plakous-js-host`, the JavaScript evaluator used by Code
Mode and js-ptc. `PLAK_PY_HOST` names `plakous-py-host`, the Python cell worker
used by py-ptc and py-sdk. By default plakd looks only for a sibling of the
running `plakd` binary; there is no `PATH` search. Each must name an existing
regular file, or the lookup fails closed. Neither is a credential.

## Idle Auto-Continue

`[turn] auto_continue` defaults to `true`. An idle interactive
root continues when background processes finish or child results or questions arrive after a 2-second quiet
window. User prompts take precedence; interrupt pauses auto-continue until your next
prompt. There is no limit on consecutive wake turns; each needs a new completion
or unread child result or question. Recovery and
paused restored queues prevent waking. JSONL remains explicit-prompt only; `plakd run` follows its own until-idle
policy and ignores this key. A `plakd run` wake that does not fit the window still
pauses auto-continue on the session, so opening it later through the host starts paused
until the next prompt. Set `plakd config set turn.auto_continue false`
to disable it immediately, including while children are running. The attached
host re-reads this home-only flag; no tree quiescence or reattachment is needed.

## Process Job Bounds

`[jobs]` controls how long process tools run in the foreground and background:

```toml
[jobs]
foreground_seconds = 30
max_runtime_hours = 10
```

`foreground_seconds` accepts 1..=600 seconds (default 30). Reaching this budget
promotes the process to the background; it does not kill it. A fresh Codex
`exec_command` start is not governed by it: it moves to the background after its
own `yield_time_ms` (default 10000 ms, 250-30000 ms).
`max_runtime_hours` accepts 1..=24 hours (default 10) and is the hard runtime cap
for a background process. Set them with
`plakd config set jobs.foreground_seconds 60` or
`plakd config set jobs.max_runtime_hours 12`.

These bounds bind when a session is created or explicitly rebound. An exact
resume keeps its stored bounds; editing `[jobs]` does not change an existing
session's process tool descriptions or running jobs. Observation hints on tool
calls control how long to wait for output, not these lifetime bounds.
JSONL `background` promotes one process, not future calls.

## API Input Window

`[api]` chooses the input window direct API sessions (`openai`, `anthropic`,
`xai-api`) are admitted under:

```toml
[api]
full_window = false
```

By default (`false`) a model with a published price threshold runs under it
(Claude Haiku 5.5: 100k tokens, above which input costs more); every other
model runs under its full window. `true` admits the full window on every model.
Both are provider input tokens: once a reply reports its input count, plakd
measures the conversation against the window with that count, not with request
bytes.
Set it with `plakd config set api.full_window true`. Like `[jobs]`, it binds when
a session is created or explicitly rebound; an exact resume keeps the window
it was created under. `plakd models <account>` shows both windows.

Non-interactive commands receive null stdin, so a command such as `cat` without
arguments receives EOF rather than waiting for input. Codex commands
that need `write_stdin` input use `tty: true`; non-PTY sessions still support
waiting for output and stopping. If stdin is closed, an input refusal explains
how to rerun `exec_command` with `tty=true`. Claude, Grok and Pi shell tools do not accept stdin
input.

## Self-hosted Chat Completions

Use `openai-compat` with a server exposing the OpenAI-style streaming Chat
Completions API, such as llama.cpp, vLLM, Ollama, SGLang, or mlx-lm. Set the
endpoint and context window in your home `config.toml`. For a root template,
add its name to the existing `[root]` table:

```toml
[openai_compat]
base_url = "http://127.0.0.1:8080/v1"
context_window = 32768
max_output_tokens = 4096
reasoning_field = false
strict_tool_schemas = false
# api_key_secret = "local-inference"

[root]
agent = "local-chat"
```

In the home `agents/local-chat.toml`:

```toml
account = "openai-compat"
model = "my-model"
description = "Local coding agent"
composition = "direct"
```

```sh
plakd run --account openai-compat --model my-model --print-session-id -- 'Read the README and describe this project.'
plakd run --session <session-id> -- 'Continue from that description.'
```

Use the exact model name your server expects. There is no catalog lookup. Set
the window for the model you choose; Plakous reserves the completion allowance
and conservatively bounds the remaining input. The output allowance defaults to
4096. Both compatibility switches default to off. Enable `reasoning_field` to
read `reasoning_content` or `reasoning` in the stream. Enable
`strict_tool_schemas` only if the server accepts the optional `strict` field;
local tool input validation runs either way.

The base URL is the server's API prefix, not the full `/chat/completions`
resource. Use HTTP only with `127.0.0.1` or `[::1]`. For a LAN endpoint, use
HTTPS with a publicly trusted certificate; custom CAs are not supported.
Plakd still needs its normal gateway service even when this route sends no
bearer. Do not put credentials in the URL. If the
server needs a bearer key, store it with `plakd secret set local-inference`,
uncomment the secret name in the example and restart the gateway so it loads the
exact endpoint pin. The gateway must be able to reach the server; for a
loopback URL that means they run on the same machine. If the configured URL or
secret name changes, restart the gateway to enable the new route. An existing
session cannot reopen on a different endpoint, profile, or bearer key.

This account uses Pi's regular tools under the session's normal access and
approval rules. Use it in another template and add it to `[roster] working_set`
to offer it as a child. Omit `effort`: the route only accepts direct tools and
does not request a reasoning level. The server must support Chat SSE and
indexed function calls for tool use. If it omits terminal usage, usage is
unknown. The route does not retry HTTP 429 or 503 in v1. Embedders enable the
opt-in `plakous/openai-compat` feature and can
supply their own local tool policy.

## Agent Skills

A skill is a folder holding a `SKILL.md`: front matter naming and describing
it, then the instructions an agent follows for one kind of task.

```text
<project>/.agents/skills/review-pr/SKILL.md     # project skill
~/.agents/skills/release-notes/SKILL.md         # your own skill
```

```markdown
---
name: review-pr
description: Review a pull request against the project checklist. Use when asked to review a PR.
---
# Review a PR

1. Read `checklist.md` in this folder.
...
```

`name` must equal the folder name (lowercase letters, digits and single
hyphens, at most 64 characters) and `description` is required (at most 1,024
characters). A skill with `disable-model-invocation: true` (or `True`,
`TRUE`; `yes` and `no` are not accepted) is left out, and so is a `SKILL.md`
over 256 KiB. Only
`skills/` under `.agents/` is read; a project skill wins a name your own skills
also use. The project folder must stay inside the repository: a
`.agents/skills` that links outside it, or a linked skill folder inside it, is
skipped.

When a session starts, plakd lists every valid skill's name and description in
the model's instructions, in the wording that model's own client uses: Codex's
skills catalog, Claude Code's listing for its `Skill` tool, grok-build's
listing with absolute paths, or pi's `<available_skills>`. The model reads a
skill's files when a task matches; its read tool can also read your own skill
files under `~/.agents/skills`, outside the workspace. Claude models also get
Claude Code's `Skill` tool, which loads a listed skill by name. A session on a
remote runner lists the project's skills and then the runner user's skills under
that runner process's `~/.agents/skills`. Discovery and skill-file reads both run
on the runner; the host's home is never used. At most 64
skills are listed, and the listing stops at 16 KiB; a skill left out is named
in the notice and cannot be loaded.

The listing is fixed for the session, like `AGENTS.md`: exact resume
keeps it, and a new session, a spawned child or fork lists the skills as they
are then. A skill's own files are read when used, so edits to them apply at
once. Skills that are not valid are named in one notice when the session (or
fork, or child) is created, and a notice already shown for the session is not
repeated.

Turn skills off with `plakd config set skills.enabled false`: new sessions then
have no skills and no `Skill` tool. The setting is fixed into each session
when it starts. Resuming a session keeps its tools whatever the setting is
now. Forking it or switching it to another
model or account through explicit host operations also keeps
its skills on or off, including a switch between Claude and another provider
and back: a session started with skills keeps them, and one started without
them, or before plakd had skills, never gains them. Start a new session to use
the new setting.

## Choose a root

The root is the agent your session starts as. It is a **template**: a file in
`~/.plak/agents/` naming an account, a model, and what that agent is allowed
to do.

```toml
# ~/.plak/agents/root-agent.toml
account = "codex"
model = "gpt-5.6-sol"
effort = "high"
description = "Root operator: drives the session and delegates bounded work."
access = "full"
```

```toml
# ~/.plak/config.toml
[root]
agent = "root-agent"
```

Reading a template validates the account vocabulary and direct API model/effort
against the bundled catalog; unknown accounts and invalid API selections can
make `plakd config show` fail before launch. This does not prove credential
readiness or live catalog availability. When the session binds, the selected
account must be ready (`plakd status`) and its current catalog must admit the
model, effort and composition.

Host profile operations distinguish saving a default for new sessions from
switching or forking an attached session. Defaults never replace the exact
recorded binding during resume. See [client integration](integrating.md) for
the wire boundary and metadata.

For the typed Python SDK, pass
`--composition py-sdk` to `plakd run` or `plakd agent`. To save it for the root,
set `composition = "py-sdk"` in `[root]` beside the root `agent` name.
The SDK is single-agent and core-tools-only; do not put `py-sdk` in an agent
template. Cells have fresh globals; save JSON with `state.put` to retain it.
Session export v14 preserves those named values and the selection. V13 imports
retain them; v12 and older exports are refused.

Changing the root template or applying a profile clears the saved composition
override; the new template supplies its own composition.

## Build a working set

The working set is the list of templates the root may spawn. Up to five names,
each of which must be a template file that carries a `description` — that
description is the card the root reads when it decides who to hand work to, so
write it as "use this one when …".

```toml
[roster]
working_set = ["worker", "reviewer", "explorer"]
```

or, from the shell:

```sh
plakd config set roster.working_set worker,reviewer,explorer
plakd config set roster.working_set ""      # clear it
```

The array form the file uses works there too, quoted for the shell:
`plakd config set roster.working_set '["worker", "reviewer"]'`.

A change to `[root]`, `[roster]` or `[orchestration]` is accepted only when no
tree is mid-run. plakd tells you which happened: `applied`, or `saved; applies
at the next session genesis`.
`orchestration.max_concurrent_requests_per_account` is the exception: it is
not tree state, so a save never waits on a running tree, and it takes effect
the next time plakd launches.

## Write a template

One file per agent, named by the file: `~/.plak/agents/reviewer.toml` is the
template `reviewer`. A project can override one for everybody working in it by
putting the same name in `<project>/.plak/agents/` — see *Per-project
configuration* below.

The fields worth deciding on:

- `description` — the spawn card. Required for anything in the working set or
  in a `spawns` list.
- `access` — `full` or `read-execute`. A reviewer or explorer can use
  `read-execute` to omit dedicated file-edit tools while retaining shell
  diagnostics. Shell commands still run with host authority; this is not an OS
  write prohibition. A request for more is clipped, not refused. (This field
  was called `tools`; a template that still says `tools = "full"` is refused
  with a hint to rename it.)
- `tools` — optional tools beyond the core set, by name:
  `tools = ["web_search", "fetch_url", "mcp:github"]`. See *Optional tools and
  MCP servers* below.
- `spawns` / `may_adopt` — which templates this agent may spawn when it runs
  as a child (`spawns = ["worker", "reviewer"]`; omitted means a leaf), and
  whether it may pull a finished child's work into its own checkout.
  `may_adopt` requires `spawns` naming another template. The root spawns `[roster]
  working_set`, not its own `spawns`.
- `effort` — `none|low|medium|high|xhigh|max|ultra`, as the model admits. `none` is an explicit effort, not an omitted one. A direct
  API account (`openai`, `anthropic`, `xai-api`) needs an effort on the
  model's published ladder (`plakd models <account>`); the template is refused
  at load without it.
- `cost_tier` — a 0–255 label *you* choose, shown on the spawn card. It is not
  measured; it is your hint about what this agent costs to run.
- `[env]` — environment for `on_mint` only, not the copy's tool calls.

`docs/reference-config/agents/` has all four of these written out with every field
documented in place, including the ones most templates leave alone.

## Optional tools and MCP servers

Every template gets its provider's core coding tools. A template's `tools`
list adds more, by name:

| Name | What it is |
| --- | --- |
| `web_search`, `web_fetch`, `x_search` | Search and fetch run by the provider of the route the agent binds. `web_search` works on every route; `web_fetch` on claude and anthropic; `x_search` on grok and xai-api. A route that cannot serve one refuses the session or spawn with a remedy (for example, put `x_search` on a grok template and spawn it). |
| `fetch_url` | One HTTPS fetch plakd runs itself, on every route: HTML comes back as Markdown, text and JSON as text, small PNG/JPEG/WebP as images. Only public internet addresses are reachable; see *fetch_url* below. |
| `image_gen` | Generates or edits one image through the route's provider and saves it as a new workspace file; it never overwrites a file or writes beneath a non-directory. Each call is a paid request (on Codex and Grok it draws on the subscription). It runs on Codex, the OpenAI API (`gpt-image-2`), the xAI API and the Grok subscription; Claude, Anthropic and OpenRouter refuse it because they have no image endpoint. |
| `mcp:<id>` | Every tool an MCP server allows. |
| `mcp:<id>/<tool>` | One tool of an MCP server. |

None is on for a bare root by default. The shipped researcher templates
explicitly enable route-appropriate web tools; other templates must opt in.
Options live in `config.toml`; a table there enables nothing by itself:

```toml
[tools.web_search]
max_uses = 5
allowed_domains = ["docs.rs"]

[mcp_servers.github]
transport = "stdio"
command = "github-mcp-server"
args = ["stdio"]
secret_env = { GITHUB_PERSONAL_ACCESS_TOKEN = "github" }
tools = ["get_file_contents", "create_issue"]

[mcp_servers.linear]
transport = "http"
url = "https://mcp.linear.app/mcp"
bearer_secret = "linear"
```

`fetch_url` takes its limits from `[tools.fetch_url]`:

```toml
[tools.fetch_url]
max_bytes = 2097152      # response body cap, 1..=8388608; a call may only lower it
timeout_seconds = 30     # whole fetch including redirects, 1..=120
```

It sends one `GET` with no cookies or credentials, upgrades `http://` to
`https://`, follows up to 5 redirects (never from https to http) and refuses
loopback, private, link-local and cloud-metadata destinations on every hop. It
does not read `robots.txt`: each call is one fetch you directed, not a crawl.
Text over 256 KiB is saved to a file the result names on a `full output:`
line. The model chooses the URL, so anything it has read can leave in a query
string; leave `fetch_url` off templates that must not send workspace content
out.

`plakd mcp` writes these tables and the template entries for you, keeping
the rest of each file:

```sh
plakd mcp add github --url https://api.githubcopilot.com/mcp/readonly --bearer-secret github
plakd mcp test github                       # starts it, lists the tools a session gets
plakd mcp enable github --template root-agent
```

`plakd mcp list` shows every server, the templates that enable it and any
secret it still needs. Host clients can request the current session's MCP view. See the CLI reference for every option.

Secrets are never written in `config.toml`. Store one under a name and refer
to the name:

```sh
plakd secret set github     # prompts; the value is never echoed or taken from argv
plakd secret list           # names only
plakd secret rm github
```

A stdio server can run on the node's runner instead of beside the agent with
`placement = "runner"`. Its `secret_env` names then come from that runner's
own secrets, which you store on the runner machine; your `plakd secret` values
never leave this machine:

```toml
[mcp_servers.github]
transport = "stdio"
command = "github-mcp-server"
args = ["stdio"]
secret_env = { GITHUB_PERSONAL_ACCESS_TOKEN = "github" }
placement = "runner"
```

```sh
plakd runner secret set github   # on the runner machine
```

For a remote session, `placement = "runner"` runs the server in that runner's
workspace and reads its runner-secret store. A host-placed server instead gets
a fresh empty private directory, not the remote workspace spelling or your home.
For local sessions the existing local workspace cwd is unchanged.

A stdio MCP server starts when the first session that names it binds, is
shared by every session in the same workspace, and stops five minutes after
the last one ends. Its tool list is frozen when the session is created; a
server that later changes a tool answers that tool with an error telling you to
start a new session. The root's tools are frozen the same way: editing the
`[root] agent` template's `tools`, a `[tools.*]` table or an `[mcp_servers.*]`
table changes newly bound sessions, not an exact resume or a profile Switch now.
A new hosted session binds the host's default profile afresh. A session keeps its tools when you switch models: a
session started on the `[root] agent` template's account and model has the template's tools for its
whole life, one started on any other model has none, and a switch to a model
whose route cannot run one of the session's tools is refused (start a new session on that model). A tool listed through `mcp:<id>` whose input schema plakd cannot represent
is left out with a notice in the transcript, on `plakd run` stderr and as a
`tool.omitted` record in the session log; naming it as `mcp:<id>/<tool>`
refuses the session instead. MCP results reach the model marked as untrusted
data. An `http` server is reached at its `url` (HTTPS, or plain HTTP only to
`127.0.0.1` or `[::1]`); `bearer_secret` and `secret_headers` name stored
secrets that are sent as `Authorization: Bearer` and as those headers.

Incoming stdio messages are limited to 16 MiB per JSON-RPC line; oversized
lines are discarded, so a call without a valid response times out. HTTP
responses are limited to 64 MiB, with a 4 MiB limit per server-sent event.
These are transport limits, before tool-result text spilling or prompt limits.

An `http` server that uses OAuth takes `auth = "oauth"` instead of a bearer
secret, and you log in to it once with `plakd mcp login <id>`. The login is
stored in your home's secrets, never in `config.toml`, and is used only for
that server's exact URL. A server whose authorization server needs a client
registered in advance also names it:

```toml
[mcp_servers.docs]
transport = "http"
url = "https://docs.example.com/mcp"
auth = "oauth"
oauth_issuer = "https://auth.example.com"     # required with oauth_client_id
oauth_client_id = "plak-docs"
oauth_client_secret = "docs-client"           # a stored secret's name, if the client has one
oauth_callback_port = 8976                    # only if the client allows just that redirect port
resources = true
```

`resources = true` gives templates that list the server one more tool,
`mcp__<id>__read_resource`, which reads one of the server's resources by URI.
It works with either transport, and the server must offer resources. Without
it a server's resources never reach the model.

A child gets exactly its own template's tools, whatever its parent has: the
spawn graph is the grant. A root with no optional tools can spawn a researcher
that lists `web_search` and `fetch_url`, and a worker can spawn a template with
an MCP server the worker itself never sees. Decide who may reach a tool by
deciding which templates appear in the working set and in `spawns` lists.
The full key reference is in spec 07 §3.4 and §3.5.

### Rust build caches

`on_mint` runs once in a new copy before its first turn. It receives
`PLAK_LAUNCH_CHECKOUT` (the original checkout), `PLAK_PARENT_PATH` (the
spawning parent's workspace), and `PLAK_COPY_ID` (the tree-scoped copy id).
These values override same-named `[env]` entries; the hook otherwise receives
only host `PATH` and `HOME` plus its template's `[env]`.

A shared `CARGO_TARGET_DIR` serializes builds through Cargo's build lock.
Setting it in `[env]` affects only the hook, not later tool calls. To warm a
copy's own default `target/` without sharing that lock, add this to the
template, before any `[env]` table:

```toml
on_mint = '''
if [ -d "$PLAK_LAUNCH_CHECKOUT/target" ]; then
  case "$(uname -s)" in
    Darwin) cp -cR "$PLAK_LAUNCH_CHECKOUT/target" ./target || true ;;
    Linux) cp -a --reflink=always "$PLAK_LAUNCH_CHECKOUT/target" ./target || true ;;
  esac
fi
'''
```

Seed from an idle launch checkout. Warm-up is best-effort: on Linux,
`--reflink=always` skips copying where reflinks are unsupported, and the copy
then builds cold. On macOS, `cp -cR` uses APFS clones; on a non-APFS volume it
falls back to a full copy. For a large `target/`, that fallback is slow and
disk-heavy and can hit the hook's 300 s ceiling, failing the spawn. Use this
recipe on APFS to keep macOS warm-up copy-on-write rather than a full copy.
Do not share one `CARGO_TARGET_DIR` across concurrent copies. Cargo may rebuild
path-dependent artifacts, but each copy builds independently.
`sccache` is an optional additional compiler cache; configure it separately for
tool commands, since hook `[env]` does not carry over.

## Per-project configuration

A repository can carry its own plakd configuration. Launching anywhere inside a
project that has `.plak/config.toml` or `.plak/agents/` resolves the nearest
such directory as the project root. Product homes are never projects: neither
`$PLAK_HOME` nor, when `PLAK_HOME` points elsewhere, the default `~/.plak`. A project home holds:

```
<project>/.plak/
  config.toml          # overrides only the keys it carries
  agents/<name>.toml   # replaces the whole global template of that name
```

A repository's configuration can name models, efforts and an `on_mint` hook,
so it does **not** apply just because you `cd` into the repo. The first time
you see plakd report `project <path> is not trusted; ... not applied`, decide
whether you trust it:

```sh
plakd config trust       # admit this project's .plak configuration
plakd config untrust     # take it back
```

Trust is recorded once per project in `~/.plak/trusted-projects.toml` — a
list you own, in your home, that a repository cannot edit for you. Until
trusted, the project config is skipped entirely and `plakd config show` marks
it `untrusted — ignored`.

Orchestration controls (`[orchestration]`), `turn.auto_continue`,
`host.reload_requests`, `mcp.client_id_metadata_url`, `[host]`, `[runners]` and
`[web]` always come from your home config. Project values for them are ignored
with a warning, even after trust. Use
`plakd config set <key> <value> --scope user` for supported scalar keys;
edit the home file for runner tables. See the
[configuration reference](../spec/07-config-reference.md#3-configtoml).

Once trusted, the merge is asymmetric by design: your global config can never
accidentally name a project template (the global file is validated before the
project is even read), while the project's config may name global or project
templates. A same-named project template replaces the global one wholesale —
it is a whole file, not a field-level merge.

Writes pick a side too. `plakd config set` writes `~/.plak/config.toml`; add
`--scope project` to write the override into `<project>/.plak/config.toml`
instead -- plakd stores only the keys that differ from your global file, so the
project config stays a readable delta. Setting a key the project already
decides asks you for `--scope project` rather than silently absorbing the
project's value into your global file. Confirmed host settings writes follow
the same project trust and scope rules.

Project configuration never moves your state: sessions, credentials,
databases, logs and cache all stay under `~/.plak`.

## Presets you can copy

```sh
# The annotated reference: every key, every field, with its meaning inline.
cp -r docs/reference-config/. "$PLAK_HOME"

# The same four roles pinned to one provider each, or mixed.
cp -r bin/plakd/presets/codex/. "$PLAK_HOME"    # or claude, grok, multi
```

Every built-in has the same four roles:

- **root** — `full` access, core tools only; it orchestrates the working set.
- **worker** — `full` access, a leaf.
- **reviewer** — `read-execute`, a leaf.
- **researcher** — `full` access, a leaf with web tools (`web_search` and
  `fetch_url`, plus `web_fetch` on Claude and `x_search` on Grok). It
  researches the workspace and the web (and posts on X on Grok), reports grounded
  findings with their sources, and edits files only when the brief asks, for
  example to write a report where you name it.

The built-in tree is one level deep. For a deeper one, give a template its own
`spawns` (for example a worker with `spawns = ["researcher"]`) and raise
`[orchestration] max_depth` to 2 (see
[Agents and orchestration](agents-and-orchestration.md)).

The host profile catalog lists `codex-default`, `claude-default`, `grok-default`
and `multi-default` even when `~/.plak/profiles/` is empty. Clients read the
catalog and use confirmed profile operations to set defaults or explicit
session actions to switch/fork. Saving a default writes the profile's template
files and root/working-set references for future sessions; it does not mutate
the recorded binding of an existing session.

A file you add at `~/.plak/profiles/<name>.toml` is listed after the built-ins.
It has exactly two keys:

```toml
root = "codex-high"
working_set = ["grok-worker", "grok-reviewer"]
```

The templates it names must already exist. A file with another key, a missing
template, or a built-in's name (`codex-default`, `claude-default`,
`grok-default`, `multi-default`) is not listed; the host profile view reports why. Copy into a **new, empty** `PLAK_HOME`:
copying over an existing home leaves your old templates beside the preset's,
and files written for an older grammar will fail the current loader.

## How long a turn may run

A turn has no time limit. It runs until the model answers, until you interrupt
it (a wire interrupt, or Ctrl-C for `plakd run`), or until it reaches its round cap.
Every model call is one round, and polling a long build costs one round per
poll. At the cap, the model gets one more round with no tools and is told to
summarize what it did and what it could not finish. The default cap is 512
rounds:

```toml
# ~/.plak/config.toml
[turn]
max_model_rounds = 512   # 1..=1024
```

A change applies the next time a session attaches. A turn that is already
running keeps the cap it started with.

## When something is wrong

plakd refuses to start on a config file it did not fully understand, and the
message names the problem. The common ones:

- **`unknown config key: <key>; run plakd config show for the valid keys`** -- a
  typo, or a key that moved into a template file.
- **`[root] agent names no template file root-agent.toml`** — the pointer and
  the file disagree. Check `ls ~/.plak/agents/`; the file stem *is* the name.
- **`[roster] working_set template explorer needs a description`** — anything
  spawnable needs a card. Add a `description` line.
- **`template explorer may_adopt requires spawns naming another template`** —
  an agent cannot adopt work from a subtree it is not allowed to create. A
  list of only its own name does not count.
- **`template hub spawns helper, and no template file helper.toml exists`** —
  every name in `spawns` must be a template file with a `description`.
- **`templates are file-authored; edit ~/.plak/agents/explorer.toml`** —
  `plakd config set` does not write template bodies, on purpose.
- **`[roster] working_set must be an array like ["a", "b"]`** — in the *file*,
  the working set is a TOML array of strings. The comma shorthand is a
  `config set` convenience only; a bare `working_set = a, b` in the file is not
  TOML at all and fails as a syntax error.
- **`[orchestration] max_depth must be an integer between 1 and 4`** — each
  orchestration bound is a closed range up to its built-in ceiling. A value
  outside it is an error naming the key and the ceiling, not a quiet cap.
- **`boolean config values must be true or false`** — booleans are TOML
  booleans. `1`, `yes`, `0` and `no` are not values, in the file or after
  `plakd config set`.
- **`duplicate key (line 9, column 1)`** — the same key twice in one section.
  plakd will not guess which one you meant; delete the one you do not want.

Tool output also has a built-in per-round observation cap: about 8% of the
model's effective input window at four text bytes per token, bounded to
32-256 KiB and never exceeding available context headroom. This is automatic,
not a configuration key. Truncated process pages name their private output
file with `full output: <path>`, including foreground commands; the model can
read or search that file for details. Small untruncated foreground commands do not
create output files. File creation and retention are best-effort, as for
background job output.

Because the files are TOML, a `#` starts a comment everywhere except inside a
string, so `description = "fixes the #123 bug"` keeps its text. A description
with a quote or a newline in it is fine too — write it the way TOML spells it,
with `\"` or a `"""` multi-line string.
