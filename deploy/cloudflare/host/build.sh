#!/bin/sh
set -eu

host=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH="" cd -- "$host/../../.." && pwd)
python3 "$host/check-config.py" "${PLAK_CLOUDFLARE_CONFIG:-"$host/wrangler.template.toml"}"
bundle=${1:-"$host/target/worker"}
mkdir -p "$bundle"
bundle=$(CDPATH="" cd -- "$bundle" && pwd)
cd "$root"

bindgen_version=$(awk '$1 == "wasm-bindgen-cli" { print $2 }' tools/gate/dev-tools.pins)
[ -n "$bindgen_version" ] && [ "$(wasm-bindgen --version)" = "wasm-bindgen $bindgen_version" ] || {
    printf 'wasm-bindgen %s is required\n' "$bindgen_version" >&2
    exit 2
}

triple=wasm32-unknown-unknown
if [ "$(uname -s)" = Darwin ]; then
    AR_wasm32_unknown_unknown=$(bash tools/gate/dev-tools.sh check-wasm-clang)
    export AR_wasm32_unknown_unknown
fi
target_dir=${CARGO_TARGET_DIR:-"$root/target"}
# A release-flavored build (what deploy.py ships) optimizes the module for
# size to fit the platform's limit; any other build (the offline workerd
# smoke and harness runs, which have no size cap) keeps the faster thin-LTO
# `release` profile and skips wasm-opt.
if [ "${PLAK_HOSTED_FLAVOR:-}" = release ]; then
    profile=wasm-release
else
    profile=release
fi
cargo rustc --locked -p plakd-cloudflare --lib --target "$triple" --target-dir "$target_dir" --profile "$profile" \
    ${PLAK_CLOUDFLARE_FEATURES:+--features "$PLAK_CLOUDFLARE_FEATURES"} -- -D warnings
wasm-bindgen --target web --omit-default-module-path --out-dir "$bundle" \
    "$target_dir/$triple/$profile/plakd_cloudflare.wasm"
if [ "$profile" = wasm-release ]; then
    wasm-opt -Oz --all-features "$bundle/plakd_cloudflare_bg.wasm" \
        -o "$bundle/plakd_cloudflare_bg.wasm"
fi
cp "$host/worker.mjs" "$host/adapters.mjs" "$host/gateway.mjs" "$bundle/"
rm -rf "$bundle/src"
mkdir -p "$bundle/src"
cp "$host/src/ingress.mjs" "$host/src/access.mjs" "$host/src/home.mjs" "$bundle/src/"
python3 - "$bundle" <<'PY'
import hashlib
import pathlib
import sys

bundle = pathlib.Path(sys.argv[1])
digest = hashlib.sha256()
for name in ("plakd_cloudflare_bg.wasm", "plakd_cloudflare.js", "worker.mjs", "adapters.mjs",
             "gateway.mjs", "src/ingress.mjs", "src/access.mjs", "src/home.mjs"):
    image = (bundle / name).read_bytes()
    digest.update(len(image).to_bytes(8, "big"))
    digest.update(image)
(bundle / "binary-id.mjs").write_text(f'export const binaryId = "{digest.hexdigest()[:12]}";\n')
PY
