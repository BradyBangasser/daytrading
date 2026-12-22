# Build: docker compose build   (see deploy/README.md)
FROM rust:1-bookworm AS build
# Cargo features to build in, e.g. FEATURES=push for phone notifications (set it in .env).
ARG FEATURES=""
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web
RUN cargo build --release --locked --features "$FEATURES" && strip target/release/daytrader

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tzdata && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home /app trader && mkdir -p /app/data /app/reports /app/logs && chown -R trader /app
WORKDIR /app
COPY --from=build /src/target/release/daytrader /usr/local/bin/daytrader
COPY config ./config
USER trader
EXPOSE 8642
HEALTHCHECK --interval=60s --timeout=5s CMD ["/bin/sh", "-c", "exec 3<>/dev/tcp/127.0.0.1/8642"]
CMD ["daytrader", "serve"]
