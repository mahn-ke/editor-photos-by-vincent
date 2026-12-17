# Rust port of the editor-photos server. Build from the repository root (the image needs both
# app-rs/ and the unchanged browser code in app/public):
#   docker build -f app-rs/Dockerfile -t editor-photos-rs .
# Debian trixie because ONNX Runtime's prebuilt static library (linked by the `ort` crate) needs
# GCC ≥ 13's libstdc++; LibRaw (dcraw_emu) and exiftool for DNGs, as in the JS image.
FROM rust:1-trixie AS build
WORKDIR /src/app-rs
COPY app-rs/ ./
# `ort` downloads its ONNX Runtime archive (cdn.pyke.io) during the build
RUN cargo build --release --locked --workspace

# Tests run as part of every image build, so a broken image never ships
FROM build AS test
RUN apt-get update \
    && apt-get install -y --no-install-recommends libraw-bin libimage-exiftool-perl \
    && rm -rf /var/lib/apt/lists/* \
    && cargo test --release --locked --workspace \
    && touch /tmp/tests-passed

FROM debian:trixie-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends libraw-bin libimage-exiftool-perl libstdc++6 curl ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --user-group --home-dir /app --no-create-home editor-photos \
    && mkdir -p /app/data /app/cache \
    && chown editor-photos:editor-photos /app/data /app/cache
WORKDIR /app
COPY --from=test /tmp/tests-passed /tmp/tests-passed
COPY --from=build /src/app-rs/target/release/editor-photos /app/editor-photos
COPY app/public /app/public
# Same layout as the JS image: models are downloaded on first use into the cache volume
ENV DATA_DIR=/app/data CACHE_DIR=/app/cache MODEL_DIR=/app/cache/models PUBLIC_DIR=/app/public
USER editor-photos
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=10s --retries=5 CMD ["curl", "-f", "http://localhost:3000/healthz"]
CMD ["/app/editor-photos"]
