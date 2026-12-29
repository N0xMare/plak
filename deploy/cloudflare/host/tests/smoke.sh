#!/bin/sh
set -eu

host=$(CDPATH="" cd -- "$(dirname -- "$0")/.." && pwd)
root=$(CDPATH="" cd -- "$host/../../.." && pwd)
cd "$root"
bash tools/gate/dev-tools.sh check-cloudflare
worker_version=$(awk '$1 == "workerd" { print $2; exit }' tools/gate/dev-tools.pins)
for file in "$host/wrangler.template.toml" "$host/tests/smoke.capnp" "$host/tests/ingress.capnp" "$host/tests/line.capnp" "$host/tests/e2e.capnp" "$host/tests/runner.capnp" "$host/tests/vcs.capnp" "$host/tests/delete.capnp"; do
    if ! grep -Eq "^ *compatibility(_d|D)ate = \"$worker_version\"[,]?$" "$file"; then
        printf '%s: compatibility date must match the workerd pin (%s)\n' "$file" "$worker_version" >&2
        exit 2
    fi
done

bundle=$(mktemp -d)
trap 'rm -rf -- "$bundle"' EXIT
unset PLAK_HOSTED_FLAVOR
PLAK_CLOUDFLARE_FEATURES=runner-fixture sh "$host/build.sh" "$bundle"
sh "$host/tests/ingress.sh" "$bundle"
# The self-hosted local host over this bundle: settings persist across a restart.
sh "$host/local/test.sh" "$bundle"
cp "$host/tests/smoke.mjs" "$host/tests/smoke.capnp" "$host/tests/wire-native-v14.json" "$bundle/"
mkdir "$bundle/durable"
for stage in initial reopen newer treeCreate treeSpawn treeMail treeWait treeInterrupt treeClose wire history refresh wireFaults intake; do
    workerd test -d "disk=$bundle/durable" "$bundle/smoke.capnp" "config:host:$stage"
done

