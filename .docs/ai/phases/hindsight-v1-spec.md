# Hindsight v1 — spec

**Status**: approved design (spec-writer session, 2026-07-01), recon-grounded against live
substrate on disk the same day. **Repo**: `~/git/hindsight` (binary name: `hindsight`).
**Runtime**: Rust, larkline/conductor discipline (serde + serde_json + std only — the parsers
are plain JSONL + glog; no new dependency without a decisions.md ADR).

## Mission

A single Rust binary, `hindsight recap --since <t>`, that reads the fleet's transcript
substrate — Claude Code session JSONL, pi session + observability JSONL (including guardian
policy events), Codex rollout JSONL, and agy's glog invocation logs — normalizes what it finds
into one flat event shape, and publishes a recap report to harness-deck. Hindsight is the
**first implementation** of the guild's shared ingestion event model
(`~/git/guildhall/.docs/ai/phases/ingestion-event-model.md`); it owns the parsers until
provenance needs them, at which point they extract to a shared lib **verbatim** — so the
parser modules are written as a public, documented library boundary from day one, not
bin-only logic bolted onto a CLI. Everything the substrate doesn't cover is a **reported
gap**, never a silent hole. `hindsight why` (causal root-cause queries) is v2 — specced in
one section below, built nowhere in this repo yet.

## Locked decisions

| Decision | Value |
|---|---|
| Runtime | Rust, serde + serde_json + std only (no tokio, no clap, no chrono — see Ground truth: timestamps) |
| Crate shape | **lib + bin split** (`src/lib.rs` + `src/main.rs`), diverging from conductor's bin-only `Cargo.toml` — mirrors `larkline`'s split instead, because the parsers/`event.rs` are the extraction boundary provenance will depend on later. Rationale recorded in `decisions.md`. |
| Normalized event shape | Exactly the shared spec's shape (`ts, source, kind, session_id, parent_ref, agent, repo, tool, usage, raw_ref`) — see Architecture § `event.rs`. `raw_ref` always populated; absent fields absent (`#[serde(skip_serializing_if = "Option::is_none")]`), never invented. |
| `commit_evidence` | Implemented in v1 (not deferred) — provenance depends on it. See Ground truth § commit message extraction for the three real patterns it must handle. |
| Sources in MVP | claude-code, pi-session, pi-observability (incl. guardian_decision), codex — fully modeled. agy — **lifecycle + quota only** (session start, model selection, `RESOURCE_EXHAUSTED`), no deep glog parse. |
| Fixtures | Tests use CHECKED-IN fixture files under `tests/fixtures/<source>/…`, captured from real records and sanitized (scanned for secrets/tokens before commit). **Never read live `~/.claude`\|`~/.pi`\|`~/.codex`\|`~/.gemini` paths in unit tests.** An integration smoke test against live paths is fine but must be gated behind an env flag and skipped by default. |
| `hindsight why` | v2. Deferred section below; zero code this repo. |
| Out of scope v1 | live agent-bus/MCP transport; deep agy conversation-SQLite parsing; codex `logs_2.sqlite`; any write path (hindsight only reads transcripts and writes one report.json — it never touches bd, git, or the source files it parses) |

## Ground truth

Base facts (sources table, normalized event shape, correlation keys, coverage-gaps ledger) are
recon-verified 2026-07-01 in the shared spec — read it in full before writing any parser; do
not restate it here, extend it. This section adds facts verified fresh today, spot-checking
real files, that the shared spec doesn't already spell out at implementation grain.

### Sample paths verified live (2026-07-01) — shapes below drawn from real content

- Claude Code: `~/.claude/projects/-Users-tfinklea-git-seedkeep/*.jsonl` — assistant records
  carry `"cwd":"/Users/tfinklea/git/seedkeep"` and `"gitBranch":"main"` on every record, exactly
  as the shared spec states.
- pi-session: `~/.pi/agent/sessions/--Users-tfinklea-git-tesela--/2026-06-12T21-32-38-895Z_*.jsonl`
  — first line is `{"type":"session","version":3,"id":"…","timestamp":"…","cwd":"…"}`; observed
  `type` values: `session, model_change, thinking_level_change, session_info, message, text,
  thinking, image`.
