# Decisions

> Architecture decision records. Append-only — one entry per decision.

<!-- Template for each entry:

## [YYYY-MM-DD] Decision Title

**Context**: What prompted this decision?
**Decision**: What was chosen?
**Alternatives considered**: What else was evaluated?
**Rationale**: Why this over the alternatives?
-->

## [2026-07-01] Crate shape: lib + bin split, not bin-only

**Context**: `~/git/harness-conductor` (the nearest sibling Rust member, same discipline) is a
bin-only crate (`Cargo.toml` has `[[bin]]`, no `[lib]`). Hindsight's parsers, however, are
explicitly meant to extract to a shared lib the moment `provenance` needs them
(`~/git/guildhall/.docs/ai/phases/ingestion-event-model.md`: "first implementation lives in
hindsight … extracted to a shared lib only when provenance needs it. Do not fork parsers.").

**Decision**: `hindsight-v1-spec.md` locks a **lib + bin split** (`src/lib.rs` re-exporting
`event`/`sources`/`recap`/`gaps`, `src/main.rs` as the thin CLI shell), mirroring
`~/git/larkline`'s `[[bin]] name = "lark"` + `[lib] name = "larkline"` shape instead of
conductor's bin-only shape.

**Alternatives considered**: (a) copy conductor's bin-only pattern for consistency with the
nearest sibling; (b) lib+bin split now.

**Rationale**: Conductor has no planned consumer of its internals — it's the terminal
composer in the guild's data flow. Hindsight is explicitly the opposite: its whole purpose
per the guild README is to be the substrate everyone else (provenance first) reads through.
A bin-only crate would force a copy-paste fork the day provenance starts, which the shared
spec explicitly forbids ("do not fork parsers"). Paying the lib/bin split cost now — while the
module boundary is still being drawn for the first time — is cheaper than retrofitting it
later against a bin that's accumulated hidden `pub(crate)` coupling.
