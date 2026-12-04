# Multi-stage build for Linux amd64 and arm64. The default target runs Brisk.
FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock README.md ./
COPY .cargo ./.cargo
COPY crates ./crates
COPY xtask ./xtask

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked -p brisk-cli -p brisk-dataframe \
    && mkdir -p /out \
    && cp target/release/brisk target/release/libbrisk_dataframe.so target/release/libbrisk_dataframe.a /out/

# Export the C libraries and public header with docker build --target cabi --output dist .
FROM scratch AS cabi

COPY --from=builder /out/libbrisk_dataframe.so /out/libbrisk_dataframe.a /lib/
COPY --from=builder /src/crates/brisk-dataframe/include/brisk.h /include/brisk.h

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home brisk

COPY --from=builder /out/brisk /usr/local/bin/brisk

USER brisk
WORKDIR /home/brisk

# HTTP and Console and an optional fixed reverse-worker TCP port.
EXPOSE 8080 9001

ENTRYPOINT ["/usr/local/bin/brisk"]
CMD ["serve", "--http", "0.0.0.0:8080"]
