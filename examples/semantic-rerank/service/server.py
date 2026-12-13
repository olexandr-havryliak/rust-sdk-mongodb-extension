"""Local CPU reranking service used by the semantic rerank tests and demos."""

import math

MODEL = "cross-encoder/ms-marco-MiniLM-L6-v2"


def score_request(body, predict):
    if not isinstance(body, dict) or not isinstance(body.get("query"), str):
        raise ValueError("query must be a string")
    if body.get("model", MODEL) != MODEL:
        raise ValueError("unsupported model")
    documents = body.get("documents")
    if not isinstance(documents, list) or not documents:
        raise ValueError("documents must be a non-empty array")
    if not all(isinstance(document, str) for document in documents):
        raise ValueError("each document must be a string")
    scores = predict([(body["query"], document) for document in documents])
    if len(scores) != len(documents) or not all(math.isfinite(score) for score in scores):
        raise RuntimeError("model returned invalid scores")
    return {"results": [
        {"index": index, "score": float(score)} for index, score in enumerate(scores)
    ]}


def create_app():
    import numpy as np
    import onnxruntime as ort
    from flask import Flask, jsonify, request
    from tokenizers import Tokenizer

    tokenizer = Tokenizer.from_file("/model/tokenizer.json")
    tokenizer.enable_truncation(max_length=512)
    tokenizer.enable_padding()
    session = ort.InferenceSession("/model/model.onnx", providers=["CPUExecutionProvider"])

    def predict(pairs):
        scores = []
        for start in range(0, len(pairs), 8):
            encoded = tokenizer.encode_batch(pairs[start:start + 8])
            inputs = {
                "input_ids": np.asarray([item.ids for item in encoded], dtype=np.int64),
                "attention_mask": np.asarray([item.attention_mask for item in encoded], dtype=np.int64),
                "token_type_ids": np.asarray([item.type_ids for item in encoded], dtype=np.int64),
            }
            logits, = session.run(None, {i.name: inputs[i.name] for i in session.get_inputs()})
            scores.extend(logits.reshape(-1).tolist())
        return scores

    app = Flask(__name__)
    app.config["MAX_CONTENT_LENGTH"] = 8 * 1024 * 1024

    @app.post("/rerank")
    def rerank():
        try:
            return jsonify(score_request(request.get_json(), predict))
        except ValueError as error:
            return jsonify(error=str(error)), 400

    return app
