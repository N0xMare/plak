# Offline Worker memory-session proof

This external facade consumer links and runs under local workerd. It is not a
supported Plakous product target, a Worker deployment recipe, or a durable
host. It grants no process, filesystem, local tool, hosted tool, or subscription
authority. It never makes a paid call.

Run from the repository root:

```sh
just wasm-worker
```

The recipe skips with a reason unless it finds Node.js 22+, the pinned Rust
toolchain's `wasm32-unknown-unknown` target, workerd **1.20261129.1**
(`workerd 2026-11-29`), and wasm-bindgen CLI **0.2.129**. Install the
extra tools into a scratch prefix, not the system:

```sh
scratch=$(mktemp -d)
npm install --prefix "$scratch" --no-audit --no-fund --save-exact workerd@1.20261129.1
cargo install --root "$scratch" --locked wasm-bindgen-cli --version 0.2.129
PLAK_WASM_WORKERD="$scratch/node_modules/.bin/workerd" \
PLAK_WASM_BINDGEN="$scratch/bin/wasm-bindgen" \
    just wasm-worker
```

The matching release binary from the wasm-bindgen project can also be unpacked
into the scratch prefix. Set `PLAK_WASM_NODE` if Node is not on PATH. The
build honors `CARGO_TARGET_DIR`; the script stages its glue and runtime
configuration in a temporary directory. The unbundled linked artifact remains
in Cargo's target directory. The smoke reports the size of the wasm-bindgen
artifact actually loaded by workerd.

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
It also checks that an unpolled request and a foreign route do not dispatch.
A second run tests one retry after HTTP 429 with an HTTP-date Retry-After.
Malformed SSE and a stream that ends before its terminal each fail without
another dispatch, and a redirect is surfaced without following its Location.

Workerd supplies independent wall and monotonic clocks, a local task executor
and cancellable timers. Fetch never follows redirects and checks the exact URL before
constructing the request. The adapter limits request, response head, chunk,
total and error bytes, and has head, idle and total wait bounds. Dropping its
pending request or body aborts Fetch. There is no native executor, socket or
TLS client in the example's target closure.
