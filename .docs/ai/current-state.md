# Current State

Branch: `main` — fast-forwarded from `feat/four-tool-clean-rename` (`24e9cbe`); pushed, in sync with `origin/main`. Rename cutover complete.

## Plan

- [x] Clean source cutover: package/bin/config/env/report/event identity is Afterfact.
- [x] Active orchestration ingest consumes only `undertake/run@2` and `undertake/event@2`.
- [x] Explicit copy migration preserves legacy database rows and source bytes while changing only application ownership.

## Blockers

- None.

## Open questions

- None.