- pi-observability: `~/.pi/agent/logs/session-*.jsonl` — `session_start` carries
  `{ts, runId, sessionId, event, reason, cwd, sessionFile, model}`; `guardian_decision` carries
  `{ts, runId, sessionId, event, category, toolName, toolCallId, target, mode, decision,
  outcome, reason}` — confirms the shared spec's field list exactly, target is NOT always
  under the 200-char cap in the raw record (saw an uncapped JSON-stringified path target) —
  **truncate at parse time, don't assume the source already capped it.**
- Codex: `~/.codex/sessions/2026/03/07/rollout-*.jsonl` — `session_meta.payload.git` is
  `{"commit_hash":"…","branch":"main","repository_url":"https://github.com/…"}` exactly as
  documented. `turn_context.payload.model` confirmed (e.g. `"gpt-5.4"`). Full observed `type`
  set: `session_meta, turn_context, response_item, event_msg, function_call,
  function_call_output, custom_tool_call(_output), reasoning, message, agent_message,
  user_message, task_started, task_complete, turn_aborted, token_count, compacted,
  compaction, context_compacted, web_search_call, search, open_page`.
  - **`function_call.arguments` is a JSON-encoded STRING, not a nested object** — e.g.
    `"arguments":"{\"cmd\":\"…\",\"workdir\":\"/Users/…\",\"max_output_tokens\":4000}"`. Parse
    it as a string field first, then `serde_json::from_str` the inner JSON to pull `cmd`/`workdir`.
  - `token_count.info.rate_limits` (when present) is
    `{"limit_id":"codex","primary":{"used_percent":…,"window_minutes":…,"resets_at":<epoch>},
    "secondary":{…}}` — this is the bursar feed the shared spec references; capture it as a
    `usage`/`quota`-kind event even though hindsight itself doesn't act on it.
