# The LB image: our own source built with the pinned toolchain, both
# base images held still by digest. The FROM tag is this build's
# compiler pin; rust-toolchain.toml is deliberately not copied in, so
# rustup does not also install the repo's rustfmt/clippy components.
# Keep the tag and the toolchain file in step when bumping either.
FROM rust:1.95.0-slim-trixie@sha256:e14e87345b4d5964ddcc3491d27ee046a0f23820f340c3c1e24da6880141f7c0 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p lb

# Same Debian release as the build stage, so the binary meets the glibc
# it was linked against. ca-certificates: the reference endpoint is
# https.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/arkiv-lb /usr/local/bin/arkiv-lb
# The stats file's directory (config: stats.file), owned by the LB's
# uid so the named volume mounted there is writable from the start.
RUN mkdir -p /var/lib/arkiv-lb && chown 65534:65534 /var/lib/arkiv-lb
USER 65534:65534
# The config is mounted in by compose.
ENTRYPOINT ["arkiv-lb", "/etc/arkiv-lb/config.toml"]
