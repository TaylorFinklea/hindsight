//! Hand-rolled subcommand parsing and exit-code convention.
//!
//! Mirror of `harness-conductor/src/cli.rs` — no `clap`, no `getopts`.
//! Exit codes: 0 ok, 1 recap had gaps/parse failures (unused in M0), 2
//! usage/config error. The recap subcommand is a M0 stub: it parses
//! `--since` and prints an acknowledgement; the real per-source dispatch
//! lands in M1–M3.

use std::process::ExitCode;

use crate::config::{self, Since};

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
    // Resolve source roots so any env-var misconfiguration is caught at the
    // top of the run (later milestones use the resolved roots to actually
    // scan the substrate). For M0, a successful resolve is the green light.
    match config::SourceRoots::from_env() {
        Ok(_roots) => {
            println!(
                "hindsight: recap configured (since={}, format={:?})",
                since.raw, since.format
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("recap: config error: {e}");
            ExitCode::from(2)
        }
    }
}
