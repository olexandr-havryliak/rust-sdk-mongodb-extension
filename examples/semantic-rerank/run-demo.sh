#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
mode=${1:-products}
compose=(docker compose -p "semantic-rerank-demo-$$" -f docker-compose.yml)
case "$mode" in
  products) ;;
  search) compose+=(-f search/compose.yml) ;;
  *) echo "Usage: $0 [products|search]" >&2; exit 2 ;;
esac
trap 'if (( $? )); then "${compose[@]}" logs --tail=50; fi; "${compose[@]}" down -v' EXIT
"${compose[@]}" up --build --wait model mongo
if [[ $mode == search ]]; then
  "${compose[@]}" exec -T mongo mongosh --quiet /scripts/init-search.js
  "${compose[@]}" up --build -d mongot
fi
"${compose[@]}" exec -T -e "DEMO_MODE=$mode" mongo mongosh --quiet /scripts/demo.js
