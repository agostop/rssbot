FROM ghcr.io/rust-lang/rust:nightly-slim AS source

WORKDIR /app
COPY Cargo.toml Cargo.lock build.rs ./
COPY locales ./locales
COPY src ./src
COPY tests ./tests
COPY tbot ./tbot
RUN test -f tbot/Cargo.toml || { \
    echo "The tbot submodule is missing; run 'git submodule update --init --recursive' before building." >&2; \
    exit 1; \
}

FROM source AS test
RUN rustup component add rustfmt \
    && cargo fmt --all -- --check \
    && cargo test --locked

FROM source AS builder
RUN cargo build --locked --release

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 rssbot

COPY --from=builder /app/target/release/rssbot /usr/local/bin/rssbot

USER 10001
ENV PORT=8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/rssbot"]
