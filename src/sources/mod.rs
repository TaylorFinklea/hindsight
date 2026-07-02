//! Per-source parsers — each module owns one row of the shared ingestion
//! event model's sources table. M0 ships doc-only stubs; concrete parsers
//! land in M1 (`claude_code`), M2a (`codex`), M2b (`pi`), M4 (`agy` + `guardian`).
//! `harness_deck` and `beads` are listed for parity with the shared model
//! but are out of scope for the v1 recap.

pub mod agy;
pub mod beads;
pub mod claude_code;
pub mod codex;
pub mod guardian;
pub mod harness_deck;
pub mod pi;
