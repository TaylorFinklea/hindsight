//! Hindsight library — the public extraction boundary for the shared
//! Guildhall ingestion event model.
//!
//! Hindsight is the first implementation of the model defined in
//! `~/git/guildhall/.docs/ai/phases/ingestion-event-model.md`; the parsers
//! under [`sources`] live here until provenance extracts them to a
//! shared lib. See [`event`] for the normalized event shape.

pub mod event;
pub mod sources;

pub use event::{Agent, Event, EventKind, RawRef, Repo, Source, Tool, Usage};
