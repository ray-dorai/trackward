#!/usr/bin/env bash
# UserPromptSubmit hook: spool the user's prompt as a `user_message`
# record under this session's run. Non-blocking; exit 0 always.

set -euo pipefail
source "$(dirname "$0")/trackward-lib.sh"

INPUT=$(cat)
SESSION_ID=$(echo "$INPUT" | jq -r '.session_id // "unknown"')
PROMPT=$(echo "$INPUT" | jq -r '.prompt // ""')

STATE="/tmp/trackward-claude-${SESSION_ID}.json"
[[ -f "$STATE" ]] || exit 0   # SessionStart hasn't run yet — skip.
RUN=$(jq -r .run_id "$STATE")

trackward_emit "$SESSION_ID" "$RUN" user_message \
  "$(jq -n --arg p "$PROMPT" '{prompt: $p}')"
