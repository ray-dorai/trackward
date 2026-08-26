#!/usr/bin/env bash
# PostToolUseFailure: record a failed tool result and its invocation.

set -euo pipefail
source "$(dirname "$0")/trackward-lib.sh"

INPUT=$(cat)
SESSION_ID=$(echo "$INPUT" | jq -r '.session_id // "unknown"')
TOOL_NAME=$(echo "$INPUT" | jq -r '.tool_name // "unknown"')
TOOL_INPUT=$(echo "$INPUT" | jq -c '.tool_input // {}')
ERROR=$(echo "$INPUT" | jq -c '.error // .tool_response // "unknown failure"')
CALL_ID=$(echo "$INPUT" | jq -r '.tool_use_id // empty')
[[ -n "$CALL_ID" ]] || CALL_ID="cc-fallback-$(date +%s%N)-$$"

STATE="/tmp/trackward-claude-${SESSION_ID}.json"
[[ -f "$STATE" ]] || exit 0
RUN=$(jq -r .run_id "$STATE")

trackward_emit "$SESSION_ID" "$RUN" tool_result "$(jq -n \
  --arg cid "$CALL_ID" --arg tool "$TOOL_NAME" --argjson error "$ERROR" \
  '{call_id:$cid,tool:$tool,output:{error:$error},is_error:true}')"
trackward_emit "$SESSION_ID" "$RUN" tool_invocation "$(jq -n \
  --arg cid "$CALL_ID" --arg tool "$TOOL_NAME" --argjson input "$TOOL_INPUT" \
  --argjson error "$ERROR" \
  '{call_id:$cid,tool:$tool,input:$input,output:{error:$error},status:"error"}')"

# Remove the matching pending entry when one exists.
PENDING="/tmp/trackward-claude-${SESSION_ID}-pending.jsonl"
if [[ -f "$PENDING" ]]; then
  grep -vF "\"call_id\":\"$CALL_ID\"" "$PENDING" > "$PENDING.tmp" || true
  mv "$PENDING.tmp" "$PENDING"
fi
