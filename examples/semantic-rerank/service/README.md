# Local CPU reranker

The CPU service used by the [semantic rerank demo](../README.md) accepts a JSON object containing `query` and an array of `documents` at `POST /rerank`. It returns a `results` array with one input index and raw relevance score per document. Higher scores indicate greater relevance to the query. The service image fixes the model at build time and loads it once per worker.

Run from this directory:

```bash
docker compose -f ../docker-compose.yml run --build --rm service-tests
```

The first build downloads the [MiniLM cross-encoder](https://huggingface.co/cross-encoder/ms-marco-MiniLM-L6-v2) and tokenizer. The HTTP test starts a worker on loopback and verifies that a relevant passage receives a higher score than an unrelated one. It exercises the inference service independently of MongoDB.
