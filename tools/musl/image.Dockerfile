# Offline musl qualification image for tools/musl/musl-check.sh (spec 06).
# Build on a Linux x86_64 Docker host from a clean commit; the context is the
# committed tree, so ignored host artifacts never enter the image:
#
#   git archive --format=tar HEAD |
#     docker build --platform linux/amd64 -f tools/musl/image.Dockerfile -q -
#   docker tag <image-id> plak-qual-base:<first 8 hex digits of the image id>
#
# The musl cargo-nextest and ruff for ~/plak-musl/bin come from the `nextest` target:
#
#   git archive --format=tar HEAD |
#     docker build --platform linux/amd64 -f tools/musl/image.Dockerfile \
#       --target nextest --output type=local,dest="$HOME/plak-musl/bin" -
FROM rust:1.100.0-alpine AS base
ARG CARGO_BUILD_JOBS=16
RUN apk add --no-cache bash bubblewrap clang22-dev coreutils curl findutils gcc git jujutsu \
      just lld make musl-dev musl-utils openssl-dev perl pkgconf procps python3 tar \
      util-linux xz \
 && rustup component add clippy rustfmt \
 && rustup target add wasm32-unknown-unknown

# Registry sources for the workspace, the compile-contract fixtures, the wasm
# Worker, and cargo-deny, so the container builds with CARGO_NET_OFFLINE=true.
# Some crate archives carry owner-only modes; the gate runs as the caller's UID.
FROM base AS sources
COPY . /src
RUN set -eu; \
    cd /src; nice -n 19 cargo fetch --locked; \
    for lock in tests/fixtures/*/Cargo.lock; do \
      nice -n 19 cargo fetch --locked --manifest-path "${lock%.lock}.toml"; \
    done; \
    nice -n 19 cargo fetch --locked --manifest-path examples/wasm-worker/Cargo.toml; \
    deny_version=$(awk '$1 == "cargo-deny" { print $2; exit }' tools/gate/dev-tools.pins); \
    nice -n 19 cargo install --locked --root /tmp/deny --version "$deny_version" cargo-deny; \
    chmod -R a+rX /usr/local/cargo/registry

FROM base AS nextest-build
COPY tools/gate/dev-tools.pins /tmp/dev-tools.pins
RUN nextest_version=$(awk '$1 == "cargo-nextest" { print $2; exit }' /tmp/dev-tools.pins) \
 && ruff_version=$(awk '$1 == "ruff" { print $2; exit }' /tmp/dev-tools.pins) \
 && nice -n 19 cargo install --locked --root /out --version "$nextest_version" cargo-nextest \
 && nice -n 19 cargo install --locked --root /out --version "$ruff_version" ruff

FROM scratch AS nextest
COPY --from=nextest-build /out/bin/cargo-nextest /cargo-nextest
COPY --from=nextest-build /out/bin/ruff /ruff

FROM base AS image
COPY --from=sources /usr/local/cargo/registry /usr/local/cargo/registry
# Qualification-only identity, stable for this image and unrelated to its host.
# The lane hosts run the gate as UID/GID 1000, not as an unnamed numeric user.
RUN tr -d '-' < /proc/sys/kernel/random/uuid > /etc/machine-id \
 && printf '\n' >> /etc/machine-id \
 && addgroup -g 1000 plak-qual \
 && adduser -D -u 1000 -G plak-qual -h /home/plak-qual -s /bin/bash plak-qual
WORKDIR /src
