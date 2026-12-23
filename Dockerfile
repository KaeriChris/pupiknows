# syntax=docker/dockerfile:1
#
# Knowledgebase – Container-Image.
# Basis-Images per SHA-256-Digest fixiert; Aktualisierung per PR (Dependabot).

# ---------- Bauen ----------
FROM rust:1.100.0-trixie@sha256:e84068000361bf3d4a5ba2b7647f62893528b1eb9f847d7a23b493f5ce8ea254 AS build
WORKDIR /src
ENV CARGO_TERM_COLOR=never CARGO_INCREMENTAL=0
# Leer für das normale Image; nur compose.demo.yaml setzt FEATURES=demo.
ARG FEATURES=""
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked ${FEATURES:+--features "$FEATURES"} \
 && install -D -m 0755 target/release/knowledgebase /out/knowledgebase \
 && install -D -m 0755 target/release/kb-extract /out/kb-extract

# ---------- Laufzeit ----------
FROM debian:13.8-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
# Aktuelle Debian-Sicherheitsupdates beim Bau einspielen, danach Paketlisten entfernen.
# libssl3t64: libcrypto für SQLCipher (Debian-gepflegt, Updates über den Image-Neubau).
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get -y --no-install-recommends upgrade \
 && DEBIAN_FRONTEND=noninteractive apt-get -y --no-install-recommends install libssl3t64 \
 && rm -rf /var/lib/apt/lists/* /var/cache/apt/* /var/log/* \
 && groupadd --system --gid 10001 kb \
 && useradd --system --uid 10001 --gid 10001 --no-create-home --home-dir /nonexistent \
        --shell /usr/sbin/nologin kb \
 && install -d -o 10001 -g 10001 -m 0700 /data

COPY --from=build /out/ /usr/local/bin/

LABEL org.opencontainers.image.title="Knowledgebase" \
      org.opencontainers.image.source="https://github.com/KaeriChris/pupiknows"

ENV KB_LISTEN=0.0.0.0:8080 KB_DATA_DIR=/data
USER 10001:10001
WORKDIR /data
EXPOSE 8080
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD ["/usr/local/bin/knowledgebase", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/knowledgebase"]
CMD ["serve"]