# The Line object against a fake gateway, with resets at each cut.
line=$(mktemp -d)
trap 'rm -rf -- "$bundle" "$line"' EXIT
cp "$bundle"/*.mjs "$bundle"/*.js "$bundle"/*.wasm "$line/"
mkdir -p "$line/src" "$line/durable"
cp "$bundle"/src/*.mjs "$line/src/"
cp "$host/tests/line.capnp" "$host/tests/line-harness.mjs" "$host/tests/line-gateway.mjs" \
    "$host/tests/lebop-mcp.mjs" "$line/"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:line"
# Anthropic, xAI, Claude, Codex and SuperGrok lines over the same fake gateway.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:providers"
# Settled and parked lines release their activation and survive eviction.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:hibernation"
# A line whose admission fails after advancing its generation, from its
# constructor and from a call after a release, admits again and serves.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:failed_admission"
# A tree outage that ends as a turn ends delays its terminal by the first
# redelivery only, for a text turn and a turn with a tool call.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:delivery_backoff"
# MCP over a service binding and Code Mode cells suspended to SQLite; a
# direct line is offered no cell.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:codemode_mcp"
# `code-mode-js` and `code-mode-py` cells across a line reset and a released activation.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:codemode_cells"
# Each route's optional tools, `fetch_url` over Fetch, and refused tools.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:optional_tools"
# A root line's Amp tools through the gateway's custodied `amp` token.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:external_agents"
# A Codex Code Mode root's and a `code-mode-js` root's cells spawn an Amp thread
# and wait on it; a reset while the spawn is out sends it no second time.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:codemode_amp"
# A `code-mode-js` cell searches the web and fetches a page, and gets both results.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:codemode_retrieval"
# A gateway outage at configure, open and mid-turn on root and Codex lines.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/line.capnp" "config:host:outage"

# Home, Tree and Line end to end with a v14 wire client and a scripted gateway.
cp "$host/tests/e2e.capnp" "$host/tests/e2e.mjs" "$host/tests/e2e-gateway.mjs" "$line/"
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:e2e"
# A prompt that reaches the root line after its compaction committed, before
# the tree projected the compacted head, runs after the compaction.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:compactrace"
# A start the busy root line refuses reaches the client as a refusal row.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:busyprompt"
# A limited session goes on once at the reset, then on another account.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:accounts"
# A root line whose configure is refused fails its prompt visibly and deletes.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:refused"
# A session whose root line's store is epoch 41 still deletes and erases.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:legacy"
# So does one whose root line or tree is stored below the revision it reads.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:olderline"
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:oldertree"
# A refused tree whose session was deleted before the deploy erases itself.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:forgottentree"
# A gateway outage longer than the refusal bound holds root prompts visibly.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:outage"
# A `code-mode-js` root's cell spawns a child, lists the tree and waits for it: its
# nested calls show as rows under the cell live and on a fresh attach, and the
# cell takes the child's result without a second root turn.
rm -rf "$line/durable" && mkdir "$line/durable"
workerd test --verbose -d "disk=$line/durable" "$line/e2e.capnp" "config:host:cellwait"

# The Line's coding tools against a fake runner through the real relay object,
# with connection cuts and object resets. The fixture build adds the fake
# runner's carrier end; it generates this run's endpoint keys.
runner=$(mktemp -d)
trap 'rm -rf -- "$bundle" "$line" "$runner"' EXIT
PLAK_CLOUDFLARE_FEATURES=runner-fixture sh "$host/build.sh" "$runner"
mkdir -p "$runner/durable"
cp "$host/tests/runner.capnp" "$host/tests/runner-harness.mjs" "$host/tests/line-harness.mjs" \
    "$host/tests/line-gateway.mjs" "$host/tests/keys.capnp" "$host/tests/runner-keys.mjs" \
    "$host/tests/runner-config.mjs" "$host/tests/vcs.capnp" "$host/tests/vcs-harness.mjs" \
    "$host/tests/delete.capnp" "$host/tests/delete-harness.mjs" "$host/tests/e2e.mjs" "$runner/"
cp "$root/deploy/cloudflare/runner-link/src/worker.mjs" "$runner/relay-worker.mjs"
keys=$(workerd test "$runner/keys.capnp" "config:keys:keys" 2>&1 | sed -n 's/^RUNNER-KEYS //p')
[ -n "$keys" ] || { echo "runner test keys were not generated" >&2; exit 1; }
"${PLAK_WASM_NODE:-node}" "$runner/runner-config.mjs" "$runner/runner.capnp" "$keys"
"${PLAK_WASM_NODE:-node}" "$runner/runner-config.mjs" "$runner/vcs.capnp" "$keys"
"${PLAK_WASM_NODE:-node}" "$runner/runner-config.mjs" "$runner/delete.capnp" "$keys"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:runner"
# A runner call's record is committed before the runner sees its request:
# the runner resets the line on receipt and the successor holds the record.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:durable_send"
# image_gen's 3 MB PNG written through the real relay, also across a reset after it was sent.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:images"
# A promoted job across eviction and lease lapse, its alarm wake and the user's stop through Home.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:jobs"
# A settled root line stays warm across follow-up turns while its runner
# channel is released; it releases once its window ends, and a child at once.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:warm"
# The owner pairs, unpairs and re-pairs a rotated runner key through the real Home and relay.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:pairing"
# An allowlisted principal lists a paired runner's directories through the real Home and relay.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:dirs"
# Session-scoped workspace and process reads of a paired runner through the real Home and relay.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:sessions"
# A session deleted right after its shell turn ended, whose terminal had not
# reached the Tree, and a second session attached on the same connection,
# through the real Home, Tree and Line.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/delete.capnp" "config:host:deletion"
# A project's session cloned at its start, one whose clone fails and an older
# runner, through the real Home, Tree and Line.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/delete.capnp" "config:host:projects"
# A Claude turn with one Bash call whose terminal the Tree commits and then
# fails to answer reaches the attached socket at once.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/delete.capnp" "config:host:publication"
# A Claude turn with one Bash call, with every object counting call depth
# as Cloudflare does: no call goes deeper than its limit of 16.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/delete.capnp" "config:host:depth"
# More lines than the runner serves channels start at once: each waits for
# a free channel at a short pace and starts as channels free, with no request
# left to time out. It prints the offline benchmark's `bench:` line.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/delete.capnp" "config:host:channels"
# Home refuses the Tree's publication of an ended turn for a while; the
# Tree's alarm publishes it again and the socket shows the end.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/delete.capnp" "config:host:repair"
# A job left running holds a fork with its own refusal until its end is delivered.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/delete.capnp" "config:host:fork"
# A `code-mode-js` and a `code-mode-py` cell's two nested `bash` calls run once each
# across a reset after the first is sent.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:codemode_runner"
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:codemode_runner_py"
# Restored after the line pruned the sent call's record and the runner
# forgot its key, a cell's resend is only looked up: nothing runs again.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:codemode_runner_forgotten"
# A Codex-route `plakous-default` line on a `code_mode_only` row presents
# Codex Code Mode's `exec` and `wait`; its cell reads a file and runs a
# command, resets while the command is out, and finishes through `wait`.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:codemode_runner_codex"
# A `code-mode-js` cell's `image_gen` gives the cell its text and writes once,
# also across a reset while the write is out; the cell's own image reaches
# the model.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:codemode_runner_images"
# Runner workspace images decode in the isolate: a direct `view_image` and a
# cell's `image(...)` and Claude's `Read` reach the model, an oversize image
# is refused by its size, undecodable bytes are refused, and a text-only
# model omits them.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/runner.capnp" "config:host:runner_view_image"
# The Tree's VCS stages: two forked children seal, one lands, the other
# conflicts and is discarded, across a Tree reset mid-mint.
rm -rf "$runner/durable" && mkdir "$runner/durable"
workerd test --verbose -d "disk=$runner/durable" "$runner/vcs.capnp" "config:host:vcs"
# The `plak` command line against the self-hosted entry over this bundle, with
# a paired fake runner and the fixture gateway.
sh "$host/tests/cli.sh" "$runner"
