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
# First, because a folder that ADD makes gets the mode of its file, and then
# nobody but root can open it.
RUN install -d -m 755 /usr/share/slim-email-server/models/bge-small-en-v1.5
# The small model for search by meaning (BAAI, MIT licence), so nothing has to be
# downloaded. The checksums are those of the desktop app.
ADD --chmod=644 --checksum=sha256:094f8e891b932f2000c92cfc663bac4c62069f5d8af5b5278c4306aef3084750 https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/5c38ec7c405ec4b44b94cc5a9bb96e735b38267a/config.json /usr/share/slim-email-server/models/bge-small-en-v1.5/
ADD --chmod=644 --checksum=sha256:d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66 https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/5c38ec7c405ec4b44b94cc5a9bb96e735b38267a/tokenizer.json /usr/share/slim-email-server/models/bge-small-en-v1.5/
ADD --chmod=644 --checksum=sha256:3c9f31665447c8911517620762200d2245a2518d6e7208acc78cd9db317e21ad https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/5c38ec7c405ec4b44b94cc5a9bb96e735b38267a/model.safetensors /usr/share/slim-email-server/models/bge-small-en-v1.5/
COPY --from=build /src/target/release/slim-email-server /usr/local/bin/
# install.sh takes it from here, so both always fit together.
COPY compose.yaml /usr/share/slim-email-server/
# Fewer malloc arenas keep memory low with several threads.
ENV MALLOC_ARENA_MAX=2
# Reading mail for the search is slow work in the background: two threads at most.
ENV SLIM_EMAIL_SMART_SEARCH=english COMAIL_RESOURCE_DIR=/usr/share/slim-email-server RAYON_NUM_THREADS=2 HF_HOME=/tmp/models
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
