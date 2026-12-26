# syntax=docker/dockerfile:1
#
# Katzalog – Container-Image.
# Basis-Images per SHA-256-Digest fixiert; vor jedem Release von Hand aktualisieren.

# ---------- Bauen ----------
FROM rust:1.100.1-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS build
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

# ---------- Sprachmodell für „Ähnliche Inhalte“ ----------
# multilingual-e5-small (MIT, Lizenztext in crates/kb-extract/model/LICENSE), auf
# einen festen Stand und per SHA-256 fixiert. Geladen wird es nur hier beim Bau.
FROM scratch AS model
ARG MODEL=https://huggingface.co/intfloat/multilingual-e5-small/resolve/614241f622f53c4eeff9890bdc4f31cfecc418b3
ADD --chmod=0644 --checksum=sha256:dd476dd0c2514e9b9be83aeb3853fac0763e0bdf4a71645407587d77c48a2d88 \
    ${MODEL}/onnx/model_qint8_avx512_vnni.onnx /kb-model/model.onnx
ADD --chmod=0644 --checksum=sha256:0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39 \
    ${MODEL}/tokenizer.json /kb-model/tokenizer.json
COPY --chmod=0644 crates/kb-extract/model/LICENSE /kb-model/LICENSE

# ---------- Laufzeit ----------
FROM debian:13.8-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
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

COPY --from=model / /usr/local/bin/
COPY --from=build /out/ /usr/local/bin/

LABEL org.opencontainers.image.title="Katzalog" \
      org.opencontainers.image.source="https://github.com/KaeriChris/katzalog"

ENV KB_LISTEN=0.0.0.0:8080 KB_DATA_DIR=/data
USER 10001:10001
WORKDIR /data
EXPOSE 8080
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD ["/usr/local/bin/knowledgebase", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/knowledgebase"]
CMD ["serve"]
