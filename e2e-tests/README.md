# Tests and integration harness

The [Rust SDK for MongoDB Extensions](../README.md) uses Docker for workspace tests, real-server checks, aggregation fuzzing and Miri. Run commands from the repository root.

| Extension check | What it verifies | Command |
| --- | --- | --- |
| SDK aggregation stages | Five SDK fixtures cover BSON output, metadata, error handling, cursor batches and explain. | `./e2e-tests/run-e2e.sh` |
| Semantic reranking | A separate Compose stack runs mongod and a real CPU model and checks reranking with manifest and environment-only settings. | `./examples/semantic-rerank/run-e2e.sh` |

For tests with a live OpenSearch backend, see the [OpenSearch demo](../examples/opensearch/README.md). For scoring-service tests, see the [rerank guide](../examples/semantic-rerank/README.md). The [testing guide](../TESTING.md) covers workspace checks and CI.

---

## Prerequisites

- **Docker** with Compose v2 (`docker compose`)
- Network access to pull **`percona/percona-server-mongodb:9.0`** (or your `MONGO_IMAGE` override) and **`rust:bookworm`** (or `RUST_TEST_IMAGE` for Rust-in-Docker commands)

Extensions are **Linux-only** in upstream MongoDB; these scripts default to the Percona Server for MongoDB 9.0 image.

---

## Building

### Extension `cdylib` (workspace crates)

- **E2E image**: [`Dockerfile`](Dockerfile) uses the **repository root** as Docker build context. It builds the source fixture and four variants of `e2e_extension` as separate libraries, then writes their configs under **`/etc/mongo/extensions`**.
  Trigger a build with **`./e2e-tests/run-e2e.sh`** or by running Compose **up --build** (see **Executing**).

### Rust crates without a full Mongo stack

Run `./e2e-tests/run-sdk-tests-docker.sh` to build and test the SDK and its fixtures inside the Rust toolchain container.

### Fuzz binary

The **`mongo_extension_fuzz`** crate is a normal workspace member; **`cargo test`** builds it. The **fuzz driver** against a live server is a **binary**, not libFuzzer—build is implied when you run **`./e2e-tests/run-fuzz-e2e.sh`** after the stack is up.

---

## Executing

### SDK tests (Docker, no host `cargo`)

Runs the SDK, sys, ABI harness and fixture tests with explicit Cargo package selection. The typed, passthrough and window variants build separately to avoid duplicate exported symbols.

```bash
chmod +x e2e-tests/run-sdk-tests-docker.sh
./e2e-tests/run-sdk-tests-docker.sh
```

**All CI checks, sequentially:** `bash ./run-workflows-local.sh`.
See [TESTING.md](../TESTING.md) for individual checks and reports.
See [PERFORMANCE.md](../PERFORMANCE.md) for SDK/ABI microbenchmarks and
deterministic load/stress tests on replica-set and mongos stacks.

Override the toolchain image: **`RUST_TEST_IMAGE=my-registry/rust:nightly ./e2e-tests/run-sdk-tests-docker.sh`**.

### End-to-end: `mongod` + `mongosh` scripts

The standalone server loads `$sdkPerfSource`, `$rustSdkE2e`, `$sdkPass`, `$sdkTyped` and `$sdkReverse`. The [aggregation script](scripts/aggregate_e2e.js) checks the configured manifest value, ordered BSON documents, bounded windows, metadata, errors, explicit `getMore` and `killCursors` commands, and explain output. The SDK targets the MongoDB v9.0.9 ABI. The local test library is unsigned, so the harness also sets **`featureFlagExtensionsApiSignatureValidation=false`**; production deployments should use the server’s expected signing/validation flow.

```bash
chmod +x e2e-tests/run-e2e.sh
./e2e-tests/run-e2e.sh
```

Override MongoDB base image:

```bash
MONGO_IMAGE=percona/percona-server-mongodb:9.0 ./e2e-tests/run-e2e.sh
```

