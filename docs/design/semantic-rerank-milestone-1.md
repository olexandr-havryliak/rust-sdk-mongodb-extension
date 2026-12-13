# Semantic reranking on mongod — Milestone 1

Build a standalone `$semanticRerank` aggregation stage with the Rust SDK for MongoDB Extensions. The upstream pipeline supplies candidate documents. An operator-configured service scores query and document text in one batch. Sharded execution and global window placement on mongos belong to Milestone 2.

## Stage contract

- Require `query.text`, `path` and a positive integer `numDocsToRerank`. Accept a field path or an ordered list of paths. Resolve dotted paths on the current input document, including projected fields. Reject missing or non-string values and report the offending path.
- Collect the first N inputs or stop on EOF. Never pull row N+1. Bound the total buffered bytes and request size. Return EOF on empty input without contacting the service.
- Preserve each BSON document and its metadata. Sort by descending relevance and preserve input order for ties. Optionally write the score to a new field named by `scoreField`, rejecting collisions. Use a subsequent MongoDB `$limit` for the final result count.
- Configure the endpoint, model and timeout outside the aggregation. Send one query and a list of texts. Match finite scores to input positions and reject incomplete, duplicate or out-of-range indices. Surface transport and service errors.

## Implementation and verification

1. Pin a revision of the English MiniLM cross-encoder in a local CPU inference service. Package weights for offline execution after image preparation. Test the HTTP protocol with small fixtures.
2. Add bounded blocking execution to the SDK. Test input limits, pauses, EOF, reopen, FFI ownership, panic containment and errors before implementing each behavior.
3. Build the extension and cover parsing, field selection, ordering, metadata, score collisions and HTTP failure cases with focused tests.
4. Run the project Docker SDK, regression e2e and Miri suites. Require a Docker e2e test through mongosh, mongod, the Rust shared library and the real model. Exercise nested, multiple and projected fields, including a query whose relevant document starts last.
5. Provide two reproducible demos with approximately 120 support articles and 200 products and 8–10 labeled queries per dataset. Display the same candidates before and after reranking, initial and final ranks, paths, window size and elapsed time. Use a deterministic ordinary pipeline for products. Verify compatibility with one mongot or percona-mongot setup for the full-text support demo.

## Acceptance

A fresh Docker setup can build the images, run the required tests and reproduce both demos. The small real-model e2e asserts document contents and ordering without depending on exact floating-point values. Larger demos report observed relevance changes, including unchanged results and misses outside the candidate window.

## Verified implementation

The [standalone extension and Docker instructions](../../examples/semantic-rerank/README.md) cover this milestone on mongod. The SDK exports bounded transforms through `export_window_stage!` and `WindowSpec`, preserving the existing EOF-based `BlockingStage` trait. Workspace tests, Miri, Clippy, the existing MongoDB regression e2e, service tests, and the new real-model aggregation e2e ran in Docker.

Both demos ran on the synthetic fixtures. In the full-text demo using Community mongot 1.80.0, MiniLM moved the single-collection restore article from fourth to first among 50 candidates. The obsolete-index article moved from tenth to fifteenth. These are observations on the included fixtures. The demos print fresh results for each run.
