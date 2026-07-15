# Current State

Branch: `main` — local/unpushed; Conductor-core Wave 0.

## Plan

- [x] `hindsight-d96`: regression-first wire AGY, Beads, and harness-deck roots
      through `collect_events` and both CLIs; correct the stale source gap.
      Verify: `cargo test && hindsight events --source beads --since 24h`
      (170 tests; 23 live Beads events).

## Blockers

- None.

## Open questions

- None.
