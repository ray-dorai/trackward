# trackward

Audit-ready agent trail logging.

## Security

Found a security issue? Please don't open a public GitHub issue —
see [SECURITY.md](SECURITY.md) for how to report, what to expect, and
safe-harbor terms.

## Overview

trackward is a black-box recorder for AI agents — a witness, not a
correspondent. Capture layers never call anything: their hot path is a
local append to a spool file (microseconds, cannot hang the agent,
cannot be refused). A single small binary harvests the spools on its
own clock and applies the trust machinery — chain, sign, ship — at
ingestion:

```
agent hot path              trackward serve                 off-host
─────────────              ────────────────                ─────────
spool/claude-code-<sid>.jsonl ─┐
spool/pi|omp-<sid>.jsonl      ─┼─ harvest → chain → sign ──→ S3 Object
spool/codex-<tid>.jsonl       ─┘   (at-least-once)           Lock / WORM
```

Everything lands in daily JSONL files under month folders — no
database, no object store, readable with `jq`, auditable offline:

```
trackward-data/
  2026-07/
    2026-07-13.jsonl            # one record per line, hash-chained
    2026-07-13.manifest.json    # Ed25519-signed head of that chain
    2026-07-14.jsonl
    2026-07-14.manifest.json
    artifacts/<sha256>          # content-addressed blobs (transcripts…)
```

Each record carries `prev`/`hash` — a SHA-256 chain across lines *and*
across days — and every append re-signs the day's manifest, which pins
the chain head and record count. A background shipper anchors every
manifest state (and the files themselves) to off-host storage the
recorder can only add to. Together:

| Attack                                  | Caught by                                 |
|-----------------------------------------|-------------------------------------------|
| Edit or reorder a record                | per-line hash chain                       |
| Truncate a file's tail                  | signed manifest (`head`, `records`)       |
| Delete a whole day                      | cross-day chain + genesis check           |
| Re-sign with another key                | pinned `key_id` (`verify --key-id`)       |
| Self-consistent rewrite *with* the key  | shipped anchors (`verify --anchors`)      |
| Recorder silently down                  | heartbeats + `verify --max-gap`           |
| Recorder control/start/clean stop        | signed lifecycle records                  |

