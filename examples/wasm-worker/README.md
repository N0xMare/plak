# Offline Worker session and gateway proofs

This external facade consumer links and runs under local workerd. It is not a
supported Plakous product target, a Worker deployment recipe, or a production
durable host. It grants no process, filesystem, local tool, hosted tool, or subscription
authority. It never makes a paid call.

Run from the repository root:

```sh
just wasm-worker
```

Both parts require Node.js, the pinned Rust toolchain's
`wasm32-unknown-unknown` target and the pinned wasm-bindgen CLI.
`just dev-tools install` installs the target and CLI. The Node SQL harness
runs first and requires `node:sqlite` with `StatementSync.setReturnArrays`.
The workerd smoke also needs workerd **1.20261129.1** (`workerd 2026-11-29`).
Missing prerequisites are reported separately. Install workerd into a scratch
prefix, not the system:

```sh
scratch=$(mktemp -d)
npm install --prefix "$scratch" --no-audit --no-fund --save-exact workerd@1.20261129.1
PLAK_WASM_WORKERD="$scratch/node_modules/.bin/workerd" \
    just wasm-worker
```

Set `PLAK_WASM_BINDGEN` to use an alternate copy of the pinned CLI, or
`PLAK_WASM_NODE` if Node is not on PATH. The
build honors `CARGO_TARGET_DIR`; the script stages its glue and runtime
configuration in a temporary directory. The unbundled linked artifact remains
in Cargo's target directory. The smoke reports the size of the wasm-bindgen
artifact actually loaded by workerd.

The gateway portion uses a local service binding and synthetic caller key.
It checks v3 negotiation, response-head validation, streamed data, frame
limits, and stream completion at End. It does not test a deployed VPC tunnel.
The Node SQL-port proof also replaces a line owner after its first text
delta, reattaches to the gateway at offset zero, and checks that the original
turn completes without a second relay request.

When workspace package versions change, refresh the example lockfile from the
repository root without updating unrelated dependencies:

```sh
cargo update --manifest-path examples/wasm-worker/Cargo.toml --workspace
```

For a specific dependency bump, use `cargo update --manifest-path examples/wasm-worker/Cargo.toml -p <crate> --precise <version>`
with the version selected by the root lockfile. Review the diff; static checks
that shared package versions occur in the root lockfile.

The script starts two loopback sockets on ephemeral ports. The proof Worker's
only outbound service is the fixture Worker; global Fetch cannot go to the
internet in this configuration. Rust still constructs the exact official
Responses request with a synthetic key through the production provider's
account binding, admission, retry ledger, SSE parser and usage projection.
The fixture checks that wire shape and cuts an SSE frame inside UTF-8. It
refuses a follow-up without the committed assistant and user history. The test
reads the first checkpoint through the session API, verifies both usage
reports, waits for a live text delta before cancelling the third turn, and
requires exactly three upstream requests and one upstream stream cancellation.

The durable proof uses the same facade, checkpoint SQL, and fake provider.
It injects failure after a checkpoint insert and checks that neither the
objects nor the session, receipt, or feed are visible. It loses the
acknowledgement of a committed prompt checkpoint and checks that the runtime
continues without a duplicate dispatch. It releases the branch, restarts
workerd on the same scratch database, verifies history and the retained feed,
then reauthenticates and drives the next prompt on that branch. A separate
object checks that stale release is refused after retirement, with no release
published. A reset during a dispatched request leaves the lease unreleased;
the new generation takes over and applies spec 01 §5.5 without redispatch.
The proof checks the head and retained feed for a single terminal and rejects
a late commit from the retired generation.

The line-store proof imports history and named state, prunes checkpoints without
changing the exported history, and recovers archive and deletion receipts after
reset. A separate line opens with a recorded seed, refuses mismatching history
or source identity, and accepts the exact seed after reset.

The chunk stages round-trip an oversized checkpoint object, reject missing,
corrupt or extra chunks, and reclaim unowned chunks. The settlement stage
fills ordinary admission capacity after dispatch, verifies that the turn
settles from its reserve, and refuses new work. The Node harness also checks
the Wasm SQL transport's cell, write-row, statement, and binding limits and
stores a feed sequence above JavaScript's safe integer range. It does not
emulate the Durable Object storage engine.
The durable report counts SQL port calls, excluding the host's `changes()`
lookups and fixture assertions, and reports SQLite's live database size.

Only the hidden Wasm test feature uses the synchronous JS receiver. It does
not support session retention (history pruning or deletion), archive, fork,
rebind, or store shutdown. It does not import a native SQLite file or change
the native file format.
It also checks that an unpolled request and a foreign route do not dispatch.
A second run tests that an HTTP 429 with an HTTP-date Retry-After delays the
next dispatch by about three seconds or more. The malformed and truncated
responses carry `x-should-retry: false`; the smoke checks that the attempt
fails without replay under that advice. A redirect is surfaced without
following its Location.

Workerd supplies independent wall and monotonic clocks, a local task executor
and cancellable timers. Fetch never follows redirects and checks the exact URL
before constructing the request. The adapter bounds request, response head,
chunk, total and error bytes. Its 8 s total, 3 s head and 2 s idle Fetch
timeouts are fixture values, not real inference defaults.
`SessionBackend::memory_with_clocks` uses fixed example storage limits.
Dropping a pending request or body aborts Fetch.

The example does not require a native Tokio runtime, socket or TLS client.
The dependency graph still enables Tokio's `rt` and `time` features for
shared code, but the example uses host scheduling and timers. The standalone
check compiles the exact example selection.
