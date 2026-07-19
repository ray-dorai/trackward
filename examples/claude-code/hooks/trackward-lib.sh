# Sourced by every trackward hook. The capture path's only duty is a
# local, locked, append — it cannot hang on a daemon and cannot be
# refused. The harvester (`trackward serve` / `trackward harvest`)
# chains, signs, and ships on its own clock.

SPOOL_DIR="${TRACKWARD_SPOOL_DIR:-$HOME/.trackward/spool}"
ACTOR="${TRACKWARD_ACTOR:-claude-code@$(whoami)}"

trackward_now() {
  local ts
  ts=$(date -u +%Y-%m-%dT%H:%M:%S.%N)
  printf '%sZ' "${ts:0:26}"
}

# trackward_emit <session_id> <run_id> <kind> <body_json>
# One flock-guarded append to this session's spool file. flock keeps
# concurrently-firing hooks (PostToolUse + snapshot) from interleaving
# partial lines.
trackward_emit() {
  local sid="$1" run="$2" kind="$3" body="$4" line
  mkdir -p "$SPOOL_DIR"
  chmod 700 "$SPOOL_DIR" 2>/dev/null || true
  line=$(jq -cn --arg ts "$(trackward_now)" --arg actor "$ACTOR" --arg run "$run" \
    --arg kind "$kind" --argjson body "$body" \
    '{ts: $ts, actor: $actor, run: $run, kind: $kind, body: $body}')
  local f="$SPOOL_DIR/claude-code-${sid}.jsonl"
  exec 9>>"$f"
  flock 9
  printf '%s\n' "$line" >&9
  exec 9>&-
  chmod 600 "$f" 2>/dev/null || true
}
