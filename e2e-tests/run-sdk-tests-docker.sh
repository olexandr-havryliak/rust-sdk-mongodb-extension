#!/usr/bin/env bash
# Run Rust crate tests inside Docker (no local `cargo` / rustup required).
# From repo root: ./e2e-tests/run-sdk-tests-docker.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

IMAGE="${RUST_TEST_IMAGE:-rust:bookworm}"

echo "==> Running SDK Rust tests in ${IMAGE} (mounted ${ROOT})..."
docker run --rm --cpus 2 \
  -e CARGO_BUILD_JOBS=2 \
  -v "${ROOT}:/build" \
  -w /build \
  "${IMAGE}" \
  bash -c 'set -euo pipefail
    cargo test --locked --tests -p extension-sdk-mongodb -p extension-sys-mongodb \
      -p sdk_abi_harness -p e2e_extension -p mongo_extension_fuzz \
      -p sdk_performance_fixture -p router_lookup_extension
    for stage in typed passthrough window; do
      cargo test --locked --lib -p e2e_extension --features "$stage"
    done
  '

echo "==> SDK Rust tests passed (Docker)."
echo "    Optional Miri (slow): ./e2e-tests/run-miri-docker.sh"