- agy: `~/.gemini/antigravity-cli/log/cli-<ts>.log` — confirmed glog text (not JSONL).
  - **Model selection line** (more precise anchor than the shared spec's "print-mode start
    line"): `model_config_manager.go:157] Propagating selected model override to backend:
    label="Gemini 3.5 Flash (Medium)"`.
  - **Quota line**: `RESOURCE_EXHAUSTED (code 429): Individual quota reached. … Resets in
    110h25m4s.` — the reset is a relative duration string (`NNNhNNmNNs`), not an absolute
    timestamp; compute an absolute reset only if trivial, otherwise carry the raw duration
    string in `usage`/quota and let the reader do the math.
  - **glog has no year in the line itself** (`I0701 18:58:52.901814 30698 …`) — only
    `MMDD HH:MM:SS.ffffff`. The year (and a fallback month/day) come from the filename
    (`cli-20260701_185852.log`). Building an RFC3339 `ts` therefore means splicing filename
    date components with the glog line's time — no calendar library needed, but flag (as a
    gap note on that event) any line whose glog `MMDD` disagrees with the filename's date
    (midnight-rollover case); don't silently pick one.
  - `server.go:224] Creating CLI server backend: … workspaceDirs=[…]` carries the target
    repo path even though the shared spec lists agy's git correlation as "none" — **optional
    enrichment, not required**: v1 stays lifecycle+quota only per the locked decision; capture
    `workspaceDirs` into `repo.cwd` only if it falls out of the lifecycle-line parse for free,
    don't add scope to go get it.

### Commit message extraction — three real patterns (`commit_evidence`)

Spot-checked a live Claude Code transcript (`~/.claude/projects/-Users-tfinklea-git-seedkeep/
90b975ff-*.jsonl`) executing this repo's own commit convention. Two DIFFERENT real shapes for
the same "make a commit" intent showed up in one session:

1. `git commit -F /private/tmp/.../scratchpad/uxc3-umbrella-msg.txt 2>&1 | tail -4` — message
   lives in a **file, not the command string**. That file is scratch/tmp and is very likely
   gone by recap time.
2. `git add … && git commit -F /private/tmp/.../scratchpad/g4w-umbrella-msg.txt …` — same
   pattern, chained with other changes.
3. (Not observed in this spot-check but documented convention elsewhere, e.g. this very
   session's own commit style) `git commit -m "$(cat <<'EOF' … EOF)"` — message IS inline in
   the command string, just heredoc-wrapped; strip the wrapper to recover it.

**Encode this as a real invariant, not an edge case**: a `commit_evidence` parser that only
handles inline `-m "text"` will silently produce message-less evidence for a large fraction of
real commits in this fleet. When the command is `-F <path>`, attempt to read that path; if
unreadable (very likely — it's ephemeral scratch), the event's message field is **absent**
(never invented) and a gap note says so — don't fail the whole parse.

### Timestamps — no date library

Every JSONL source (claude-code, pi-session, pi-observability, codex) already carries its
timestamp as an RFC3339/ISO8601 **string**. Parsers pass it through verbatim into `Event.ts` —
no parsing, no reformatting, no `chrono` dependency. agy is the sole exception (see above);
handle it with plain string splicing, not a date library.

### harness-deck destination

Mirror conductor's `deck.rs` publish pattern: atomic file write (temp + rename) to
`~/.harness/reports/hindsight/<run-id>/report.json`, `run-id` = `recap-YYYYMMDD-HHMMSS`.
Full manifest shape + block catalogue: `~/git/harness-deck/samples/postgres-audit.report.json`
and `hdeck contract`. Validate with `harness-deck validate <file>` before calling a milestone
done.

## Invariants (testable, numbered — write these tests FIRST per source)

1. **Sparse, never invented.** A field hindsight cannot observe is absent from the emitted
   event (skip-serialized), never defaulted, zeroed, or guessed.
2. **`raw_ref` always populated.** Every emitted event carries `{path, line}` pointing at the
   exact source file and line it came from — no exceptions, including synthetic events like
   `commit_evidence` (point at the tool-call record's line, not an invented location).
3. **Fail closed per-record, not per-file.** A malformed/unparseable line is recorded as a gap
   (`path`, `line`, reason) and skipped; it never panics or aborts the rest of the file or run.
4. **Gaps are reported, not swallowed.** Every one of the shared spec's six ledger gaps
   (ralph, orchestra, pi-no-git, codex-sqlite, unbounded-retention, agy-glog-only) appears in
   every recap report, plus any gap discovered live (missing/unreadable source directory,
   malformed record, unresolvable join).
5. **`commit_evidence` handles all three message-extraction patterns** (inline `-m`, heredoc
   `-m "$(cat …)"`, `-F <path>`) per Ground truth above; an unreadable `-F` target yields an
   absent message, not a fabricated one or a hard failure.
6. **agy stays lifecycle+quota only in v1.** No event kind beyond session lifecycle (start,
   model selection) and quota (`RESOURCE_EXHAUSTED`) is emitted from agy logs; anything else in
   the glog stream is not modeled and not an error.
7. **guardian_decision target is truncated at parse time to ≤200 chars**, regardless of
   whether the source record already respected that cap.
8. **`sessionFile` join is best-effort.** pi-observability's `session_start.sessionFile` is
   used to correlate/enrich with the matching pi-session file when that file is present and
   parses; when absent or unparseable, the pi-observability event still emits standalone and
   the missing join is a gap, never a fatal error.
9. **`--since` filters output, not input scanning.** JSONL/glog files must be read in full (no
   binary search over unordered/rotating logs), but only events with `ts >= since` appear in
   the recap's aggregated output and counts.
10. **No live filesystem reads in the unit test suite.** All parser unit tests run against
    checked-in `tests/fixtures/<source>/…` files; a live-path integration smoke test is
    permitted but must be skipped unless an explicit env flag (e.g. `HINDSIGHT_LIVE_FS_TESTS=1`)
    is set.
11. **Every checked-in fixture is secret-scanned before commit** — no real tokens, API keys, or
    credentials, even redacted-looking ones that survived a copy-paste.
12. **Published reports validate.** `harness-deck validate <path>` exits 0 on every report
    hindsight writes, and the write itself is atomic (temp file + rename), mirroring conductor's
    `deck.rs`.

## Architecture

Lib + bin crate. The library half (`event.rs`, `sources/`, `recap.rs`, `gaps.rs`) is the public,
documented extraction boundary — no `pub(crate)`-only logic that a future `provenance` crate
dependency couldn't reach; the bin half (`main.rs`, `cli.rs`, `config.rs`, `deck.rs`) is the
hindsight-specific shell (arg parsing, filesystem defaults, report publishing) around it.

```
src/
  lib.rs               — public re-exports: event::*, sources::*, recap::*, gaps::*
  main.rs               — thin: mod cli; fn main() -> ExitCode { cli::run(args) }
  cli.rs                — subcommand parsing (`hindsight recap --since <t>`), exit codes
                           (0 ok, 1 recap had gaps/parse failures, 2 usage/config error) —
                           mirror the hand-rolled arg-parsing idiom in
                           harness-conductor/src/cli.rs, no clap
  config.rs             — source-root defaults + env var overrides for testability/relocation
                           (e.g. HINDSIGHT_CLAUDE_HOME, HINDSIGHT_PI_SESSIONS_HOME,
                           HINDSIGHT_PI_OBSERVABILITY_HOME — honor upstream
                           PI_OBSERVABILITY_DIR if set, else this — HINDSIGHT_CODEX_HOME,
                           HINDSIGHT_GEMINI_HOME); `--since` parsing (RFC3339 or a small
                           relative-duration grammar, e.g. `24h`, `7d`)
  event.rs              — the normalized Event struct + EventKind enum + Agent/Repo/Tool/
                           Usage/RawRef sub-structs, exactly per the shared spec's shape;
                           pure data + serde, no IO
  sources/
    mod.rs               — per-source module list; each module exposes a pure `parse_str`
                           (or equivalent) entry point that a fixture-driven unit test can
                           call directly, kept separate from its file-discovery/`walk`
                           function (IO, exercised only by the gated integration test) —
                           mirror the pure-core/IO-shell split conductor uses for triage.rs
                           vs bd.rs
    claude_code.rs        — session_start/message/tool_call/tool_result/commit_evidence;
                           subagent join via meta.json toolUseId ↔ parent tool_use.id; skip
                           non-transcript noise (memory/, bridge-pointer.json, tool-results/)
    codex.rs              — session_meta (git baseline)/turn_context/function_call
                           (+_output)/token_count(.rate_limits)/commit_evidence; tag (don't
                           drop) thread_source:"subagent" guardian-judge threads
    pi_session.rs         — session/model_change/message/thinking_level_change; best-effort
                           commit_evidence from bash tool-call command strings (cwd-only
                           correlation — pi has no git fields)
    pi_observability.rs   — session_start/provider_request(/response)/tool_call/tool_result/
                           assistant_message/agent_end; sessionFile join back to
                           pi_session.rs's output; recognizes guardian_decision records at a
                           minimal pass-through level (ts/session_id/event only) so recap
                           doesn't choke on them — full guardian schema lands in M4 (see
                           Milestones for rationale on this split)
    agy.rs                — glog line scanner: session lifecycle (start + model-selection
                           line) + RESOURCE_EXHAUSTED quota lines only, per the locked
                           lifecycle-only decision; filename-derived date splicing per
                           Ground truth
  gaps.rs                — GapNote type + the shared spec's fixed six-item ledger, plus
                           appenders for dynamically discovered gaps (missing source root,
                           parse failure, unresolved join, unreadable -F commit message file)
  recap.rs                — orchestration: given `since` + configured source roots, calls
                           each source's discover+parse, merges/filters by window, produces
                           the recap's summary content (per-source and per-repo counts,
                           commit_evidence highlights) and the gaps section
  deck.rs                 — report.json builder (harness-deck/report@1 manifest) + atomic
                           write + run-id generation; mirror
                           harness-conductor/src/deck.rs's intended shape and the sample at
                           harness-deck/samples/postgres-audit.report.json
