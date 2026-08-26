#!/usr/bin/env bash
# Codex CLI → Trackward. Wire into ~/.codex/config.toml:
#
#   notify = ["bash", "/PATH/TO/trackward/examples/codex/trackward-codex-notify.sh"]
#
# Codex invokes this with one JSON payload as the last argument on
# events like agent-turn-complete. Capture is a **local spool append**
# (cannot hang, cannot be refused); the harvester (`trackward serve` /
# `trackward harvest`) chains, signs, and ships on its own clock.
#
# Two streams land in the trail:
#
# 1. The notify event itself (`agent_turn_complete`) — recorded verbatim.
# 2. A progressive mirror of Codex's rollout files (the ground-truth
#    session JSONL under ~/.codex/sessions) as `transcript_codex`
#    records. A per-file cursor makes the mirror idempotent.
#
# Env:
#   TRACKWARD_SPOOL_DIR           default ~/.trackward/spool
#   TRACKWARD_ACTOR               default codex@$(whoami)
#   TRACKWARD_CODEX_SESSIONS_DIR  default ~/.codex/sessions

set -euo pipefail

SPOOL_DIR="${TRACKWARD_SPOOL_DIR:-$HOME/.trackward/spool}"
ACTOR="${TRACKWARD_ACTOR:-codex@$(whoami)}"
SESSIONS="${TRACKWARD_CODEX_SESSIONS_DIR:-$HOME/.codex/sessions}"

PAYLOAD="${!#:-}"
[[ -n "$PAYLOAD" ]] || exit 0
echo "$PAYLOAD" | jq -e . >/dev/null 2>&1 || exit 0

now_ts() {
  local ts
  ts=$(date -u +%Y-%m-%dT%H:%M:%S.%N)
  printf '%sZ' "${ts:0:26}"
}

# Session identity: Codex payloads carry thread/turn ids in kebab-case;
# field names have shifted across versions, so try the known spellings.
SID=$(echo "$PAYLOAD" | jq -r '."thread-id" // .thread_id // ."turn-id" // .turn_id // "unknown"')
SPOOL="$SPOOL_DIR/codex-${SID}.jsonl"

emit() {  # emit <kind> <body_json>
  mkdir -p "$SPOOL_DIR"
  chmod 700 "$SPOOL_DIR" 2>/dev/null || true
  local line
  line=$(jq -cn --arg ts "$(now_ts)" --arg actor "$ACTOR" --arg run "$RUN" \
    --arg kind "$1" --argjson body "$2" \
    '{ts: $ts, actor: $actor, run: $run, kind: $kind, body: $body}')
  exec 9>>"$SPOOL"
  flock 9
  printf '%s\n' "$line" >&9
  exec 9>&-
  chmod 600 "$SPOOL" 2>/dev/null || true
}

# Mint (or reuse) a run for this Codex thread.
STATE="/tmp/trackward-codex-${SID}.json"
if [[ -f "$STATE" ]]; then
  RUN=$(jq -r .run_id "$STATE")
else
  RUN=$(uuidgen 2>/dev/null || echo "codex-${SID}-$(date +%s%N)")
  jq -n --arg run "$RUN" --arg sid "$SID" \
    '{run_id: $run, codex_thread_id: $sid}' > "$STATE"
  emit run_started "$(jq -n --arg sid "$SID" \
    '{agent: "codex", metadata: {codex_thread_id: $sid}}')"
fi

# Stream 1: the notify event, verbatim.
KIND=$(echo "$PAYLOAD" | jq -r '.type // "codex_notify"' | tr '-' '_')
emit "$KIND" "$PAYLOAD"

# Stream 2: correlate by the session_meta id written as the rollout's first
# record. Fall back to mtime only for older rollouts without session metadata.
ROLLOUT=""
while IFS= read -r candidate; do
  META_ID=$(head -1 "$candidate" 2>/dev/null \
    | jq -r 'select(.type == "session_meta") | .payload.id // empty' 2>/dev/null || true)
  if [[ "$META_ID" == "$SID" ]]; then
    ROLLOUT="$candidate"
    break
  fi
done < <(find "$SESSIONS" -name 'rollout-*.jsonl' -type f -printf '%T@ %p\n' 2>/dev/null \
  | sort -rn | cut -d' ' -f2-)
if [[ -z "$ROLLOUT" ]]; then
  ROLLOUT=$(find "$SESSIONS" -name 'rollout-*.jsonl' -type f -printf '%T@ %p\n' 2>/dev/null \
    | sort -rn | head -1 | cut -d' ' -f2-)
fi
[[ -n "$ROLLOUT" && -f "$ROLLOUT" ]] || exit 0

CURSOR="/tmp/trackward-codex-${SID}-cursor-$(echo -n "$ROLLOUT" | sha256sum | cut -c1-16)"
POSTED=0
[[ -f "$CURSOR" ]] && POSTED=$(cat "$CURSOR")

LINENO_NOW=0
while IFS= read -r line; do
  LINENO_NOW=$((LINENO_NOW + 1))
  (( LINENO_NOW <= POSTED )) && continue
  [[ -z "${line// /}" ]] && continue
  # Malformed lines still get mirrored (as raw) — completeness beats tidiness.
  BODY=$(echo "$line" | jq -c '{line: .}' 2>/dev/null \
    || jq -n --arg raw "$line" '{raw: $raw}')
  emit transcript_codex "$(jq -n --argjson body "$BODY" \
    --arg f "$(basename "$ROLLOUT")" --argjson n "$LINENO_NOW" \
    '$body + {rollout_file: $f, rollout_line: $n}')"
  echo "$LINENO_NOW" > "$CURSOR"
done < "$ROLLOUT"
