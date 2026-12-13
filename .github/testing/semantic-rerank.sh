#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
service_tests_project="semantic-rerank-service-tests-$$"
cleanup() {
  docker compose -p "$service_tests_project" -f examples/semantic-rerank/docker-compose.yml down -v --remove-orphans
}
trap cleanup EXIT
docker compose -p "$service_tests_project" -f examples/semantic-rerank/docker-compose.yml run --build --rm service-tests
bash examples/semantic-rerank/run-e2e.sh
bash examples/semantic-rerank/run-demo.sh products
bash examples/semantic-rerank/run-demo.sh search
