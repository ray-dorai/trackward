//! trackward — audit-ready agent trail logging, on plain local files.
//!
//! A tiny HTTP recorder accepts events from the capture layers (Claude
//! Code hooks, model-API proxy) and appends them to daily JSONL files
//! under month folders:
//!
//! ```text
//! trackward-data/
//!   2026-07/
//!     2026-07-13.jsonl            # one record per line, hash-chained
//!     2026-07-13.manifest.json    # Ed25519-signed head of that chain
//!     2026-07-14.jsonl
//!     2026-07-14.manifest.json
//!     artifacts/<sha256>          # content-addressed blobs (transcripts…)
//! ```
//!
//! # Audit properties
//!
//! - **Edit a record** → its recomputed hash no longer matches, and the
//!   `prev` link of every later record breaks. (Per-line SHA-256 chain:
//!   `hash = SHA256(canonical_json(record minus "hash"))`, where the
//!   record embeds `prev`, the previous line's hash.)
//! - **Truncate a file's tail** → the day's signed manifest pins the
//!   chain head and record count; a shorter file can't produce them.
//! - **Delete a whole day** → the first record of each day chains to
//!   the previous day's head (`prev_day_head` in the manifest), so a
//!   missing day breaks the cross-day chain.
//! - **Forge any of the above** → requires the Ed25519 signing key.
//!   Auditors pin the public key (or its sha256 `key_id`) and run
//!   `trackward verify --key-id <id>` offline, with no callback to the
//!   service that produced the files.
//!
//! Canonical JSON here is serde_json's default serialization: object
//! keys sort (the default `Map` is a `BTreeMap`) and parse→serialize
//! round-trips byte-identically. Never enable serde_json's
//! `preserve_order` feature — it would orphan every existing file.

pub mod control;
pub mod export;
pub mod harvest;
pub mod recorder;
pub mod server;
pub mod ship;
pub mod signing;
pub mod verify;
