//! Gated integration smoke test for the end-to-end recap pipeline.
//!
//! Per spec § Invariants 10-11 and the hindsight-v1 fixtures row, the unit
//! test suite is fixture-only — never reads live `~/.claude` / `~/.pi` /
//! `~/.codex` / `~/.gemini` paths. This file adds a *gated* smoke test that
//! exercises the full IO + discovery + parse + recap path against the
//! synthetic, checked-in fixture tree (which is a self-contained
//! multi-source subtree, not the live substrate), so we can be sure the
//! pipeline that runs in production assembles the same way the unit tests
//! do — without leaking the test run into `cargo test` by default.
//!
//! Gate: `HINDSIGHT_LIVE_FS_TESTS=1`. Without it, the test returns early
//! (Rust's idiomatic "skipped" — we don't return a hard error, because the
//! orchestrator runs `cargo test` without that flag and needs a clean
//! baseline).
//!
//! The fixture tree used here is the same one the unit tests use
//! (`tests/fixtures/...`), so the synthetic content is identical to what
//! the parsers see in unit tests — the only thing this test adds is the
//! real `discover_*` + `fs::read_to_string` + `recap::run` IO shell
//! (covered as a unit test for *one* root in `recap::tests`, but never
//! previously for every wired source simultaneously).

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use hindsight::event::Source;
use hindsight::gaps::GapCode;
use hindsight::recap::{self, RecapRoots};

/// Env var that enables this test; set to `1` to opt in.
const GATE_ENV: &str = "HINDSIGHT_LIVE_FS_TESTS";

/// Skip the test unless the gate env var is set to `1`.
///
/// Reads `HINDSIGHT_LIVE_FS_TESTS` once per test invocation; if it is unset,
/// empty, or any value other than `1`, prints a single-line note and returns
/// early so `cargo test` stays clean by default. The spec names `=1` as the
/// canonical opt-in; we honor that exactly so a `=0` typo still keeps the
/// test off.
fn gate_active() -> bool {
    match std::env::var(GATE_ENV) {
        Ok(value) if value == "1" => true,
        _ => {
            eprintln!(
                "skipping recap_smoke (set {GATE_ENV}=1 to exercise the end-to-end \
                 pipeline against tests/fixtures/)"
            );
            false
        }
    }
}

/// Build every `RecapRoots` entry for the checked-in synthetic fixture tree.
///
/// `CARGO_MANIFEST_DIR` is the absolute path to the `hindsight` crate root
/// (set by cargo for tests in this package), so the resulting roots are
/// hermetic — they never point at `~/.claude` / `~/.pi` / `~/.codex` /
/// `~/.gemini` / `~/.harness` / `~/git` regardless of the host environment.
fn fixture_roots() -> RecapRoots {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixtures = manifest.join("tests").join("fixtures");
    RecapRoots {
        claude_code: fixtures.join("claude-code"),
        codex: fixtures.join("codex"),
        pi_sessions: fixtures.join("pi-session"),
        pi_observability: fixtures.join("pi-observability"),
        agy: fixtures.join("agy"),
        harness_deck: fixtures.join("harness-deck"),
        beads: fixtures.join("beads"),
        conductor: fixtures.join("conductor"),
    }
}

/// A stable `now` pinned to just after the fixture timestamp (2026-07-01),
/// so the `--since` window is guaranteed to include every fixture event
/// regardless of the host clock.
fn stable_now() -> SystemTime {
    let epoch = recap::rfc3339_to_epoch("2026-07-02T13:00:00Z").expect("valid timestamp");
    SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(epoch).expect("non-negative"))
}

