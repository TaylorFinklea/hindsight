# Roadmap

> Durable goals and milestones. Updated when scope changes, not every session.

## Vision

Afterfact is the fleet's flight recorder: `afterfact recap --since <t>` reads
agent transcripts and Undertake run artifacts, reports coverage gaps honestly,
indexes derived evidence, and publishes recap/scorecard reports without owning
raw evidence or execution policy.

## Now / Next / Later

### Now
- [x] Clean Afterfact source/database/ingest cutover on `feat/four-tool-clean-rename`.

### Next
- [ ] Complete execution-profile scorecards and evidence-pinned roster recommendations.
- [ ] Hand the ingestion library's extraction boundary to attribution consumers without forking parsers.

### Later
- [ ] `afterfact why` causal root-cause analysis; spec-only.

## Current contracts

- Package/library/binary: `afterfact`.
- Event stream: `afterfact/event@2`.
- Undertake inputs: `undertake/run@2` and `undertake/event@2`.
- Derived store: `~/.local/share/afterfact/afterfact.sqlite3`.
- Reports: project/harness `afterfact`.
- Historical source labels and the historical v1 phase spec remain immutable evidence.

## Constraints

- Rust only; no dependency growth without an ADR.
- Fixtures only in unit tests; live filesystem tests remain explicit opt-in.
- Raw artifacts and the observation journal are canonical; SQLite is derived.
- Never push, mutate live state, or read a legacy runtime root implicitly.
