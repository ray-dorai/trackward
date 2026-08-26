# trackward — agent notes

One goal: **audit-ready agent trail logging**. Every prompt, tool call,
and result lands in a hash-chained, Ed25519-signed local file trail
that an auditor verifies offline.

## Shape

Single Rust binary (`cargo build`). Capture layers append raw lines to
per-session spool files (`$TRACKWARD_SPOOL_DIR`, default
`~/.trackward/spool`); the binary harvests, chains, signs, and ships.
The recorder is a witness, not a correspondent — never put a network
call (or anything that can hang) in an agent's capture path.

- `trackward serve` — harvest loop (spool → chain, default 1s cadence)
  + heartbeat loop + ship loop (when a sink is configured) + HTTP
  ingress on `:3000` for remote producers (`POST /runs`,
  `/runs/{id}/events`, `/tool-invocations`, `/artifacts`; optional
  bearer via `TRACKWARD_AUTH_TOKEN`).
- `trackward harvest` — one-shot spool drain (used by the example
  test harnesses).
- `trackward ship` — one-shot ship to the configured sink (S3 via
  `TRACKWARD_SHIP_S3_BUCKET`, or `TRACKWARD_SHIP_DIR`).
- `trackward verify [PATH] [--key-id H]… [--anchors DIR] [--max-gap S]`
  — offline audit: line hashes, cross-day chain, signed manifests,
  artifact blobs, keyring pinning (`--key-id` repeatable),
  anchor prefix checks, recording-silence findings.
- `trackward export <run-id> [-o FILE]` — self-contained per-run
  dossier (records + artifact bytes + signed manifests), self-verified
  on write via `export::verify_export`.
- `trackward status` — pre-flight: capture liveness per spool, drain
  backlog, disk free, verify state, key/ship config.
- `trackward init` / `run <claude|codex|pi|omp>` — create the stable private
  `~/.trackward` layout and launch one agent with its embedded capture adapter;
  `run` starts a temporary loopback recorder when the user service is absent.
- `trackward on` / `off` / `doctor` / `integrations` — manage and inspect the
  persistent user recorder and materialized agent adapters. Control transitions
  are signed lifecycle records; requests return only after their unique ID is
  covered by a verified chain and manifest.
- `trackward keygen` — production signing key + key_id.

Recorder invariants: appends fsync before acknowledging; the day
manifest may pin any *prefix* of the chain (crash lag is not tamper —
truncation still is); a flock on `<data_dir>/.lock` enforces a single
writer; created dirs are 0700; harvesting is at-least-once (duplicates
over loss); `ts` is the recorder's clock (chain order, day placement),
`ts_source` the capture layer's claim; a backwards clock step is
recorded as a `clock_step` event; under `TRACKWARD_MIN_FREE_MB` of
free disk, artifacts are shed while events keep flowing.
Recorder processes append `recorder_started` after taking the writer lock and
`recorder_stopping` on graceful SIGINT/SIGTERM. Never claim
`recorder_stopped` from the dying process: an unclean death is evidenced by the
missing stopping event plus the heartbeat gap.

Output: `TRACKWARD_DATA_DIR/YYYY-MM/YYYY-MM-DD.jsonl` (one record per
line), `YYYY-MM-DD.manifest.json` (signed chain head, rewritten every
append), `YYYY-MM/artifacts/<sha256>` (blobs).

## The audit model — treat as a compatibility surface

- `hash = SHA256(canonical_json(record minus "hash"))`; `prev` links
  lines, and each day's first record links to the previous day's head.
- Canonical JSON = serde_json default serialization (keys sort because
  the default `Map` is a `BTreeMap`). **Never enable serde_json's
  `preserve_order` feature** — it silently orphans every existing file.
- Changing record key names, the hashing scheme, or the manifest layout
  is a format migration that orphans existing trails, not a refactor.
- `tests/audit.rs` locks in the local detection properties (edit,
  truncation, day deletion, key substitution) and `tests/ship.rs` the
  anchored ones (self-consistent rewrite by a key holder). A change
  that makes one of those pass trivially or not at all is wrong.

## Layout

- `src/recorder.rs` — append + chain tip + signed manifests (the core)
- `src/harvest.rs` — spool tailing, cursors, artifact-by-reference
- `src/signing.rs` — Ed25519; `TRACKWARD_ENV=production` requires
  `TRACKWARD_SIGNING_KEY_HEX` or `_FILE`, dev generates ephemeral
- `src/ship.rs` — off-host anchoring (S3 / dir sinks); manifest
  snapshots ship as immutable objects, one per signed state
- `src/verify.rs` — offline verification incl. anchor prefix checks
- `src/server.rs` — axum routes
- `tools/trackward-model-proxy/` — Python model-API proxy (Tier 1 capture)
- `examples/claude-code/` — hooks for Claude Code (Tier 2 capture)
- `examples/codex/` — notify hook for Codex CLI (Tier 2 capture);
  `examples/codex/run-tests.sh` is its test harness
- `examples/pi/` — TypeScript extension for the pi coding agent
  (Tier 2 capture, pre-execution tool_call recording);
  `examples/pi/run-tests.sh` is its test harness

## Rules

- No CI services: there are deliberately no GitHub Actions workflows.
  `cargo test` locally is the gate (no external services needed).
- `tools/faultsim.sh` is the validation gate for fault behaviour:
  kill -9 loops under load and real ENOSPC on a 2 MiB user-namespace
  tmpfs. Run it after touching the recorder/harvester write paths.
  Torn tails (a final line with no newline) are quarantined to a
  `.torn` sidecar and recorded as `tail_salvaged`; a newline-terminated
  invalid line stays a hard refusal (tamper-suspicious, human decides).
- Keep dependencies minimal; storage is plain local files, and that's
  the point.
