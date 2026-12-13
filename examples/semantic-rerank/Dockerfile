# syntax=docker/dockerfile:1
# MongoDB 9.0 + $semanticRerank example. Build from repo root context.
ARG MONGO_IMAGE=percona/percona-server-mongodb:9.0

FROM rust:bookworm AS builder
ENV CARGO_BUILD_JOBS=2
WORKDIR /build
COPY Cargo.lock ./
COPY extension-sys-mongodb ./extension-sys-mongodb
COPY extension-sdk-mongodb ./extension-sdk-mongodb
COPY examples/semantic-rerank/extension ./examples/semantic-rerank/extension
RUN <<'EOF' cat > Cargo.toml
[workspace]
resolver = "2"
members = ["extension-sys-mongodb", "extension-sdk-mongodb", "examples/semantic-rerank/extension"]
[workspace.package]
version = "0.1.0"
edition = "2021"
license = "MIT"
EOF
RUN cargo build -p semantic_rerank_extension --release

FROM ${MONGO_IMAGE}
USER root
RUN mkdir -p /etc/mongo/extensions /usr/local/lib/mongo-extensions
COPY --from=builder /build/target/release/libsemantic_rerank_extension.so /usr/local/lib/mongo-extensions/libsemantic_rerank_extension.so
ARG RERANK_MANIFEST=semanticrerank.conf
COPY --chmod=0644 examples/semantic-rerank/${RERANK_MANIFEST} /etc/mongo/extensions/semanticrerank.conf
RUN mkdir -p /data/db /data/configdb \
    && chown -R mongodb /etc/mongo/extensions /usr/local/lib/mongo-extensions /data/db /data/configdb
USER mongodb
EXPOSE 27017
CMD ["mongod", "--bind_ip_all", "--wiredTigerCacheSizeGB", "0.25", "--setParameter", "featureFlagExtensionsAPI=true", "--setParameter", "featureFlagExtensionsApiSignatureValidation=false", "--extensionsConfigPath", "/etc/mongo/extensions", "--loadExtensions", "semanticrerank"]
