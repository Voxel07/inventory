# Build from the repository root with the backend context (the binary embeds the baseline schema):
#   docker build -f backend/rust/Dockerfile -t inventory-api:rust backend
## Stage 1: compile the release binary
FROM rust:1.99-bookworm AS build
# aws-lc-sys (JWT signatures, TLS) compiles C sources with cmake.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake clang \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace

COPY rust/Cargo.toml rust/Cargo.lock ./rust/
COPY rust/dev-seed.sql ./rust/
COPY rust/src ./rust/src
COPY src/main/resources/db/migration/V1.0.0__init.sql ./src/main/resources/db/migration/V1.0.0__init.sql

WORKDIR /workspace/rust
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/workspace/rust/target,sharing=locked \
    cargo build --locked --release \
    && cp target/release/inventory-backend /inventory-backend \
    && mkdir -p /data/media

## Stage 2: minimal runtime (glibc, CA certificates, non-root user)
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /inventory-backend /app/inventory-backend
COPY --from=build --chown=65532:65532 /data /data

ENV RUST_BIND_ADDRESS=0.0.0.0 \
    RUST_PORT=8080 \
    MEDIA_LOCAL_DIRECTORY=/data/media
EXPOSE 8080
USER nonroot

# "init-db" creates the database if needed and applies the baseline once; it is a no-op afterwards:
#   docker run --rm -e DATABASE_URL=... inventory-api:rust init-db
ENTRYPOINT ["/app/inventory-backend"]
