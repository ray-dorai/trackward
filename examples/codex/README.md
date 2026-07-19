# Codex CLI → Trackward

One notify hook that wires OpenAI's Codex CLI into Trackward, mirroring
every agent turn and every rollout line into the hash-chained,
signed daily trail.

## What gets recorded

Two parallel streams, same model as the Claude Code integration:

- **`agent_turn_complete`** — Codex's notify payload, recorded verbatim
  at the moment each turn finishes (thread id, input messages, last
  assistant message).
- **`transcript_codex`** — a progressive mirror of Codex's rollout file
  (the ground-truth session JSONL under `~/.codex/sessions/`), one
  event per line, tagged with `rollout_file` + `rollout_line`. A
  per-file cursor makes the mirror idempotent: every line posts exactly
  once, and lines written between turns are picked up on the next turn.

A `/tmp/trackward-codex-<thread>.json` state file maps the Codex thread
to a single Trackward run across turns.

## Install

1. Start the recorder (see the top-level README).
2. Merge [`config-snippet.toml`](config-snippet.toml) into
   `~/.codex/config.toml`, fixing the path.
3. Same env as the other capture layers: `TRACKWARD_SPOOL_DIR`
   (default `~/.trackward/spool`) and `TRACKWARD_ACTOR`.
   `TRACKWARD_CODEX_SESSIONS_DIR` overrides the rollout location
   (default `~/.codex/sessions`). The hook only appends to the local
   spool — capture works even while the recorder is down.

For belt-and-braces capture, run the model proxy too
(`tools/trackward-model-proxy/` with
`OPENAI_API_BASE=http://localhost:8088/v1`) — Tier 1 sees every
prompt/response at the API boundary even if notify is misconfigured.

## Limits worth naming

- **Notify fires at turn end**, not before tool calls — Codex has no
  PreToolUse equivalent, so unlike the Claude Code hooks there is no
  synchronous "recorded before it runs" guarantee. The rollout mirror
  still captures every action, but after the fact. Pair with the model
  proxy if you need intent captured pre-execution.
- **Payload field names have shifted across Codex versions**; the hook
  tries the known spellings (`thread-id`, `turn-id`, snake_case
  variants) and falls back to `unknown` rather than dropping the event.
- **Rollout selection is newest-file-by-mtime**, since the payload
  doesn't name the file. Concurrent Codex threads on one machine can
  interleave; the `rollout_file` tag on every event keeps them
  separable after the fact.

## Tests

```sh
examples/codex/run-tests.sh   # needs a built binary: cargo build
```

Spins up a throwaway recorder, fakes a Codex session, and asserts on
run minting, verbatim payload capture, cursor idempotency, and that the
resulting trail passes `trackward verify`.
