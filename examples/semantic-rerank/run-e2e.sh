#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
compose=(docker compose -p "semantic-rerank-e2e-$$" -f docker-compose.yml)
trap 'if (( $? )); then "${compose[@]}" logs --tail=30 mongo; fi; "${compose[@]}" down -v' EXIT
"${compose[@]}" up --build --wait
"${compose[@]}" exec -T mongo mongosh --quiet /scripts/e2e.js

echo "Checking the environment-only configuration"
compose+=(-f tests/env-only.yml)
"${compose[@]}" up --build -d --wait mongo
"${compose[@]}" exec -T mongo mongosh --quiet /scripts/e2e.js