A crash is not an attack: appends are fsynced, and the manifest is
allowed to pin any verified *prefix* of the chain, so losing the
manifest rewrite in a power cut never raises a false tamper alarm. A
flock on the data dir refuses a second writer that would fork the
chain, and all created directories are `0700` — the trail records
everything an agent sees, secrets included, so it's private by
construction. Harvesting is **at-least-once** (a crash between chain
append and cursor persist duplicates records, never loses them);
records carry both `ts` (the recorder's clock, which governs chain
order and day placement) and `ts_source` (the capture layer's claim),
and a backwards wall-clock step is itself recorded as a `clock_step`
event. Under disk pressure the recorder sheds bulky artifacts first
and keeps the event stream flowing. `trackward status` is the
pre-flight check: capture liveness per spool, drain backlog, disk
free, key and shipping configuration.

Auditors verify a copy of the data dir offline with no callback to the
service that produced it, and export a self-contained per-run dossier
to hand an investigator:

```bash
aws s3 sync s3://your-anchor-bucket ./anchors   # or use the shipped dir
trackward verify /path/to/trackward-data \
  --key-id <pinned key_id> --anchors ./anchors --max-gap 3600
trackward export <run-id>   # records + artifact bytes + signed
                            # manifests, self-verified on write
```

## Record an agent session

The launcher initializes a stable private installation on first use, starts a
temporary recorder when no persistent recorder owns the data directory, and
injects the correct capture integration without modifying the agent's config:

```bash
trackward run claude
trackward run codex -- --model gpt-5.6
trackward run pi -- --resume
trackward run omp -- --model opus
```

Arguments after the agent name (and optional `--`) pass through unchanged. All
four launchers use `~/.trackward/spool`, `~/.trackward/data`, a stable 0600
signing key, and embedded integration assets. Override the installation root
with `TRACKWARD_HOME`.

For a recorder that remains available between sessions:

```bash
trackward init       # private dirs, stable production key, embedded adapters
trackward on         # install and enable trackward.service for this user
trackward doctor     # agent binaries, key, and recorder state
trackward off        # stop and disable the user service
```

`trackward on` starts the recorder; it does not rewrite Claude or Codex user
configuration. Continue launching recorded sessions with `trackward run`, which
reuses the service. `trackward integrations` prints the materialized adapter
paths for users who prefer to configure an agent permanently.

Recorder control is part of the audit trail, not just the system journal.
Initialization, enable/disable requests and confirmed outcomes, process starts,
and clean signal-driven stops are ordinary hash-chained, Ed25519-signed records.
Control requests carry unique IDs; the CLI does not acknowledge a request until
the containing chain and signed manifest verify. `on` additionally confirms the
writer lock before recording `recorder_enabled`; `off` records and confirms its
request before stopping, then records `recorder_disabled` only after the lock is
released. A crash cannot honestly write a clean-stop record, so it appears as a
`recorder_started` without a matching `recorder_stopping`, followed by a
heartbeat gap. As with every local record, ship immutable manifest snapshots
off-host if the threat model includes a signing-key holder rewriting history.

## Capture layers

The agent-side integrations write spool files (default
`~/.trackward/spool`) — no network, no recorder dependency in the hot
path. The model proxy is the one HTTP producer (it can sit on another
host):

- **Model API proxy** ([`tools/trackward-model-proxy/`](tools/trackward-model-proxy/))
  — universal, captures every prompt and model output at the API
  boundary (`ANTHROPIC_BASE_URL=http://localhost:8088`). Works against
  any agent because every agent talks to a model API. Speaks HTTP to
  the recorder (`POST /runs`, `/runs/{id}/events`).
- **Claude Code hooks** ([`examples/claude-code/`](examples/claude-code/))
  — drop `settings.json` into `~/.claude/`; semantically rich: every
  prompt, tool call, and result, plus a progressive snapshot of the
  full transcript, whose sha256 is pinned into the signed chain at
  session end.
- **Codex notify hook** ([`examples/codex/`](examples/codex/)) — one
  line in `~/.codex/config.toml`; records every agent turn and mirrors
  Codex's rollout files line-by-line.
- **pi extension** ([`examples/pi/`](examples/pi/)) — drop one `.ts`
  file into `~/.pi/agent/extensions/`; records prompts, tool calls
  (*before* they execute — pi awaits the handler), results, assistant
  messages, and pins pi's session file at shutdown.
- **OMP extension** ([`examples/omp/`](examples/omp/)) — uses the same
  pre-execution lifecycle contract through OMP's native `.omp/extensions/`
  discovery and records an OMP-specific actor/run identity.

## Development

```bash
cargo test           # no external services needed
tools/compat.sh --latest  # sample current release contracts + all adapters
tools/faultsim.sh    # fault injection: kill -9 loops + real ENOSPC
                     # on a 2 MiB tmpfs (unprivileged user namespace)
cargo run -- serve
```

The rig validates what the tests only verify: after repeated SIGKILLs
mid-harvest and a genuinely full disk, the trail still verifies, no
event is lost (duplicates allowed, loss never), torn tail writes are
quarantined to a `.torn` sidecar and recorded as `tail_salvaged`, and
artifacts shed under pressure while events keep flowing.

Without `TRACKWARD_ENV=production`, the recorder generates a fresh
signing key per process — fine for dev, **useless for anything you plan
to audit later**.

## Running in production

### Signing key

Every day file's manifest is signed with a pinned Ed25519 key. If that
key isn't stable across restarts, previously written days become
unverifiable against the key you pinned. Provision once, store in your
secret manager, pin the public key (or its sha256 `key_id`) with every
auditor:

```
TRACKWARD_ENV=production
TRACKWARD_SIGNING_KEY_HEX=<64 hex chars = 32 bytes>
```

Generate with `trackward keygen` (prints the seed, public key, and
`key_id`). Prefer `TRACKWARD_SIGNING_KEY_FILE` pointing at a file
mounted by your secret manager — it keeps the seed out of the
environment. In production mode, a missing key is a hard startup
error, not a warning — silently generating a throwaway key is how you
end up with unverifiable audit trails six months later.

**Rotation:** new days sign with the new key; old days still verify
against the *old* public key. Keep every public key you've ever used —
discarding one orphans every day it signed. The recorder logs `key_id`
at startup; record it alongside the date you rolled the key.

### Bearer auth

```
TRACKWARD_AUTH_TOKEN=<long random string>
```

When set, every non-`/health` route requires
`Authorization: Bearer <token>` (compared in constant time). Capture
layers present it via `TRACKWARD_LEDGER_TOKEN`. When unset, auth is
disabled — fine for localhost, not for anything reachable from
elsewhere. Bearer tokens are only as safe as the transport: anything
beyond localhost needs TLS in front (nginx, Caddy, or a cloud LB).

### Off-host anchoring (the control that makes it audit-grade)

Local signatures prove nothing against an attacker who owns the
recorder host *and* the signing key — they can rewrite a day
self-consistently. Configure a ship sink and the recorder anchors every
manifest state, day file, and artifact off-box on a cadence
(`trackward ship` does the same as a one-shot, for cron):

```
TRACKWARD_SHIP_S3_BUCKET=your-anchor-bucket
TRACKWARD_SHIP_S3_PREFIX=trackward/        # optional
```

For audit-grade custody the bucket should have **Object Lock in
compliance mode** with a retention period matching your commitments,
versioning on, and the recorder's credentials limited to `s3:PutObject`
(no delete, no lifecycle) — ideally in a different account than the
recorder host. `TRACKWARD_SHIP_DIR` ships to a directory instead (a
mounted WORM share or rsync target). Manifest snapshots are shipped as
immutable objects — one per signed state, never overwritten — so
`verify --anchors` can prove the local trail is a superset of every
state that was ever anchored.

### Retention and backup

Retention is a bucket/directory policy: set Object Lock retention and
lifecycle on the anchor bucket explicitly, and archive or delete local
month folders on whatever schedule matches your commitments. The
shipped copy doubles as the backup.

### Env var reference

| Var                         | Purpose                                          |
|-----------------------------|--------------------------------------------------|
| `TRACKWARD_ENV`             | `production` makes the signing key mandatory     |
| `TRACKWARD_SIGNING_KEY_HEX` | 32-byte Ed25519 seed, hex-encoded                |
| `TRACKWARD_SIGNING_KEY_FILE`| File holding the seed (preferred over the env var) |
| `TRACKWARD_AUTH_TOKEN`      | Bearer required on all non-`/health` routes      |
| `TRACKWARD_DATA_DIR`        | Output root (default `./trackward-data`)         |
| `TRACKWARD_SPOOL_DIR`       | Capture spools (default `~/.trackward/spool`)    |
| `TRACKWARD_HARVEST_INTERVAL_MS` | Spool drain cadence in `serve` (default 1000) |
| `TRACKWARD_MIN_FREE_MB`     | Below this, artifacts are shed (default 500)     |
| `TRACKWARD_LISTEN_ADDR`     | Bind address (default `0.0.0.0:3000`)            |
| `TRACKWARD_SHIP_S3_BUCKET` / `_PREFIX` / `_ENDPOINT` | Anchor bucket (S3 / MinIO) |
| `TRACKWARD_SHIP_DIR`        | Anchor directory (alternative to S3)             |
| `TRACKWARD_SHIP_INTERVAL_SECS` | Ship cadence in `serve` (default 300)         |
| `TRACKWARD_HEARTBEAT_SECS`  | Heartbeat cadence (default 600; 0 disables)      |

Agent-side capture layers read `TRACKWARD_SPOOL_DIR` and
`TRACKWARD_ACTOR` only. The model proxy (HTTP tier) reads
`TRACKWARD_LEDGER_URL` (default `http://localhost:3000`) and
`TRACKWARD_LEDGER_TOKEN`. `--key-id` may be repeated after rotation —
pinning is a keyring, not a single key.
