//! Hand-rolled subcommand parsing and exit-code convention.
//!
//! Mirror of `harness-conductor/src/cli.rs` — no `clap`, no `getopts`.
//! Exit codes: 0 ok (only the expected ledger/scope gaps), 1 recap discovered
//! dynamic gaps/parse failures, 2 usage/config error. The recap subcommand
//! discovers + parses the wired sources, writes a harness-deck report, and
//! prints its path.

use std::process::ExitCode;
use std::time::SystemTime;

use crate::config::{self, Since};
use hindsight::gaps::GapCode;
use hindsight::recap::RecapRoots;

const USAGE: &str = "usage: hindsight [--version] recap --since <RFC3339|24h|7d>";

/// Top-level entry point invoked from `main.rs` with `args` already having
/// the binary name stripped.
pub fn run(args: Vec<String>) -> ExitCode {
    let mut it = args.into_iter();
    match it.next().as_deref() {
        None => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Some("--version") => {
            println!("hindsight {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("recap") => run_recap(&mut it),
        Some(cmd) => {
            eprintln!("unknown subcommand: {cmd}");
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run_recap(it: &mut std::vec::IntoIter<String>) -> ExitCode {
    let mut since_raw: Option<String> = None;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--since" => {
                let Some(v) = it.next() else {
                    eprintln!("--since requires a value");
                    return ExitCode::from(2);
                };
                since_raw = Some(v);
            }
            other => {
                eprintln!("unknown argument: {other}");
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(raw) = since_raw else {
        eprintln!("recap: --since <value> is required");
        return ExitCode::from(2);
    };
    let since = match Since::parse(&raw) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("recap: invalid --since {raw:?}: {e}");
            return ExitCode::from(2);
        }
    };
    let roots = match config::SourceRoots::from_env() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("recap: config error: {e}");
            return ExitCode::from(2);
        }
    };
    let recap_roots = RecapRoots {
        claude_code: roots.claude_code,
        codex: roots.codex,
        pi_sessions: roots.pi_sessions,
        pi_observability: roots.pi_observability,
    };

    let now = SystemTime::now();
    let recap = match hindsight::recap::run(&recap_roots, &since.raw, now) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("recap: {e}");
            return ExitCode::from(2);
        }
    };

    let path = match crate::deck::publish(&recap, now) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("recap: failed to write report: {e}");
            return ExitCode::from(2);
        }
    };

    println!("hindsight: recap report written to {}", path.display());
    println!(
        "  {} events · {} commits · {} gaps (window: {})",
        recap.total_events,
        recap.commits.len(),
        recap.gaps.len(),
        recap.since,
    );

    let dynamic_count = recap
        .gaps
        .iter()
        .filter(|g| is_dynamic_gap(g.code))
        .count();
    if dynamic_count > 0 {
        eprintln!(
            "recap: {dynamic_count} dynamic gap(s) discovered — see the report's coverage-gaps section"
        );
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// A gap discovered live during this run (not the always-present fixed ledger
/// or the M4 not-wired scope gap) — the signal for exit code 1.
fn is_dynamic_gap(code: GapCode) -> bool {
    matches!(
        code,
        GapCode::MissingSourceRoot
            | GapCode::ParseFailure
            | GapCode::UnresolvedJoin
            | GapCode::UnreadableCommitFile
    )
}
