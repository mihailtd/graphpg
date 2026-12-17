# syntax=docker/dockerfile:1

# --- Build: a fully static musl binary for graphpg-worker -------------------------------
# Base images are pinned by digest to match the root Dockerfile.
FROM rust:1.100.1-alpine@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915 AS build
RUN apk add --no-cache musl-dev build-base cmake perl
WORKDIR /src
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY crates/graphpg/Cargo.toml crates/graphpg/Cargo.toml
COPY crates/graphpg-ui/Cargo.toml crates/graphpg-ui/Cargo.toml
COPY crates/graphpg-worker/Cargo.toml crates/graphpg-worker/Cargo.toml

# Compile dependencies against stand-in sources first so source-only edits reuse the cache.
RUN mkdir -p crates/graphpg/src crates/graphpg-ui/src crates/graphpg-worker/src \
    && echo 'fn main() {}' > crates/graphpg/src/main.rs && touch crates/graphpg/src/lib.rs \
    && touch crates/graphpg-ui/src/lib.rs \
    && echo 'fn main() {}' > crates/graphpg-worker/src/main.rs && touch crates/graphpg-worker/src/lib.rs \
    && cargo build --release --locked --bin graphpg-worker \
    && rm -rf crates/graphpg/src crates/graphpg-ui/src crates/graphpg-worker/src

COPY crates ./crates
RUN touch crates/graphpg-worker/src/main.rs crates/graphpg-worker/src/lib.rs \
    && cargo build --release --locked --bin graphpg-worker \
    && cp target/release/graphpg-worker /graphpg-worker

# --- Runtime: distroless static --------------------------------------------------------
FROM gcr.io/distroless/static-debian12:nonroot@sha256:afa5c872c891853ca7fcf1f12c3edb23f7eeef36189728842dd51042ff57f7ab

ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="graphpg-worker" \
      org.opencontainers.image.description="PostgreSQL-backed background worker and apalis-board for graphpg" \
      org.opencontainers.image.source="https://github.com/mihailtd/graphpg" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"

COPY --from=build /graphpg-worker /usr/local/bin/graphpg-worker
WORKDIR /app
USER 65532:65532
EXPOSE 8081
ENTRYPOINT ["/usr/local/bin/graphpg-worker"]