### Experimental router-only distributed lookup

The [router lookup PoC](router-lookup/README.md) uses one mongos, one single-node
CSRS, and two single-node shards. Only mongos loads the test extension. It
investigates post-bind DPL construction of `$lookup` without a client-supplied
namespace or MongoDB server changes. It verifies full documents, candidate
order, scores, missing/repeated IDs, updates, and absence of shard collection
scans. It is separate from the standalone SDK flow.

```bash
bash e2e-tests/run-router-lookup-poc.sh
```

The [OpenSearch mongos integration](../examples/opensearch-mongos/README.md)
adds standard Kafka connectors, real embeddings, range/hashed/compound keys,
cross-shard duplicate IDs, CRUD, and score metadata:

```bash
bash examples/opensearch-mongos/run-demo.sh build
bash examples/opensearch-mongos/run-demo.sh up
bash examples/opensearch-mongos/run-demo.sh test
```

### Random aggregation fuzz (Docker + live `mongod`)

Generates deterministic pipelines from a seed, varies the batch size and compares every BSON document with the expected sequence, including EOF. Each run uses a unique collection. A mismatch, server error, timeout or failed final ping fails the run. Use `SEED` and the reported iteration to reproduce the input.

```bash
chmod +x e2e-tests/run-fuzz-e2e.sh
ITERATIONS=5000 ./e2e-tests/run-fuzz-e2e.sh
```

Optional environment: **`ITERATIONS`**, **`SEED`**, **`PER_ITER_TIMEOUT_MS`**, **`FUZZ_DATABASE`**, **`MONGO_IMAGE`**.

### Miri (undefined behaviour checks on `unsafe`)

Slow; runs **`cargo miri test -p extension-sdk-mongodb --lib`** plus integration tests (**`proptest_byte_buf_roundtrip`** is skipped — fork harness). On PRs and pushes to **`main`**, see [`.github/workflows/miri.yml`](../.github/workflows/miri.yml).

```bash
chmod +x e2e-tests/run-miri-docker.sh
./e2e-tests/run-miri-docker.sh
```

CI reference: [`.github/workflows/miri.yml`](../.github/workflows/miri.yml).

---

## Debugging

### Manual Compose (keep containers up)

```bash
docker compose -f e2e-tests/docker-compose.yml --project-name rust-sdk-mongo-e2e up --build
docker compose -f e2e-tests/docker-compose.yml --project-name rust-sdk-mongo-e2e exec mongo mongosh
```

Inspect logs:

```bash
docker compose -f e2e-tests/docker-compose.yml --project-name rust-sdk-mongo-e2e logs -f mongo
```

### Re-run individual `mongosh` scripts

Scripts live under **`e2e-tests/scripts/`**. With the stack running, exec into the **`mongo`** service and run them by path (e.g. **`mongosh /scripts/aggregate_e2e.js`**) or copy the pipeline into an interactive shell.

### Checks And Sanitizers

See [Testing and CI](../TESTING.md) for whole-workspace
rustfmt, SDK/sys/harness Clippy, unit/property JUnit reports, dependency audit,
a C ABI harness with UBSan, and ASan-instrumented SDK tests and C/Rust callbacks.
These checks do not require MongoDB services and do not replace real-server e2e
tests. Formatting produces logs and diffs only, never JUnit.

### Common issues

- If **`mongod`** rejects **`--loadExtensions`**, **`--extensionsConfigPath`**, or stages are unknown, the server build may omit the Extensions API—use an image/build that matches [MongoDB source](https://github.com/mongodb/mongo) expectations for your branch.
- If a local unsigned `*.so` is rejected for signature validation, use this repository’s scripts as-is for demos/e2e; they explicitly disable signature validation only for local test images.
- **`aggregate: 1`** behaviour for extension-only pipelines can differ by server version; prefer named collections when scripts assume a collection exists.
