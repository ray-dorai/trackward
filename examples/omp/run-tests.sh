#!/usr/bin/env bash
# Contract harness for the OMP extension. Uses the same sampled lifecycle as
# pi because the compatibility-critical contract is event ordering and shape.

set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
EXT="$HERE/trackward-omp.ts"
[[ -f "$EXT" ]] || { echo "FAIL: OMP extension missing: $EXT"; exit 1; }

export TRACKWARD_EXTENSION="$EXT"
export TRACKWARD_AGENT_NAME=omp
exec "$HERE/../pi/run-tests.sh"
