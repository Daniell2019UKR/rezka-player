FROM rust:1.100.1-bookworm AS build
WORKDIR /app
COPY server/Cargo.toml server/Cargo.lock ./
COPY server/src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --locked --release && cp /app/target/release/rezka-player /usr/local/bin/

FROM debian:bookworm-slim
ADD --chmod=0444 --checksum=sha256:f7e4c43a845b76c66e69345710b3544755f94f08b8561570b26c1cb6580e56bc https://github.com/ytdl-org/ytdl-nightly/releases/download/2026.11.29/youtube-dl /opt/youtube-dl
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates ffmpeg nftables python3 util-linux && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/rezka-player /usr/local/bin/
COPY server/egress-guard.sh /usr/local/bin/egress-guard
ENTRYPOINT ["/bin/sh", "/usr/local/bin/egress-guard", "player", "rezka-player"]
