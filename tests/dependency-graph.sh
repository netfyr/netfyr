#!/bin/bash
# tags: meta dependency-graph
set -eu

command -v python3 >/dev/null || { echo "FAIL: python3 not available" >&2; exit 1; }
cd "$(dirname "$0")/../scripts/dependency_graph"
python3 -B -m unittest test_bot test_render
