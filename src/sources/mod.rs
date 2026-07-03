//! Per-source parsers — each module owns one row of the shared ingestion
//! event model's sources table. Concrete parsers are wired by milestone:
//! M1 (`claude_code`), M2a (`codex`), M2b (`pi`), M4 (`agy` + `guardian`),
//! and M5 (`harness_deck` + `beads`).

pub mod agy;
pub mod beads;
pub mod claude_code;
pub mod codex;
pub mod guardian;
pub mod harness_deck;
pub mod pi;
