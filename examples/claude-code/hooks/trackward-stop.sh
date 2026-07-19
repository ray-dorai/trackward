#!/usr/bin/env bash
# Stop hook: turn boundary. Spool the assistant's final message as a
# `model_response` record (extracted from the transcript file) and a
# `task_complete` marker.

set -euo pipefail
source "$(dirname "$0")/trackward-lib.sh"

INPUT=$(cat)
SESSION_ID=$(echo "$INPUT" | jq -r '.session_id // "unknown"')
TRANSCRIPT=$(echo "$INPUT" | jq -r '.transcript_path // ""')

STATE="/tmp/trackward-claude-${SESSION_ID}.json"
[[ -f "$STATE" ]] || exit 0
RUN=$(jq -r .run_id "$STATE")

# Pull the last assistant message from the transcript JSONL, if available.
LAST_ASSISTANT=""
if [[ -n "$TRANSCRIPT" && -f "$TRANSCRIPT" ]]; then
  LAST_ASSISTANT=$(tac "$TRANSCRIPT" | jq -c 'select(.message.role == "assistant") | .message' 2>/dev/null | head -1 || true)
fi

if [[ -n "$LAST_ASSISTANT" ]]; then
  trackward_emit "$SESSION_ID" "$RUN" model_response "$LAST_ASSISTANT"
fi

trackward_emit "$SESSION_ID" "$RUN" task_complete '{}'
