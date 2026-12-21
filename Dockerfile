FROM rust:1-slim-bookworm AS builder
WORKDIR /src

# Cache dependency compilation separately from source edits.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
RUN touch src/main.rs && cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 1000 board \
    && useradd -u 1000 -g 1000 -m -s /usr/sbin/nologin board \
    && mkdir -p /data \
    && chown 1000:1000 /data

COPY --from=builder /src/target/release/board /usr/local/bin/board

USER 1000:1000
WORKDIR /data
ENV AGENT_BOARD_DB=/data/board.db \
    AGENT_BOARD_BIND=0.0.0.0 \
    PORT=7878
EXPOSE 7878

ENTRYPOINT ["/usr/local/bin/board"]
CMD ["serve"]
