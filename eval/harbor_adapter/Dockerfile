# syntax=docker/dockerfile:1
# Linux Harbor agent artifacts. This is eval packaging, not musl qualification.
# The platform comes from buildx (--platform linux/$HARBOR_ARCH), not a FROM
# pin, so one Dockerfile serves both the amd64 and the arm64 eval lane.
# plakd is the only Plak executable: Code Mode runs in process (djs, micro-monty).
# clang + mold are this image's own build tooling; `.cargo/config.toml`
# ships no linker or rustflags section for the linux GNU host targets.
FROM rust:1.100.0-bookworm AS build
ARG SOURCE_COMMIT
ARG SOURCE_DIRTY
WORKDIR /src
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    pkg-config libssl-dev ca-certificates build-essential clang mold \
    && rm -rf /var/lib/apt/lists/*
COPY . .
RUN cargo build --locked -p plakd --features maintainer --release
RUN printf '{"schemaVersion":1,"source":{"repo":"plak","commit":"%s","dirty":%s},"features":["maintainer"],"toolchain":"%s","binaries":{"plak":{"sha256":"%s"}}}\n' \
    "$SOURCE_COMMIT" "$SOURCE_DIRTY" "$(rustc --version)" \
    "$(sha256sum target/release/plakd | cut -d' ' -f1)" > /src/plak-build.json

FROM scratch AS artifact
COPY --from=build /src/target/release/plakd /plakd
COPY --from=build /src/plak-build.json /plak-build.json
