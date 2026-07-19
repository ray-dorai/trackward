#!/usr/bin/env bash
# Snapshot helper. Spools any unposted lines from this session's
# transcript, each as a `transcript_*` record.
#
# Idempotent: maintains a per-session cursor at /tmp/trackward-claude-<sid>-cursor
# so each line is spooled exactly once. Safe to call from any hook event;
# wired into UserPromptSubmit, PostToolUse, Stop, and SessionEnd so the
# transcript-only content (assistant text, thinking, system, attachments,
# permission changes, ...) gets captured progressively as the session runs
# rather than only at SessionEnd. That makes a crashed/killed session lose
# only the lines between the last hook fire and the crash, not the whole
# narrative.
#
# Realtime hooks (trackward-pre-tool, trackward-post-tool, trackward-user-
# prompt) capture tool_call/tool_result/user_message live. Transcript
# records use a `transcript_` prefix on `kind` so a dossier reader can
# distinguish "live audit signal" from "complete narrative replay" without
# having to dedupe by content.

set -euo pipefail
source "$(dirname "$0")/trackward-lib.sh"

INPUT=$(cat)
SID=$(echo "$INPUT" | jq -r '.session_id // ""')
T=$(echo "$INPUT" | jq -r '.transcript_path // ""')
[[ -z "$SID" || -z "$T" || ! -f "$T" ]] && exit 0

STATE="/tmp/trackward-claude-${SID}.json"
[[ -f "$STATE" ]] || exit 0
RUN=$(jq -r .run_id "$STATE")

CURSOR_FILE="/tmp/trackward-claude-${SID}-cursor"
LAST=$(cat "$CURSOR_FILE" 2>/dev/null || echo 0)
TOTAL=$(wc -l < "$T")
[[ "$LAST" -ge "$TOTAL" ]] && exit 0

# Walk lines [LAST+1 .. TOTAL]. awk handles empty/malformed lines safely.
awk -v skip="$LAST" 'NR > skip' "$T" | while IFS= read -r line; do
  [[ -z "$line" ]] && continue
  TYPE=$(echo "$line" | jq -r '.type // "unknown"' 2>/dev/null || echo unknown)

  case "$TYPE" in
    assistant)
      # Walk content[] — text/thinking/tool_use each become their own record.
      while IFS= read -r item; do
        [[ -z "$item" ]] && continue
        IT=$(echo "$item" | jq -r '.type // "unknown"')
        trackward_emit "$SID" "$RUN" "transcript_assistant_${IT}" "$item"
      done < <(echo "$line" | jq -c '.message.content[]?' 2>/dev/null)
      ;;

    user|system|attachment|permission-mode|queue-operation|file-history-snapshot|last-prompt|ai-title)
      # Sanitize hyphens in `kind` (record kinds are free-form but we
      # keep them shell-safe for downstream queries).
      trackward_emit "$SID" "$RUN" "transcript_${TYPE//-/_}" "$line"
      ;;

    *)
      trackward_emit "$SID" "$RUN" transcript_unknown "$line"
      ;;
  esac
done

echo "$TOTAL" > "$CURSOR_FILE"
