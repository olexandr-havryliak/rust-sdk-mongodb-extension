"""Run inside the built service image with its real CPU model."""

import json
import subprocess
import sys
import time
import unittest
import urllib.error
import urllib.request


class RealModelHttpTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.url = "http://127.0.0.1:8080/rerank"
        process = subprocess.Popen([
            sys.executable, "-m", "gunicorn", "--bind=127.0.0.1:8080", "server:create_app()"
        ], cwd="/service")
        cls.addClassCleanup(process.wait, timeout=15)
        cls.addClassCleanup(process.terminate)
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline and process.poll() is None:
            try:
                urllib.request.urlopen(cls.url, timeout=1).close()
            except urllib.error.HTTPError as error:
                if error.code == 405:
                    return
                raise
            except (urllib.error.URLError, TimeoutError):
                time.sleep(0.1)
        raise RuntimeError("reranker did not start")

    def test_answer_outranks_unrelated_document(self):
        body = {
            "query": "What is the capital city of France?",
            "documents": ["Carrots grow underground.", "Paris is the capital of France."],
        }
        request = urllib.request.Request(self.url, data=json.dumps(body).encode(),
                                         headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(request, timeout=30) as response:
            results = json.load(response)["results"]
        self.assertEqual([row["index"] for row in results], [0, 1])
        self.assertGreater(results[1]["score"], results[0]["score"])


if __name__ == "__main__":
    unittest.main()