#[test]
fn recap_end_to_end_against_synthetic_fixture_tree() {
    if !gate_active() {
        return;
    }

    let roots = fixture_roots();
    assert_tree_present(&roots);

    // `--since` is a very wide window so every fixture event is in scope;
    // the point of this test is the IO + discovery + parse + tally path, not
    // the cutoff (covered by `recap_since_cutoff_filters_out_future_events`).
    let r = recap::run(&roots, "2020-01-01T00:00:00Z", stable_now())
        .expect("recap run against synthetic fixture tree must succeed");

    // 1. The synthetic tree actually produced events — guards against
    //    silently empty fixture directories (a regression that would
    //    survive the pure-parser unit tests but break the real shell).
    assert!(
        r.total_events > 0,
        "synthetic tree must yield events; got 0 — fixture drift? \
         checked-in fixtures empty or undiscoverable"
    );

    // 2. The recap tallies cover every wired source, in stable order.
    let sources: Vec<Source> = r.per_source.iter().map(|t| t.source).collect();
    assert!(
        sources.contains(&Source::ClaudeCode),
        "claude-code source tally missing"
    );
    assert!(
        sources.contains(&Source::Codex),
        "codex source tally missing"
    );
    assert!(
        sources.contains(&Source::PiSession),
        "pi-session source tally missing"
    );
    assert!(
        sources.contains(&Source::PiObservability),
        "pi-observability source tally missing"
    );
    assert!(sources.contains(&Source::Agy), "agy source tally missing");
    assert!(
        sources.contains(&Source::HarnessDeck),
        "harness-deck source tally missing"
    );
    assert!(
        sources.contains(&Source::Beads),
        "beads source tally missing"
    );

    // 3. The six fixed-ledger gaps appear unconditionally (invariant #4),
    //    even on a clean run.
    let codes: Vec<GapCode> = r.gaps.iter().map(|g| g.code).collect();
    let expected_ledger = [
        GapCode::Ralph,
        GapCode::Orchestra,
        GapCode::PiNoGit,
        GapCode::CodexSqlite,
        GapCode::UnboundedRetention,
        GapCode::AgyGlogOnly,
    ];
    for code in expected_ledger {
        assert!(
            codes.contains(&code),
            "expected gap {code:?} missing from recap; got {codes:?}"
        );
    }

    // 4. The synthetic tree carries recoverable commit evidence; this is
    //    the end-to-end proof that the IO shell + commit extraction paths
    //    survived any refactor that would only be caught by exercising the
    //    discovery + read + parse pipeline together.
    assert!(
        !r.commits.is_empty(),
        "synthetic tree must yield commit_evidence; got 0 — \
         commit-message fixtures missing or commit extraction regressed"
    );

    // 5. Hermeticity: the fixture roots we used must not be under the live
    //    `~/.claude` / `~/.pi` / `~/.codex` / `~/.gemini` trees. Invariant
    //    #10 says unit tests never read live substrate paths; this smoke
    //    test, which exercises the real IO shell, must respect the same
    //    boundary. We assert the *roots we passed in* — the IO shell cannot
    //    have read from a path that was never given to it. (Ledger gap text
    //    legitimately mentions those paths by name; that is not "touching"
    //    the live substrate.)
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        for (label, root) in [
            ("claude-code", &roots.claude_code),
            ("codex", &roots.codex),
            ("pi-session", &roots.pi_sessions),
            ("pi-observability", &roots.pi_observability),
            ("agy", &roots.agy),
            ("harness-deck", &roots.harness_deck),
            ("beads", &roots.beads),
        ] {
            for live in [".claude", ".pi", ".codex", ".gemini"] {
                let live_root = home.join(live);
                assert_ne!(
                    root, &live_root,
                    "{label} root resolved to the live {live_root:?}; \
                     the smoke test must use the synthetic fixture tree"
                );
            }
        }
    }
}

/// The fixture roots must all exist on disk; if any is missing this
/// surfaces a clear "fixture drift" failure rather than a confusing
/// "0 events" recap.
fn assert_tree_present(roots: &RecapRoots) {
    let entries = [
        ("claude-code", &roots.claude_code),
        ("codex", &roots.codex),
        ("pi-session", &roots.pi_sessions),
        ("pi-observability", &roots.pi_observability),
        ("agy", &roots.agy),
        ("harness-deck", &roots.harness_deck),
        ("beads", &roots.beads),
    ];
    for (label, path) in entries {
        assert!(
            path.is_dir(),
            "synthetic fixture tree missing the {label} root: {}",
            path.display()
        );
    }
    // Spot-check that at least one known fixture file is present in each
    // root — guards against accidental rename of a fixture filename that
    // would still pass the directory check but break discovery.
    let spot_checks = [
        (roots.claude_code.as_path(), "parent.jsonl"),
        (roots.codex.as_path(), "session.jsonl"),
        (roots.pi_sessions.as_path(), "session.jsonl"),
        (roots.pi_observability.as_path(), "session.jsonl"),
        (roots.agy.as_path(), "cli-20260701_185852.log"),
        (
            roots.harness_deck.as_path(),
            "hindsight-fixture/run-20260701/report.json",
        ),
        (
            roots.beads.as_path(),
            "hindsight-fixture/.beads/interactions.jsonl",
        ),
    ];
    for (root, file_name) in spot_checks {
        let path = root.join(file_name);
        assert!(
            path.is_file(),
            "expected fixture file missing: {}",
            path.display()
        );
    }
}
