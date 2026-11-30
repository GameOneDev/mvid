# syntax=docker/dockerfile:1.7
#
# mvid-bridge container image. Build context is the repository root:
#   docker build -f deploy/bridge.Dockerfile -t mvid-bridge .
# (docker-compose.yml does this for you.) Files excluded from the context are
# listed in deploy/bridge.Dockerfile.dockerignore (BuildKit picks it up
# automatically because it sits next to this Dockerfile).

ARG RUST_VERSION=1.92
ARG DEBIAN_RELEASE=bookworm

# ---- build -----------------------------------------------------------------
FROM rust:${RUST_VERSION}-slim-${DEBIAN_RELEASE} AS build
# cmake/clang: for crates with C parts (ring, possibly aws-lc-sys). protoc is
# not needed: prost-build uses protoc-bin-vendored.
RUN apt-get update \
 && apt-get install -y --no-install-recommends pkg-config cmake clang make ca-certificates \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# Only mvid-bridge and its dependencies are compiled (mvid-app's libwebrtc is
# never downloaded). --locked: build exactly what Cargo.lock pins.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p mvid-bridge \
 && install -m 0755 target/release/mvid-bridge /usr/local/bin/mvid-bridge

# ---- runtime ---------------------------------------------------------------
FROM debian:${DEBIAN_RELEASE}-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates tini \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /var/lib/mvid-bridge --create-home mvid
COPY --from=build /usr/local/bin/mvid-bridge /usr/local/bin/mvid-bridge
COPY LICENSE THIRD_PARTY_NOTICES.md /usr/share/doc/mvid-bridge/
USER mvid
WORKDIR /var/lib/mvid-bridge
VOLUME ["/var/lib/mvid-bridge"]
# Config path for every subcommand (run, check-config, gen-cert); --config
# overrides it.
ENV MVID_BRIDGE_CONFIG=/etc/mvid-bridge/config.toml
# LiveKit webhook listener and /healthz (internal).
EXPOSE 8090
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/mvid-bridge"]
CMD ["run"]
