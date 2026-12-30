# Plak / Plakous

**Plakous** is an embeddable single-agent, multi-provider harness. It owns the
loop, providers, profiles, auth, admission and revalidation. L0 is exactly
`plakous-model`, `plakous-tools`, `plakous-agent` and the `plakous` facade.
Provider implementations and their shared transport, auth and protocols live
in the published-internal `plakous-providers` crate below the facade.
The facade owns the session workflows and backends (`crates/plakous/src/sessions`),
reusable composition, and prompt/profile primitives. Product composition and
prompt selection stay in `plakd-core`.
The MCP client and file, process, and web packs live in the facade; portable
tool contracts remain in `plakous-tools`.
**The host** has one actor engine, `crates/hosting/plakd-core`, and two
thin deployment shells. The core owns Home, Tree and Line, their protocol,
SQLite-only stores (no KV), ingress, gateway readiness and runner channels.
`plakd-cloudflare` (`deploy/cloudflare/host`) binds Durable Objects on
Cloudflare or local `workerd`, with the relay in `deploy/cloudflare/runner-link`.
`crates/hosting/plakd-native` binds the same actors to native Linux/macOS
under `bin/plak-host`, the standalone host alongside `plak`, `plak-gateway`
and `plak-runner`. Neither shell adds a second actor runtime.
Wire DTOs belong in `plakd-wire-types`.
The repository-only `plak-client` crate (under `crates/client/`) owns the
client side of the wire: host configuration, credentials, connections and the
session API. `bin/plak` is the command line over it, argument parsing and
output only. The repository-only `plak-ui-core` crate (also under
`crates/client/`) owns the headless state rules shared by external UIs (no
drawing, socket or clock), depending only on `plak-client` and
`plakd-wire-types`. No terminal or web UI is shipped here.
The repository-only `plakd-runner` host crate owns the runner machine: its
home, daemon, edge uplink and `git`/`jj` workspaces. `bin/plak-runner` is the
standalone runner binary over it, with no provider or Code Mode crate.
`plakd-gateway` owns the credential gateway service: its listeners, caller
keys, kill switch, audit, account worker and operator verbs.
`bin/plak-gateway` is the standalone gateway binary over it, with no runner,
Code Mode, agent tree or product configuration crate. `plakd-accounts` owns
account identity and the home's secret files, shared by the host, the runner
and the gateway.

## Dev

### First 60 seconds in a fresh checkout / worktree

Run `just doctor` to check prerequisites, or `.agents/setup` to install them.
Linked Git worktrees automatically reuse the primary checkout's `.dev-tools`.
Run `just fast` for the worker gate and `just dev-host` for an isolated loopback
sandbox. Use `just dev-host --smoke` to check readiness and tear it down.

Rust 1.100.0 is the pinned toolchain and MSRV. Supported platforms are Linux
x86_64 musl and Apple Silicon macOS. All gates require a working jj: use
`PLAK_TEST_JJ`, then `PATH`, then the newest pinned jj under `.dev-tools/jj`.

```text
just dev-tools install     # install pinned tools and the wasm32 target
just fast [--rdeps] [PKG...] # worker gate; run any affected groups too
just steps static          # workspace static group
just batch                 # Linux integration gate (musl evidence: just musl native --batch); set PLAK_BATCH_BASE to the pre-batch commit
just batch-mac             # macOS integration gate
just nextest ARGS          # manual tests in the isolated test environment
just steps GROUPS          # named groups; tests-install for install-family changes
just regenerate PART       # gateway-protocol, nextest or runner-protocol
just --list                # other recipes
```

