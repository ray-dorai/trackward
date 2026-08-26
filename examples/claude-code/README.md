# Claude Code → Trackward

Seven bash hooks that wire any Claude Code install into Trackward, producing
a hash-chained, signed audit dossier for every session.

## What gets recorded

Two parallel streams cover the same activity from different angles:

**Live event stream** (fired by hooks at the moment things happen):

- **`SessionStart`** — mints a Trackward run, stashes its id at
  `/tmp/trackward-claude-<session_id>.json`.
- **`UserPromptSubmit`** — user prompt as `user_message` event.
- **`PreToolUse`** — every tool call as `tool_call` with Claude's stable
  `tool_use_id` (or a legacy fallback). Synchronous and blocking by contract: exit
  code 2 would refuse the tool. (Today these always allow.)
- **`PostToolUse`** — paired `tool_result` event plus a first-class
  `tool_invocation` row.
- **`PostToolUseFailure`** — the same paired records for failed tools,
  correlated with Claude's `tool_use_id` and marked `status: "error"`.
- **`Stop`** — terminal assistant message as `model_response`, then
  `task_complete` marker. Fires only when the agent truly stops (no
  more iterations queued), so it's sparse.
- **`SessionEnd`** — final snapshot pass, then an `artifact_file`
  request: the harvester pins the raw transcript as a content-addressed
  `claude-code-transcript` artifact (its sha256 lands in the signed
  hash chain), then a closing `session_end` event referencing it.

**Transcript snapshot stream** (`trackward-snapshot.sh` fired alongside
UserPromptSubmit, PostToolUse, Stop, SessionEnd) — spools every line
of Claude Code's transcript JSONL that hasn't been captured yet, as a
typed `transcript_*` record:

- `transcript_assistant_text`, `transcript_assistant_thinking`,
  `transcript_assistant_tool_use` (one per content block in an
  assistant turn)
- `transcript_user` (user prompts AND tool results, since Claude Code
  stores both under role=user)
- `transcript_system`, `transcript_attachment`,
  `transcript_permission_mode`, `transcript_queue_operation`,
  `transcript_file_history_snapshot`, `transcript_last_prompt`

A per-session cursor at `/tmp/trackward-claude-<sid>-cursor` makes the
snapshot idempotent — every transcript line is posted exactly once.

**Why both streams.** The live events are the realtime audit signal
(every tool call recorded synchronously, before it runs, hash-chained
in order). The transcript stream is the completeness guarantee
(literally every line Claude Code writes to disk lands in the dossier).
They overlap on tool calls; the dossier reader can pick whichever they
need.

## Why hooks (not a passive log scrape)

The hook fires *before* the tool runs and gets the tool input. If
hooks are configured, every tool call goes through them — bypassing
requires editing `settings.json`, which is itself part of the
filesystem the customer audits. That gives the strong guarantee
Trackward's design assumes ("if it didn't go through the recorder, it
didn't happen") rather than the best-effort guarantee of scraping
session logs after the fact.

## Install

1. Start the recorder/harvester: `cargo run --release -- serve` from
   the repo root. For anything you plan to audit later, set
   `TRACKWARD_ENV=production` and a pinned signing key (see the
   top-level README). The hooks themselves only append to the local
   spool (`~/.trackward/spool`) — capture keeps working even while the
   recorder is down; the spool drains when it returns.

2. Copy `settings.json` into `~/.claude/settings.json` (user-scope) or
   `.claude/settings.json` in your repo (project-scope). Replace
   `/PATH/TO/trackward` with the absolute path to your checkout. You
   can merge with an existing `hooks` block — Claude Code runs all
   matching hooks in order.

3. Configure env (in your shell profile or `~/.claude/env`):

   ```sh
   export TRACKWARD_ACTOR=claude-code@your-name
   # Optional. Only if you move the spool from ~/.trackward/spool:
   export TRACKWARD_SPOOL_DIR=...
   ```

4. Start a fresh Claude Code session, do some work, and look in the
   recorder's data dir. Audit the trail offline any time:

   ```sh
   jq -r '.kind' trackward-data/2026-07/2026-07-14.jsonl | sort | uniq -c
   trackward verify trackward-data --key-id <pinned key_id>
   ```

## What this proves to a customer

Every Bash command, every file read, every file edit, every model turn
in a Claude Code session lands in a daily JSONL file, chained to its
predecessor by a hash that includes the actor, pinned by an
Ed25519-signed manifest on every append, and verifiable offline with
`trackward verify` against a pinned key — no callback to your
infrastructure. Drop a few hooks into `settings.json`, get audit-grade
evidence of agent behaviour.

## Limits worth naming

- **Crash window between snapshots.** The snapshot fires on
  UserPromptSubmit / PostToolUse / Stop / SessionEnd. A `kill -9`
  between those events loses transcript lines written in that interval.
  Live tool calls are always safe (PreToolUse/PostToolUse fired
  synchronously into the spool). Ground-truth recovery: the SessionEnd
  `artifact_file` pin — if even that's missed, the operator still has
  the original transcript file on disk and can re-mirror with
  `trackward-snapshot.sh` against the existing run_id.
- **Session-state files in `/tmp`** are not durable across machine
  restarts mid-session. Acceptable for v1; revisit if customers run
  Claude Code in long-lived containers that survive a host reboot.
- **Older releases without `tool_use_id`** fall back to a synthesized
  client-side call id. Current releases preserve Claude's stable id.
- **Hooks run under the user's shell environment.** A hook can only
  fail on a local filesystem error now (there is no network in the
  capture path); Claude Code by default continues past hook failures.
  Set `failOnHookError: true` in `settings.json` if you want hard-stop
  behaviour. Recorder downtime is no longer a gap: the spool buffers
  and drains when the harvester returns; `trackward status` shows
  per-spool liveness and backlog.
