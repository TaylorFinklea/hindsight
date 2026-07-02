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

## [2026-07-02] Module layout: pi.rs + guardian.rs supersede the spec's pi_session.rs/pi_observability.rs

**Context**: The spec's Architecture section names sources/pi_session.rs +
sources/pi_observability.rs, with guardian_decision handling inside the latter. M0
committed a single sources/pi.rs plus a separate sources/guardian.rs and the deviation was
never recorded. A limit-killed worker's stash holds an orphan pi_session.rs (757 lines)
written to the old naming.

**Decision**: The committed layout is authoritative: pi.rs owns pi session + observability
telemetry; guardian.rs owns guardian_decision. The spec's filenames are superseded.
Workers resuming hindsight-m2-pi-parser fold stashed logic into pi.rs (keeping the stashed
fixtures); nobody creates pi_session.rs/pi_observability.rs.

**Rationale**: The layout is load-bearing (mod.rs + a green 59-test suite); renaming buys
nothing. Recording the deviation kills the orphan-file trap that already bit one worker.

## [2026-07-02] M5 (harness-deck + beads sources) adopted as post-recap completeness scope

**Context**: hindsight-m5-hd-beads-sources was filed from the suite-level gap analysis
(authority: guildhall decisions.md 2026-07-02 "Ingestion source coverage"), but this
repo's spec/roadmap were silent — the backlog and the durable docs had diverged.

**Decision**: M5 joins hindsight's plan as completeness scope strictly after M3 recap
ships (bd dep added: m5 blocked on m3). The spec's "Sources in MVP" table stands unchanged
for M0–M4.

**Rationale**: The suite ADR is the scope-reopening record; repo docs must not diverge
from the backlog. Priority stays below recap per that ADR.
