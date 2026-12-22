# syntax=docker/dockerfile:1
# Default Percona Server for MongoDB 9.0 image. Override: docker compose build --build-arg MONGO_IMAGE=...
ARG MONGO_IMAGE=percona/percona-server-mongodb:9.0

# `bookworm` tracks stable Rust (new enough for current `bson`/`time` deps).
FROM rust:bookworm AS builder
ENV CARGO_BUILD_JOBS=2
WORKDIR /build
COPY Cargo.lock ./
COPY extension-sys-mongodb ./extension-sys-mongodb
COPY extension-sdk-mongodb ./extension-sdk-mongodb
COPY e2e-tests/e2e-extension ./e2e-tests/e2e-extension
COPY e2e-tests/performance/fixture ./e2e-tests/performance/fixture
COPY e2e-tests/mongo-extension-fuzz ./e2e-tests/mongo-extension-fuzz
RUN <<'EOF' cat > Cargo.toml
[workspace]
resolver = "2"
members = [
    "extension-sys-mongodb",
    "extension-sdk-mongodb",
    "e2e-tests/e2e-extension",
    "e2e-tests/performance/fixture",
    "e2e-tests/mongo-extension-fuzz",
]

[workspace.package]
version = "0.1.0"
edition = "2021"
license = "MIT"
EOF
RUN mkdir /fixtures && cargo build --release -p sdk_performance_fixture -p e2e_extension \
    && cp target/release/libsdk_performance_fixture.so /fixtures/sdk_source.so \
    && cp target/release/libe2e_extension.so /fixtures/sdk_map.so
RUN set -e; for stage in typed passthrough window; do \
      cargo build --release -p e2e_extension --features "$stage"; \
      cp target/release/libe2e_extension.so "/fixtures/sdk_$stage.so"; \
    done

FROM builder AS fuzz
RUN cargo build --release -p mongo_extension_fuzz
ENTRYPOINT ["/build/target/release/mongo_extension_fuzz"]

FROM ${MONGO_IMAGE} AS mongo
USER root
COPY --from=builder /fixtures/ /usr/local/lib/mongo-extensions/
RUN set -e; mkdir -p /etc/mongo/extensions /data/db /data/configdb; \
    for stage in sdk_map sdk_source sdk_typed sdk_passthrough sdk_window; do \
      echo "sharedLibraryPath: /usr/local/lib/mongo-extensions/$stage.so" > "/etc/mongo/extensions/$stage.conf"; \
    done; \
    printf 'extensionOptions:\n  e2eExtensionParam: sdk_manifest_probe\n' >> /etc/mongo/extensions/sdk_map.conf; \
    chown -R mongodb /etc/mongo/extensions /usr/local/lib/mongo-extensions /data/db /data/configdb
USER mongodb
EXPOSE 27017
CMD ["mongod", "--bind_ip_all", "--wiredTigerCacheSizeGB", "0.25", "--setParameter", "featureFlagExtensionsAPI=true", "--setParameter", "featureFlagExtensionsApiSignatureValidation=false", "--extensionsConfigPath", "/etc/mongo/extensions", "--loadExtensions", "sdk_map,sdk_source,sdk_typed,sdk_passthrough,sdk_window"]
