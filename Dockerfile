# syntax=docker/dockerfile:1.7

FROM rust:1-trixie AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked

FROM gcr.io/distroless/cc-debian13:nonroot AS runtime

WORKDIR /app

COPY --from=builder /app/target/release/rust-sync-proxy /usr/local/bin/rust-sync-proxy

ENV PORT=8787
ENV RUST_LOG=info
ENV MALLOC_CONF=background_thread:true,dirty_decay_ms:500,muzzy_decay_ms:500

EXPOSE 8787

USER 10001:999

ENTRYPOINT ["/usr/local/bin/rust-sync-proxy"]
