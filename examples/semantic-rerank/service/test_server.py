import unittest

from server import score_request


class ScoreRequestTests(unittest.TestCase):
    def test_scores_query_document_pairs_in_input_order(self):
        def predict(pairs):
            self.assertEqual(pairs, [("find", "first"), ("find", "second")])
            return [-1.5, 3.0]

        self.assertEqual(
            score_request({"query": "find", "documents": ["first", "second"]}, predict),
            {"results": [{"index": 0, "score": -1.5}, {"index": 1, "score": 3.0}]},
        )

    def test_rejects_non_text_input_before_inference(self):
        with self.assertRaises(ValueError):
            score_request({"query": "find", "documents": [None]}, self.fail)

    def test_rejects_unserved_model(self):
        with self.assertRaisesRegex(ValueError, "model"):
            score_request({"query": "q", "documents": ["d"], "model": "unknown"}, self.fail)
