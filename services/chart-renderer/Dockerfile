# syntax=docker/dockerfile:1.7
FROM rust:1-bookworm AS builder
ARG SCCACHE_VERSION=0.20.1
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) archive_arch=x86_64; checksum=c9f6c5a3ae84d9da0956b28c357a365827bda33f3383647fc0b67484c74a5ea9 ;; \
      arm64) archive_arch=aarch64; checksum=505324daad5fcbb1a3cab5d57d26ef42baf4d10b236df7de93a008196f1f2230 ;; \
      *) echo "unsupported TARGETARCH=$TARGETARCH" >&2; exit 2 ;; \
    esac && \
    archive="sccache-v${SCCACHE_VERSION}-${archive_arch}-unknown-linux-musl.tar.gz" && \
    curl --fail --location --silent --show-error \
      --retry 5 --retry-delay 2 --retry-all-errors \
      --output "/tmp/${archive}" \
      "https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/${archive}" && \
    echo "${checksum}  /tmp/${archive}" | sha256sum --check - && \
    tar --extract --gzip --file "/tmp/${archive}" --strip-components=1 \
      --directory /usr/local/bin "sccache-v${SCCACHE_VERSION}-${archive_arch}-unknown-linux-musl/sccache" && \
    rm "/tmp/${archive}" && \
    sccache --version
ENV CARGO_INCREMENTAL=0 \
    RUSTC_WRAPPER=/usr/local/bin/sccache \
    SCCACHE_DIR=/var/cache/sccache
WORKDIR /build
COPY crates/centaur-chart-renderer/ crates/centaur-chart-renderer/
ARG RUST_BUILD_PROFILE=release
RUN --mount=type=cache,id=chart-renderer-cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=chart-renderer-cargo-git-${TARGETARCH},target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=chart-renderer-sccache-${TARGETARCH},target=/var/cache/sccache,sharing=locked \
    case "$RUST_BUILD_PROFILE" in \
      release) cargo build --release --locked --manifest-path crates/centaur-chart-renderer/Cargo.toml && cp crates/centaur-chart-renderer/target/release/centaur-chart-renderer /usr/local/bin/centaur-chart-renderer ;; \
      debug|dev) cargo build --locked --manifest-path crates/centaur-chart-renderer/Cargo.toml && cp crates/centaur-chart-renderer/target/debug/centaur-chart-renderer /usr/local/bin/centaur-chart-renderer ;; \
      *) echo "unsupported RUST_BUILD_PROFILE=$RUST_BUILD_PROFILE" >&2; exit 2 ;; \
    esac && \
    sccache --show-stats

FROM debian:bookworm-slim
RUN --mount=type=cache,id=chart-renderer-apt-cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,id=chart-renderer-apt-lib,target=/var/lib/apt,sharing=locked \
    printf '%s\n' "Acquire::Retries \"5\";" "Acquire::http::Timeout \"30\";" "Acquire::https::Timeout \"30\";" > /etc/apt/apt.conf.d/80-network-retries \
    && apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates \
      fontconfig \
      fonts-dejavu-core \
    && fc-cache -f \
    && rm -rf /var/lib/apt/lists/*
RUN groupadd --gid 1001 agent \
    && useradd --uid 1001 --gid 1001 --create-home --home-dir /home/agent --shell /bin/bash agent
COPY --from=builder /usr/local/bin/centaur-chart-renderer /usr/local/bin/centaur-chart-renderer
ENV BIND_ADDR=0.0.0.0:8080 \
    RUST_MIN_STACK=16777216
EXPOSE 8080
USER agent
ENTRYPOINT ["centaur-chart-renderer"]