```

## Milestones

Each is independently shippable with its own Verify. Suggested order from the guildhall
briefing, with one adjustment noted below (M2/M4 guardian split).

- **M0 — bootstrap**: `Cargo.toml` (lib `hindsight` + bin `hindsight`, lint policy mirroring
  larkline's `[lints]` block), `event.rs` (the normalized Event type, serde round-trip tested),
  `cli.rs` stub (`hindsight recap --since <t>` parses and exits 2 on bad usage), `config.rs`
  (env var overrides + since-parsing). Verify: `cargo test && cargo clippy -- -D warnings`.
- **M1 — claude-code parser** (richest source): `sources/claude_code.rs` fully implemented
  against checked-in fixtures under `tests/fixtures/claude-code/`, including all three
  commit-message-extraction patterns and the subagent `toolUseId` join. Verify: `cargo test`.
- **M2a — codex parser**: `sources/codex.rs` against `tests/fixtures/codex/` fixtures,
  including the `function_call.arguments`-is-a-JSON-string gotcha and `rate_limits` capture.
  Verify: `cargo test`.
- **M2b — pi parser + sessionFile join**: `sources/pi_session.rs` +
  `sources/pi_observability.rs` (minimal guardian pass-through only — see rationale below)
  against `tests/fixtures/pi-session/` and `tests/fixtures/pi-observability/`, plus the
  `sessionFile` join. Verify: `cargo test`.
- **M3 — recap aggregation → harness-deck report + gaps section** (the MVP's shippable
  milestone): `recap.rs` + `gaps.rs` + `deck.rs` + `cli.rs` wired end-to-end for claude-code +
  codex + pi sources (agy/guardian arrive in M4 — until then their absence is itself a reported
  gap, which is the correct MVP behavior, not a shortcut). Verify: `cargo test`; human-verify
  tail (not gating): run `hindsight recap --since 24h` for real and open the resulting report
  in the harness-deck dashboard to confirm it renders.
- **M4 — guardian/agy sources + fixtures hardening**: `sources/agy.rs` (lifecycle+quota glog
  parser) and promotion of `pi_observability.rs`'s guardian_decision handling from pass-through
  to the full schema (`mode, category, decision, outcome, target` with the 200-char truncation
  invariant), both with dedicated fixtures; a full secrets-scan audit across every fixture
  directory; the gated live-path integration smoke test. Verify:
  `cargo test && cargo clippy -- -D warnings` (whole-crate final gate).

**Adjustment from the briefing's suggested split (with rationale)**: guardian_decision records
physically live in the *same* pi-observability JSONL stream as ordinary pi-observability
events (same file, `event:"guardian_decision"`), so M2b's `pi_observability.rs` must at minimum
recognize and not choke on them. Rather than re-opening that file a milestone later for an
unrelated reason, M2b does the minimal pass-through (ts/session_id/event only) and M4 upgrades
it in place to the full schema alongside agy — keeping the guildhall-suggested M4 grouping
("guardian/agy sources") intact while avoiding a parser that silently drops or errors on
guardian records for two milestones.

## Precedents to read before implementing (codebase-derived — mirror, don't guess)

- `~/git/larkline/Cargo.toml` — the `[[bin]]` + `[lib]` split and `[lints]` block hindsight's
  `Cargo.toml` mirrors (conductor's `Cargo.toml` is bin-only — do not copy that part of it).
- `~/git/harness-conductor/src/cli.rs` — hand-rolled subcommand/arg parsing idiom and exit-code
  convention (no clap anywhere in this stack).
- `~/git/harness-conductor/src/main.rs` — thin `main.rs` + `mod` list pattern.
- `~/git/harness-conductor/tests/fixtures/` + `~/git/harness-conductor/tests/worker_prompt.rs`
  — the checked-in-fixture test convention and a std-only static-asset test file shape to
  mirror for hindsight's own `tests/fixtures/<source>/…` layout.
- `~/git/harness-deck/samples/postgres-audit.report.json` + `hdeck contract` (run it directly
  for the exhaustive block catalogue) — the manifest and content-block shapes `deck.rs` must
  produce.
- `~/git/guildhall/.docs/ai/phases/ingestion-event-model.md` — the shared event shape, sources
  table, correlation keys, and the six-item gaps ledger this spec extends rather than repeats.

## Deferred / non-goals (v1)

- **`hindsight why`** (v2): causal root-cause queries over the normalized event stream — e.g.
  "why did this bead fail its verify" or "what led to this commit." It consumes the same
  `event.rs`/`sources/` boundary this spec builds, plus whatever correlation/query layer v2
  turns out to need (undesigned here — no code, no module stub, no beads for it in this repo
  yet). Revisit once `recap` has real mileage and provenance has started consuming the shared
  lib, since both will surface what `why` actually needs to join against.
- Live agent-bus/MCP transport for recap delivery — file-write to harness-deck only, per the
  substrate principle.
- Deep agy conversation-SQLite parsing, codex's `logs_2.sqlite` — both flagged as unexplored
  gaps, not parsed.
- Any hindsight write path into bd, git, or the transcript sources it reads — hindsight is
  read-only over the substrate and write-only to its own report.json.
- A shared-lib crate split-out — stays in-repo until provenance actually needs it (per the
  shared spec's "first implementation lives in hindsight" status line).
