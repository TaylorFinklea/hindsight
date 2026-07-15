# Roadmap

> Durable goals and milestones. Updated when scope changes, not every session.

## Vision

Hindsight is the fleet's flight recorder: `hindsight recap --since <t>` reads the
transcript substrate (Claude Code, pi session + observability incl. guardian, Codex, agy
lifecycle-only) and publishes a recap to harness-deck, reporting coverage gaps honestly
instead of papering over them — it's the shared ingestion-event-model's first
implementation, built as a lib+bin split so `provenance` can consume its parsers later
without forking them.

## Now / Next / Later

<!-- Active items. Trim as completed; no claim markers — first agent to pick it up writes it. -->

### Now
- [ ] `bd ready` in this repo — work the seeded backlog in dependency order (hindsight-m0 first)

### Next
- [ ] Once M0-M4 close: hand the ingestion lib's extraction decision to whichever agent starts `provenance`

### Later
- [ ] `hindsight why` (v2, causal root-cause) — spec-only for now, see `.docs/ai/phases/hindsight-v1-spec.md` § Deferred

## Milestones

### M0: bootstrap
- [ ] Cargo skeleton (lib+bin), `event.rs`, `cli.rs` stub, `config.rs`

### M1: claude-code parser
- [ ] `sources/claude_code.rs` + fixtures, incl. all 3 commit-message-extraction patterns

### M2: codex + pi parsers
- [ ] `sources/codex.rs` + fixtures
- [ ] `sources/pi_session.rs` + `sources/pi_observability.rs` (guardian pass-through only) + sessionFile join

### M3: recap aggregation
- [ ] `recap.rs` + `gaps.rs` + `deck.rs` + `cli.rs` wired end-to-end → harness-deck report

### M4: guardian/agy + hardening
- [ ] `sources/agy.rs` (lifecycle+quota) + guardian_decision full schema + fixture secrets-audit + gated live-fs integration test

### M5: harness-deck + beads sources (post-recap completeness)
- [x] `sources/harness_deck.rs` + `sources/beads.rs` — completed after M3 per bd dep; scope authority is
  the suite-level ADR (`~/git/guildhall/.docs/ai/decisions.md` 2026-07-02 "Ingestion source
  coverage"), see `decisions.md` 2026-07-02 pointer entry

## Backlog

Seeded in beads (`bd`), not here — see `bd ready` / `.beads/`. Each bead's description names
the spec section to read first (`.docs/ai/phases/hindsight-v1-spec.md`); routing fields
(`tier_floor`/`complexity`/`verify_cmd`) live in bd metadata, mirrored in notes.

## Constraints

- Rust only; serde + serde_json + std — no new dependency without a `decisions.md` ADR (no
  tokio, no clap, no chrono).
- Fixtures only in unit tests — never read live `~/.claude`/`~/.pi`/`~/.codex`/`~/.gemini` in
  the unit suite; a live-path integration smoke test must be env-flag-gated and off by default.
- Never push, never touch bd from worker code, never write into `~/.claude`/`~/.pi`/`~/.codex`.
