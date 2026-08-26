#!/usr/bin/env bash
# Sample compatibility-critical contracts from current releases, then run
# every adapter end to end. This makes no authenticated model calls.

set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MODE="${1:---installed}"
case "$MODE" in
  --installed|--latest) ;;
  *) echo "usage: tools/compat.sh [--installed|--latest]"; exit 2 ;;
esac

LATEST_CODEX=$(npm view @openai/codex version)
LATEST_CLAUDE=$(npm view @anthropic-ai/claude-code version)
LATEST_PI=$(npm view @earendil-works/pi-coding-agent version)
LATEST_OMP=$(npm view @oh-my-pi/pi-coding-agent version)
printf 'registry: codex=%s claude-code=%s pi=%s omp=%s\n' \
  "$LATEST_CODEX" "$LATEST_CLAUDE" "$LATEST_PI" "$LATEST_OMP"
if [[ "$MODE" == --latest ]]; then
  [[ $(jq -r '.codex' "$ROOT/tools/compat-versions.json") == "$LATEST_CODEX" ]] || { echo "update verified codex version"; exit 1; }
  [[ $(jq -r '."claude-code"' "$ROOT/tools/compat-versions.json") == "$LATEST_CLAUDE" ]] || { echo "update verified claude-code version"; exit 1; }
  [[ $(jq -r '.pi' "$ROOT/tools/compat-versions.json") == "$LATEST_PI" ]] || { echo "update verified pi version"; exit 1; }
  [[ $(jq -r '.omp' "$ROOT/tools/compat-versions.json") == "$LATEST_OMP" ]] || { echo "update verified omp version"; exit 1; }
fi

# Ask installed CLIs to parse/load the real configuration and extension files
# without starting a model-backed session.
LOAD_TMP=$(mktemp -d /tmp/trackward-loaders.XXXXXX)
trap 'rm -rf "$LOAD_TMP"' EXIT
command -v codex >/dev/null && codex --strict-config -c 'notify=["true"]' --version >/dev/null
command -v claude >/dev/null && claude --settings "$ROOT/examples/claude-code/settings.json" --version >/dev/null
command -v pi >/dev/null && TRACKWARD_SPOOL_DIR="$LOAD_TMP/spool" \
  pi --no-extensions -e "$ROOT/examples/pi/trackward-pi.ts" --list-models nomatch >/dev/null
command -v omp >/dev/null && TRACKWARD_SPOOL_DIR="$LOAD_TMP/spool" \
  omp models --json --no-extensions -e "$ROOT/examples/omp/trackward-omp.ts" >/dev/null
echo "installed CLI config/extension loaders: ok"

if [[ "$MODE" == --latest ]]; then
  TMP=$(mktemp -d /tmp/trackward-compat.XXXXXX)
  trap 'rm -rf "$TMP" "$LOAD_TMP"' EXIT
  cd "$TMP"
  npm pack --silent "@earendil-works/pi-coding-agent@$LATEST_PI" >/dev/null
  npm pack --silent "@oh-my-pi/pi-coding-agent@$LATEST_OMP" >/dev/null
  mkdir pi omp
  tar -xzf earendil-works-pi-coding-agent-*.tgz -C pi
  tar -xzf oh-my-pi-pi-coding-agent-*.tgz -C omp
  PI_TYPES=pi/package/dist/core/extensions/types.d.ts
  OMP_TYPES=omp/package/dist/types/extensibility/extensions/types.d.ts
  for contract in session_start input tool_call tool_result message_end session_shutdown toolCallId; do
    rg -q "$contract" "$PI_TYPES" || { echo "pi $LATEST_PI missing contract: $contract"; exit 1; }
    rg -q "$contract" "$OMP_TYPES" || { echo "omp $LATEST_OMP missing contract: $contract"; exit 1; }
  done
  rg -q sessionManager "$PI_TYPES" || { echo "pi context lost sessionManager"; exit 1; }
  rg -q sessionManager "$OMP_TYPES" || { echo "omp context lost sessionManager"; exit 1; }
  printf 'sampled release type contracts: pi=%s omp=%s\n' "$LATEST_PI" "$LATEST_OMP"
  npm install --silent --prefix "$TMP/claude" "@anthropic-ai/claude-code@$LATEST_CLAUDE"
  "$TMP/claude/node_modules/.bin/claude" \
    --settings "$ROOT/examples/claude-code/settings.json" --version >/dev/null
  printf 'latest Claude settings parser: %s ok\n' "$LATEST_CLAUDE"
fi

cd "$ROOT"
cargo build --quiet
EMBED_HOME="$LOAD_TMP/embedded-home"
TRACKWARD_HOME="$EMBED_HOME" target/debug/trackward init >/dev/null
claude --settings "$EMBED_HOME/integrations/claude-code/settings.json" --version >/dev/null
codex --strict-config -c "notify=[\"bash\",\"$EMBED_HOME/integrations/codex/trackward-codex-notify.sh\"]" --version >/dev/null
TRACKWARD_SPOOL_DIR="$LOAD_TMP/spool" pi --no-extensions \
  -e "$EMBED_HOME/integrations/pi/trackward-pi.ts" --list-models nomatch >/dev/null
TRACKWARD_SPOOL_DIR="$LOAD_TMP/spool" omp models --json --no-extensions \
  -e "$EMBED_HOME/integrations/omp/trackward-omp.ts" >/dev/null
echo "embedded CLI integration loaders: ok"
examples/codex/run-tests.sh
examples/claude-code/run-tests.sh
examples/pi/run-tests.sh
examples/omp/run-tests.sh
cargo test --all-targets
echo "PASS: compatibility gate ($MODE)"
