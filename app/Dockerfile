# editor-photos: the Rust server (rust/) serving the browser code (public/). Built by the deploy
# template with app/ as context. Node only appears in a build-time stage that tests the browser
# code; the runtime image contains no Node and no server JavaScript.
# Debian trixie because ONNX Runtime's prebuilt static library (linked by the `ort` crate) needs
# GCC ≥ 13's libstdc++; LibRaw (dcraw_emu) and exiftool for DNGs, as in the JS image.
FROM rust:1-trixie@sha256:a3425cc9e3be1e8aca3742fa9d3e149779c8c53f444da067f6747d5d0d6af882 AS build
WORKDIR /src/rust
COPY rust/ ./
# `ort` downloads its ONNX Runtime archive (cdn.pyke.io) during the build
RUN cargo build --release --locked --workspace

# Unit tests of the browser code (public/edit/*.js), build time only
FROM node:24.24.0-bookworm-slim@sha256:115c0283a4266dd3efe6c0cd3841738842d8fd66fb8b4fd2eebbaee2ff7d27b8 AS browser-test
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci
COPY public ./public
COPY test ./test
COPY e2e/make-test-images.js ./e2e/make-test-images.js
RUN npm test && touch /tmp/browser-tests-passed

# Tests run as part of every image build, so a broken image never ships
FROM build AS test
COPY --from=browser-test /tmp/browser-tests-passed /tmp/browser-tests-passed
RUN apt-get update \
    && apt-get install -y --no-install-recommends libraw-bin libimage-exiftool-perl \
    && rm -rf /var/lib/apt/lists/* \
    && cargo test --release --locked --workspace \
    && touch /tmp/tests-passed

FROM debian:trixie-slim@sha256:353279db7fe205451ab3aaf24621c31ce51c344b72fc8a1e9e8003dc03833747 AS runtime
# util-linux provides setpriv for the entrypoint's privilege drop
RUN apt-get update \
    && apt-get install -y --no-install-recommends libraw-bin libimage-exiftool-perl libstdc++6 curl ca-certificates util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 editor-photos \
    && useradd --system --uid 10001 --gid 10001 --home-dir /app --no-create-home editor-photos \
    && mkdir -p /app/data /app/cache \
    && chown editor-photos:editor-photos /app/data /app/cache
WORKDIR /app
COPY --from=test /tmp/tests-passed /tmp/tests-passed
COPY --from=build /src/rust/target/release/editor-photos /app/editor-photos
COPY public /app/public
COPY rust/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
# Same layout as the JS image: models are downloaded on first use into the cache volume
ENV DATA_DIR=/app/data CACHE_DIR=/app/cache MODEL_DIR=/app/cache/models PUBLIC_DIR=/app/public
# Starts as root only to hand the volumes (root-owned from the JS image) to uid 10001, then drops
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["/app/editor-photos"]
