# syntax=docker/dockerfile:1

FROM node:22.24.0-trixie-slim@sha256:45721e27b64d8e502e2f73c1662ecc4ec1e21da6c750402cbff7b508b4e42298 AS webui
WORKDIR /src/app
COPY app/package.json app/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm \
    npm ci --no-audit --no-fund
COPY app/ ./
RUN npm run build

FROM rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS builder
WORKDIR /src
ARG TARGETARCH
RUN test "$TARGETARCH" = amd64 || { echo "Blushift requires --platform linux/amd64" >&2; exit 1; }
COPY deps-lock.json ./
COPY tools/ocr/win-ocr.ps1 tools/ocr/
COPY tools/packaging/licenses/GPL-2.0.txt tools/packaging/licenses/
COPY crates/ crates/
COPY linux-headless/ linux-headless/
# blushift-engine embeds the complete Vite build and its offline reference data.
COPY --from=webui /src/app/dist/ app/dist/
ARG CARGO_BUILD_JOBS=2
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    BLUSHIFT_REQUIRE_DIST=1 cargo build --locked --release --jobs "$CARGO_BUILD_JOBS" \
        --manifest-path linux-headless/Cargo.toml --bin blushift-linux-headless --target-dir /build

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl cyanrip flac mkvtoolnix \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 blushift \
    && useradd --uid 10001 --gid 10001 --no-log-init --no-create-home \
        --home-dir /config --shell /usr/sbin/nologin blushift \
    && install -d -m 0700 -o 10001 -g 10001 /config /output
COPY LICENSE NOTICE /usr/share/doc/blushift/
COPY crates/blushift-engine/data/disc-catalog/LICENSE /usr/share/doc/blushift/disc-catalog.LICENSE
COPY --from=builder /build/release/blushift-linux-headless /usr/local/bin/
ENV HOME=/config \
    XDG_DATA_HOME=/config \
    XDG_CONFIG_HOME=/config/.config \
    XDG_CACHE_HOME=/config/.cache \
    LANG=C.UTF-8
USER 10001:10001
WORKDIR /output
RUN blushift-linux-headless --version \
    && mkvmerge --version && mkvextract --version && mkvpropedit --version \
    && flac --version
EXPOSE 17890/tcp
ENTRYPOINT ["/usr/local/bin/blushift-linux-headless"]
# Docker forwards to the container interface. Compose publishes only on host loopback.
CMD ["serve", "--bind", "lan", "--port", "17890", "--no-daemon"]
