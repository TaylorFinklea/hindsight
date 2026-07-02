//! Hindsight — fleet flight recorder.
//!
//! Thin binary: hand the raw args (sans binary name) to the library
//! `cli::run` and propagate its exit code.

mod cli;
mod config;
mod deck;

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    cli::run(args)
}
