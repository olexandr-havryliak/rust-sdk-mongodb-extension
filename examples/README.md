# Example extensions

These Docker demos show how to build aggregation stages with the [Rust SDK for MongoDB Extensions](../README.md). See the [SDK architecture](../ARCHITECTURE.md) for stage types and host lifecycle.

## Run an example

From the repository root, choose either demo:

- **Retrieve candidates with OpenSearch.** Run `./examples/opensearch/run-demo.sh test` to start the local stack and exercise synchronization and vector retrieval. When finished, run `./examples/opensearch/run-demo.sh down` to remove the demo containers and volumes. [OpenSearch guide](opensearch/README.md)
- **Rerank candidates on mongod.** Run `./examples/semantic-rerank/run-demo.sh products` to see how a CPU model reorders products selected by category. The script builds the model image and cleans up the stack on exit. [Semantic rerank guide](semantic-rerank/README.md)

All MongoDB example images default to **`percona/percona-server-mongodb:9.0`**.
Dockerfiles or setup scripts supply extension manifests under
**`/etc/mongo/extensions`**. The selected **`mongod`** or **`mongos`** host enables
**`featureFlagExtensionsAPI=true`**, **`--extensionsConfigPath /etc/mongo/extensions`**,
and **`--loadExtensions ...`**. Unsigned local demo libraries use
**`featureFlagExtensionsApiSignatureValidation=false`**; that is not production
guidance. In router examples, shards and config servers do not load extensions.

Each example owns its Dockerfiles, Compose configuration, scripts, datasets and
instructions. No example reads files from another example. OpenSearch stage and
transport logic lives in the separate
[OpenSearch core crate](../opensearch-extension-core/README.md); the SDK and core
are the only shared application code. Demo mongod caches are limited to 256 MiB.
Refer to each README for its topology-specific startup and cleanup commands.

## Index

| Example | Stage | Host port | README |
|---------|--------|-----------|--------|
| **fibonacci** | `$fibonacci` (source / generator) | **27018** | [fibonacci/README.md](fibonacci/README.md) |
| **semantic-rerank** | `$semanticRerank` with a local CPU model | Compose network only | [semantic-rerank/README.md](semantic-rerank/README.md) |
| **http-fetch** | `$httpFetch` (map + EOF) | **27021** | [http-fetch/README.md](http-fetch/README.md) |
| **data-federation** | `$readLocalJsonl` (JSONL under `allowedRoot`) | **27022** | [data-federation/README.md](data-federation/README.md) |
| **opensearch** | `$vectorSearch` backed by OpenSearch, with MongoDB -> Kafka -> OpenSearch connectors | **27030**, **8083**, **9200**, **5601** | [opensearch/README.md](opensearch/README.md) |
| **opensearch-mongos** | Router-only `$vectorSearch`, full document keys, two shards | **27040**, **8084**, **9201**, **5602** | [opensearch-mongos/README.md](opensearch-mongos/README.md) |
| **aws-opensearch** | Replica-set and router OpenSearch extensions, Floci domain, remote autoembeddings; optional real AWS | **27030** or **27040**, **8083**, **4566**, first domain **9400** | [aws-opensearch/README.md](aws-opensearch/README.md) |

Run the OpenSearch examples sequentially and remove containers/volumes before
switching; they share some host ports.

## Quick try (`mongosh`)

For Fibonacci, HTTP fetch or data federation, run `./examples/<name>/run-demo.sh up` and connect to the corresponding port in the table.

```javascript
// Fibonacci — port 27018
use fibonacci_demo;
db.createCollection("n");
db.n.aggregate([{ $fibonacci: { n: 10 } }]);

// HTTP fetch — port 27021 (empty `n` → EOF fetch path)
use http_fetch_demo;
db.createCollection("n");
db.n.aggregate([{ $httpFetch: { url: "https://example.com/", maxBytes: 65536 } }]);

// Data federation — port 27022 (fixtures → `/federation-data`; `allowedRoot` in extension conf)
use data_federation_demo;
db.createCollection("n");
db.n.aggregate([{ $readLocalJsonl: { path: "sample.ndjson" } }]);

```

## Typical standalone example layout

```text
examples/<name>/
  <crate>/              # cdylib; path dependency on ../../extension-sdk-mongodb
  Dockerfile            # build context = repository root
  docker-compose.yml
  scripts/              # mongosh scripts used by the demo
  run-demo.sh           # run from repository root
  README.md
```

To add a new example: copy this layout, register the crate in the root [`Cargo.toml`](../Cargo.toml) workspace `members`, and keep the README structure aligned with the existing examples.
