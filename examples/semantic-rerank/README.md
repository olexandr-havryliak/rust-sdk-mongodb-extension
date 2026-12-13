# Semantic reranking on mongod

This example for the Rust SDK for MongoDB Extensions reorders an upstream MongoDB result set with an external HTTP scoring service. The default database image is `percona/percona-server-mongodb:9.0`. The included Docker setup runs an English MiniLM cross-encoder on CPU. Weights are downloaded during the first image build. The examples use isolated Compose projects and publish no host ports.

## Start with ordinary aggregation

From the repository root, run `./examples/semantic-rerank/run-demo.sh products`. The pipeline filters products by category (and, in the filtered runs, by a `price: { $lte: 100 }` ceiling), sorts them by ID, then scores their text against the query. Only mongod and the model service run. Compare the printed top five before and after reranking to see how field selection and pre-filtering by price affect relevance and the rerank window.

The optional `search` demo starts mongot to supply candidates through MongoDB Search. Both demos run the rerank extension on mongod.

## Run the checks and demos

From the repository root:

| Command | Result |
| --- | --- |
| `docker compose -f examples/semantic-rerank/docker-compose.yml run --build --rm service-tests` | Run service unit tests and a real-model loopback HTTP test in Docker with external networking disabled. |
| `./e2e-tests/run-sdk-tests-docker.sh` | Run workspace Rust tests, including the bounded window executor and extension HTTP adapter. |
| `./examples/semantic-rerank/run-e2e.sh` | Load the extension in MongoDB 9 and run mongosh assertions against the real CPU model. |
| `./examples/semantic-rerank/run-demo.sh products` | Compare title-only scoring, title+description scoring, and price-filtered reranking on a 200-product fixture. |
| `./examples/semantic-rerank/run-demo.sh search` | Retrieve up to 50 candidates from a 120-article fixture with MongoDB Search and rerank them. |

The demos print the original and final top five, the labeled target's rank, the paths used, window size and elapsed aggregation time. Each dataset has eight labeled English queries. The product demo also contrasts an undersized unfiltered window against a `price: { $lte: 100 }` pre-filtered subset that narrows the candidates into the same window. Both demos use synthetic fixtures generated deterministically by [demo.js](scripts/demo.js).

## Stage contract

```javascript
db.products.aggregate([
  { $match: { category: "jacket", price: { $lte: 100 } } },
  { $sort: { _id: 1 } },
  { $semanticRerank: {
    query: { text: "a waterproof shell for a warm summer hike" },
    path: ["title", "details.description"],
    numDocsToRerank: 25,
    scoreField: "relevance"
  } },
  { $limit: 5 }
])
```

The stage takes the first 1–1000 candidates in incoming order. A shorter stream ends the window at EOF. A zero-row input makes zero HTTP calls. Each path resolves against the current document and must end in a BSON string. Text from multiple fields is joined with newlines in the specified order. An optional `scoreField` must name a new top-level field. Ties retain upstream order. The SDK carries metadata alongside the original BSON during reordering.

The window accepts up to 16 MiB of document and metadata bytes. A serialized JSON request may occupy up to 8 MiB. The extension rejects malformed or incomplete responses. A service failure or timeout fails the aggregation.

## Extension configuration

Set `extensionOptions` in the manifest loaded by mongod. The demo installs [semanticrerank.conf](semanticrerank.conf) at `/etc/mongo/extensions/semanticrerank.conf`.

```yaml
sharedLibraryPath: /usr/local/lib/mongo-extensions/libsemantic_rerank_extension.so
extensionOptions:
  endpoint: http://model:8080/rerank
  model: cross-encoder/ms-marco-MiniLM-L6-v2
  timeoutMs: 10000
  # apiKeyFile: /run/secrets/rerank-api-key
```

Each file setting takes precedence over its environment fallback. Omitting the entire options section enables environment-only configuration. MongoDB validates the settings when it initializes the extension. Restart mongod to apply changes, including token rotation.

| File setting | Environment fallback | Meaning |
| --- | --- | --- |
| `endpoint` | `RERANK_ENDPOINT` | Required HTTP(S) scoring endpoint. |
| `model` | `RERANK_MODEL` | Optional model identifier. When omitted the service selects its default. |
| `timeoutMs` | `RERANK_TIMEOUT_MS` | Positive timeout in milliseconds. Defaults to 10000. |
| `apiKeyFile` | `RERANK_API_KEY` | Optional file readable by mongod containing the bearer token. The environment fallback contains the token itself. |

The service accepts `query`, `documents`, and an optional `model`. It returns `results` with one finite `score` and zero-based input `index` per candidate. A local unsigned development library is loaded with signature validation disabled. The search demo uses demo-only credentials on the isolated Compose network.
