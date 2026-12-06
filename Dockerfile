# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    bash \
    ca-certificates \
    curl \
    dbus-x11 \
    gnome-keyring \
    libsecret-1-0 \
    && rm -rf /var/lib/apt/lists/*

ENV HOME=/data
ENV PATH="/data/.local/bin:/usr/local/bin:${PATH}"
WORKDIR /data

# Install official Antigravity CLI (`agy`) for Linux
RUN mkdir -p /data && curl -fsSL https://antigravity.google/cli/install.sh | bash

COPY --from=builder /src/target/release/agyproxy /usr/local/bin/agyproxy
COPY deploy/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod +x /usr/local/bin/docker-entrypoint.sh

VOLUME ["/data"]
EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["agyproxy", "serve", "--bind", "0.0.0.0:8080"]
