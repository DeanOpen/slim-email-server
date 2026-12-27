# From the repository's root:
#   docker build --platform linux/amd64 -f cloudflare/container/Dockerfile .
# Cloudflare runs only linux/amd64.
FROM rust:1-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake libdbus-1-dev libssl-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY vendor vendor
COPY src src
COPY cloudflare/container cloudflare/container
ARG CARGO_BUILD_JOBS
RUN cargo build --release --locked --manifest-path cloudflare/container/Cargo.toml

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates libdbus-1-3 libssl3 \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 10001 --no-create-home --shell /usr/sbin/nologin slim-email \
 && install -d -o slim-email -g slim-email -m 700 /data
COPY --from=build /src/cloudflare/container/target/release/slim-email-cloudflare /usr/local/bin/
USER slim-email
ENV MALLOC_ARENA_MAX=2 SLIM_EMAIL_DATA_DIR=/data
EXPOSE 8080 8081
ENTRYPOINT ["slim-email-cloudflare"]
