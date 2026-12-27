# syntax=docker/dockerfile:1
# plus-backend all-in-one image: postgres + backend + cloudflared + rclone.
# Built for cheap single-slot container hosts: one image, one port, everything
# inside, state confined to a single data directory.

FROM rust:1-trixie AS build

WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY .cargo ./.cargo
COPY database ./database
COPY src ./src

# rust-toolchain.toml pins the toolchain; the rustup shim in the official
# image fetches it on first cargo invocation.
RUN cargo build --release --locked && \
    cp target/release/plus-backend /plus-backend && \
    strip /plus-backend


FROM debian:trixie-slim AS runtime

RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        postgresql \
        ca-certificates \
        curl \
        bash \
        tzdata \
        unzip && \
    rm -rf /var/lib/apt/lists/*

# cloudflared: the tunnel is the only ingress path on NAT/container hosts.
RUN curl -fsSL -o /usr/local/bin/cloudflared \
        "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64" && \
    chmod +x /usr/local/bin/cloudflared

# rclone pinned current release: backup shipping to any s3-compatible bucket.
# debian's repo build is years behind and its b2 support is unreliable.
RUN curl -fsSL -o /tmp/rclone.zip \
        "https://downloads.rclone.org/v1.72.0/rclone-v1.72.0-linux-amd64.zip" && \
    unzip -j /tmp/rclone.zip '*/rclone' -d /usr/local/bin && \
    chmod +x /usr/local/bin/rclone && \
    rm /tmp/rclone.zip

COPY --from=build /plus-backend /usr/local/bin/plus-backend
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
COPY docker/seed-catalog.sql /usr/local/share/plus-backend/seed-catalog.sql
RUN chmod +x /usr/local/bin/entrypoint.sh

# Everything mutable lives under DATA_DIR so hosts that persist exactly one
# directory keep the whole service across redeploys.
ENV DATA_DIR=/data \
    BACKEND_BIND=0.0.0.0:8080

VOLUME ["/data"]
EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
