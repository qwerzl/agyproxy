# syntax=docker/dockerfile:1

FROM rust:1-trixie AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked
COPY deploy/docker-entrypoint.rs ./deploy/docker-entrypoint.rs
RUN rustc --edition=2024 -O -C strip=symbols deploy/docker-entrypoint.rs -o /usr/local/bin/docker-entrypoint

FROM debian:trixie-slim AS runtime-deps
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl dbus gnome-keyring libsecret-1-0 libsecret-tools \
    && rm -rf /var/lib/apt/lists/*
ARG TARGETARCH
# Official CLI 1.5.25, verified against Google's release manifests.
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) platform=linux-x64; archive=cli_linux_x64.tar.gz; checksum=b14aeb6be86ba4111ed327e18c6b7b624bb17d34dbf9d72b9e3abb77af7caf1108a45fe6f480764f1e95adeb684bc4112642bc0ce4d5a7637a6eef74edf85e0a ;; \
      arm64) platform=linux-arm; archive=cli_linux_arm64.tar.gz; checksum=dc0b974affde9623b159eec34d72fd48f0d220538a7fa60c68ff78615e65b732a3e02069f0c46c3c7d25493a19f9a6da6fe60dd71d35dc3eb1dc5718b747d446 ;; \
      *) echo "Unsupported Antigravity architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    curl -fsSL "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.25-4542227695927296/$platform/$archive" -o /tmp/agy.tar.gz; \
    echo "$checksum  /tmp/agy.tar.gz" | sha512sum -c -; \
    tar -xzf /tmp/agy.tar.gz -C /tmp antigravity; \
    install -D /tmp/antigravity /runtime/usr/local/bin/agy

# Copy only native executables, their shared libraries, and D-Bus config.
RUN set -eu; \
    for binary in /usr/bin/dbus-daemon /usr/bin/gnome-keyring-daemon; do \
      install -D "$binary" "/runtime$binary"; \
    done; \
    for library in /usr/lib/*/libsecret-1.so.0 $(ldd /usr/bin/dbus-daemon /usr/bin/gnome-keyring-daemon /runtime/usr/local/bin/agy /usr/lib/*/libsecret-1.so.0 \
      | awk '/=> \// {print $3} /^[[:space:]]+\// {print $1}' | sort -u); do \
      directory=$(readlink -f "$(dirname "$library")"); \
      install -D "$library" "/runtime$directory/$(basename "$library")"; \
    done; \
    mkdir -p /runtime/usr/share /runtime/etc /runtime/data; \
    cp -a /usr/share/dbus-1 /runtime/usr/share/; \
    cp -a /etc/dbus-1 /runtime/etc/; \
    chmod 0700 /runtime/data

FROM gcr.io/distroless/cc-debian13:latest@sha256:2ff50a5ca32d33e00b1889977ea63e1baec14ae20cc6e0d4eb7559cf788934a0 AS runtime
COPY --from=runtime-deps /runtime/ /
COPY --from=builder /src/target/release/agyproxy /usr/local/bin/agyproxy
COPY --from=builder /usr/local/bin/docker-entrypoint /usr/local/bin/docker-entrypoint
ENV HOME=/data
ENV PATH=/usr/local/bin:/usr/bin
WORKDIR /data
VOLUME ["/data"]
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/docker-entrypoint"]
CMD ["agyproxy", "serve", "--bind", "0.0.0.0:8080"]
