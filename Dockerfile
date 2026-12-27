# Build for one or both kinds of machine:
#   docker buildx build --platform linux/arm64,linux/amd64 -t slim-email-server .
# vendor/comail must be a real folder (a git submodule), not a symlink.
# The digests fix what is built; update them together with the dependencies.
FROM rust:1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake libdbus-1-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY vendor vendor
COPY src src
# On a small machine: --build-arg CARGO_BUILD_JOBS=1
ARG CARGO_BUILD_JOBS
RUN cargo build --release --locked

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS base
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates libdbus-1-3 \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/slim-email-server /usr/local/bin/
# install.sh takes it from here, so both always fit together.
COPY compose.yaml /usr/share/slim-email-server/
# Fewer malloc arenas keep memory low with several threads.
ENV MALLOC_ARENA_MAX=2
EXPOSE 8787
ENTRYPOINT ["slim-email-server"]

# For hosts that run containers as root and mount one folder, such as RunPod:
#   docker build --target one-folder .
# The key comes from SLIM_EMAIL_KEY.
FROM base AS one-folder
ENV SLIM_EMAIL_DATA_DIR=/workspace/slim-email-server

# The usual image. No VOLUME: without a mount the server refuses to start,
# instead of losing everything when the container is replaced.
FROM base AS server
RUN useradd --uid 10001 --no-create-home --shell /usr/sbin/nologin slim-email \
 && install -d -o slim-email -g slim-email -m 700 /data /keys
USER slim-email
ENV SLIM_EMAIL_DATA_DIR=/data SLIM_EMAIL_KEY_FILE=/keys/server.key
HEALTHCHECK --interval=60s --timeout=6s --start-period=30s CMD ["slim-email-server", "healthcheck"]
