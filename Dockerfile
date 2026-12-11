# Relay server image (used for hosting on Render, Fly, etc.)
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/beam /usr/local/bin/beam
# Render sets PORT; BEAM_HOST_KEY (optional) restricts who can start streams.
ENTRYPOINT ["beam", "relay", "--no-tls"]
