# Staty — multi-stage build producing a minimal scratch runtime image.
#
# Builder: rust:1.89-alpine (musl target), so the release binary is statically
# linked and needs no libc or shared libraries in the runtime image.
# Runtime: scratch + the single `staty` binary. No shell, no package manager.

FROM rust:1.89-alpine AS builder

RUN apk add --no-cache musl-dev

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web

# --locked guarantees the exact dependency versions pinned in Cargo.lock.
# web/ assets are embedded into the binary at compile time via include_str!.
RUN cargo build --release --locked

FROM scratch

COPY --from=builder /build/target/release/staty /staty

EXPOSE 8080

# Inside the container the host root is expected at /host (mount /:/host:ro).
ENV STATY_HOST_ROOT=/host \
    STATY_BIND=0.0.0.0:8080

# Run as nobody:nogroup (numeric IDs work without /etc/passwd in scratch).
USER 65534:65534

STOPSIGNAL SIGTERM

ENTRYPOINT ["/staty"]