Production install requires exact-tree batch and install evidence
([06 §8](docs/spec/06-build-and-support-surface.md#8-repository-settings)).

`CHANGELOG.md` is written only at the cut, from landed commits.

For a conflict in a [derived pin or fixture](docs/spec/05-testing-and-evidence.md#derived-pins-and-fixtures),
take either side of the generated file or block, keep both sides' source
changes as appropriate, and regenerate the conflicted part. Use `just regenerate
<part>` for the three parts above. For wire pins, run the owning tests with
`PLAK_PRINT_WIRE_PINS=1` and copy the printed pins. For provider goldens use
`PLAK_UPDATE_GOLDENS=1`. Review the result and commit it.

## Where to read

Use the map to read only the section that owns your change, not the overview
and a whole chapter. The spec owns rules, code owns values, and
`docs/user-guide/` owns usage. The [admission rule](docs/spec/00-overview.md#spec-admission)
applies when editing specs.
The tree carries no decision history; commit messages and external notes
are not prerequisites or authority for current behavior.

| Work | Owning spec sections |
| --- | --- |
| Layering or compatibility | 00: [crate-set rule](docs/spec/00-overview.md#the-crate-set-rule) or [persisted versions](docs/spec/00-overview.md#persisted-versions) |
| Library runtime, session backends, providers, auth, tools or facade | [01](docs/spec/01-plakous-library.md): §§1–5 loop and persistence; §§6–10 providers, auth, tool packs and MCP, Code Mode and compaction; §§11–13 observation, facade and errors; §§14–15 evidence and scope |
| Runner wire | [01](docs/spec/01-plakous-library.md): §8.4 runner protocol |
| Product storage, operator surfaces, host, wire, prompts or accounts | [02](docs/spec/02-plak-product.md): §1 product shape; §§2–5 storage, operator surfaces, sessions, wire and clients; §§6–8 prompts, usage and credentials; §9 limits |
| Agent tree or workspaces | [03](docs/spec/03-orchestration.md): §§1–4 templates, workspaces and grants; §§5–13 lifecycle and tools; §§14–16 recovery and wire; §17 limits |
| Security and authority | [04](docs/spec/04-security-and-boundaries.md): §§1–2 trust, §§3–5 credentials, effects and redaction, §§6–9 remaining boundaries |
| Gates, tests, prompts or live | [05](docs/spec/05-testing-and-evidence.md): §1 gates; §2 offline tests and pins; §3 evidence and live; §§4–5 flakes and review |
| Platforms, features, build, release or style | [06](docs/spec/06-build-and-support-surface.md): §§1–3 distribution and support; §4 features; §5 unsafe; §§6–8 build, release, dependencies and tier policy; §9 change requirements and code style |
| Configuration | [07](docs/spec/07-config-reference.md): §§1–2 discovery and grammar, §§3–4 settings, §§5–6 errors and digest |

## Working agreements

- Remove obsolete paths rather than preserve backward compatibility outside
  [the persisted-version rules](docs/spec/00-overview.md#persisted-versions).
  Bump the runtime epoch only when persisted runtime encoding changes.
  Read the current and previous epoch in place on non-cut bumps. Epoch 43
  is the last declared cut; an epoch-42 or older store is refused in place.
  Recognize current and previous session export envelopes. Support current
  and previous gateway formats and additive in-place store revisions. Host upgrades
  stay within a cut. Offline export/import carries settled sessions without
  queues across a cut only when history and binding encodings remain
  compatible. Otherwise refuse restoration cleanly.
- Settled invariants: a single-owner driver with one terminal result per
  admitted root turn, single-agent L0, a single-writer session store whose
  history and feed rows are insert-only, turn-boundary crash recovery that
  never replays a mutating tool, exact-URL auth without fallback across routes, single-dispatch paid
  compaction, wire protocol 14, and the three-way trust split: the gateway
  holds provider credentials, which never reach either host shell, and
  the runner holds the workspace. Keep Worker deployment secrets out of
  Durable Object storage. Amend the owning rule if it changes; do not
  re-litigate these invariants in another change.
- Choose the simplest implementation that meets the architecture. Grow from
  a working end-to-end path; never trade it for unfinished work. Prefer
  existing libraries and avoid speculative abstractions or configuration.
- Keep visibility narrow with ordinary `pub`/`pub(crate)` and validated
  constructors where invariants matter, not sealed capability tokens,
  authority digests or negative compile-fail crates. Parsing and presentation
  stay at the product boundary; provider names stay out of `plakous-model` and `plakous-agent`.
  Prefer explicit data flow, small modules, early returns, enums for distinct
  states, and typed errors with sources.
- Test meaningful behavior and failure modes deterministically. Use offline
  tests for daily work; live provider tests are opt-in and paid. Follow
  [test placement](docs/spec/05-testing-and-evidence.md#21-placement) and
  [comment style](docs/spec/06-build-and-support-surface.md#code-style).
- Do not deploy, install or interrupt a running session merely to review a
  refactor. For an authorized host change, follow the shell-specific
  drain and revision rules in [02 §4.6](docs/spec/02-plak-product.md#46-host-lifecycle-and-upgrades).
- Never put credentials, auth headers, private session data or unsanitized
  provider fixtures in the tree, logs or tests. No `unsafe`.
