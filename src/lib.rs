//! Afterfact library — the public extraction boundary for the shared
//! Guildhall ingestion event model.
//!
//! Afterfact implements the model defined in
//! `~/git/guildhall/.docs/ai/phases/ingestion-event-model.md`; the parsers
//! under [`sources`] expose its normalized evidence boundary.

pub mod event;
pub mod gaps;
pub mod ingest;
pub mod recap;
pub mod sources;
pub mod store;

pub use event::{Agent, Event, EventKind, RawRef, Repo, Source, Tool, Usage};
pub use gaps::{GapCode, GapLevel, GapNote};
pub use recap::{CommitHighlight, Recap, RecapError, RecapRoots, RepoTally, SourceTally};
