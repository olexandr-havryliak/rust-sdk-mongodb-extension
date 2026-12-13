# Rust SDK for MongoDB Extensions

Build aggregation stages in Rust and load them into MongoDB as shared libraries. The SDK handles the C ABI and exposes Rust APIs for parsing stage arguments, producing documents, and processing input from an aggregation pipeline.

## MongoDB server extensions

In 2025 MongoDB made it possible to load extensions into the server: separately
built libraries that plug into MongoDB's query engine. An extension registers
aggregation stages, and those stages go well beyond a single step. A stage can
expand into several stages, including MongoDB's built-in ones; take part in
query optimization; split its work across the servers of a cluster; and report
explain output, metrics, and logs.

MongoDB 8.3 shipped the first version of the server-extension contract, 0.1
([SERVER-117539](https://jira.mongodb.org/browse/SERVER-117539)), with
extensions off by default. MongoDB 9.0 raised it to 1.0
([SERVER-129395](https://jira.mongodb.org/browse/SERVER-129395)) and turned
extensions on by default
([SERVER-108108](https://jira.mongodb.org/browse/SERVER-108108)).

There is no public documentation for extensions yet. The current source of
truth is the server source, including the
[extension overview in the MongoDB repository](https://github.com/mongodb/mongo/blob/master/src/mongo/db/extension/README.md).

## Why Rust

Two goals appear to stand behind the API:

- **Development separate from the server.** An extension can be built, changed,
  and shipped without waiting for a new MongoDB release.
- **Safety by default.** An extension runs inside the database, and the raw C
  contract is unsafe to use directly. The overview names Rust as the language
  for production extensions; Rust rules out many memory errors before the code
  runs.

This repository is an attempt at that Rust layer: the unsafe part sits in one
place, and the extension's own logic stays in safe Rust. Details are in
[ARCHITECTURE.md](ARCHITECTURE.md).

Checking extension signatures is a separate switch,
`featureFlagExtensionsApiSignatureValidation`. In the 9.0 source it is off by
default; in the main development branch, the future 9.1, it is on by default
([SERVER-123691](https://jira.mongodb.org/browse/SERVER-123691)). The
extensions here are unsigned, so the demos turn the check off explicitly and
keep loading once it is on.

## Example extensions

These two Docker demos can be run independently from the repository root.

| What you want to do | How the extension works | Try it |
| --- | --- | --- |
| Retrieve documents by meaning | `$vectorSearch` queries an OpenSearch index populated from MongoDB through Kafka. | `./examples/opensearch/run-demo.sh test` · [OpenSearch guide and cleanup](examples/opensearch/README.md) |
| Reorder existing results by relevance | `$semanticRerank` sends a query and selected text fields from a bounded set of candidates to a scoring service. The product demo takes its candidates from `$match` and `$sort` and runs the model locally on CPU. | `./examples/semantic-rerank/run-demo.sh products` · [Semantic rerank guide](examples/semantic-rerank/README.md) |

The OpenSearch example also has [sharded](examples/opensearch-mongos/README.md) and [AWS](examples/aws-opensearch/README.md) variants. The rerank guide includes a second demo that uses MongoDB Search to supply candidates to the same stage.

## Learning the SDK

- [Fibonacci](examples/fibonacci/README.md) (`$fibonacci`) produces a sequence
  of Fibonacci numbers, one document per number.
- [HTTP fetch](examples/http-fetch/README.md) (`$httpFetch`) downloads a web
  page and returns it as one document.
- [Data federation](examples/data-federation/README.md) (`$readLocalJsonl`)
  reads records from a JSON Lines file in an allowed folder on the server and
  returns them as documents.

## More documentation

| Topic | Where |
|-------|-------|
| How the SDK works | [ARCHITECTURE.md](ARCHITECTURE.md) |
| Demo catalog and Docker setups | [examples/README.md](examples/README.md) |
| How the project is checked | [TESTING.md](TESTING.md) |

## License

Rust crates and other original material in this repository are licensed under the **[MIT License](LICENSE)** (SPDX: `MIT`).

The vendored C header [`include/mongodb_extension_api.h`](include/mongodb_extension_api.h) is **not** under MIT: it remains under the **[Server Side Public License, v1 (SSPL-1.0)](https://www.mongodb.com/licensing/server-side-public-license)** as in the upstream MongoDB source. See **[`NOTICE`](NOTICE)** for attribution and compliance when you ship or link that file.
