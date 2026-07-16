//! Per-source parsers — each module owns one row of the shared ingestion
//! event model's sources table. Concrete parsers are wired by milestone:
//! M1 (`claude_code`), M2a (`codex`), M2b (`pi`), M4 (`agy` + `guardian`),
//! and M5 (`harness_deck` + `beads`).

pub mod agy;
pub mod beads;
pub mod claude_code;
pub mod codex;
pub mod conductor;
pub mod guardian;
pub mod harness_deck;
pub mod pi;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DiscoveryResult {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) gaps: Vec<DiscoveryGap>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveryGap {
    pub(crate) path: PathBuf,
    pub(crate) reason: String,
}

pub(crate) fn read_dir_entries(
    path: &Path,
    gaps: &mut Vec<DiscoveryGap>,
) -> io::Result<Vec<PathBuf>> {
    Ok(collect_dir_entries(
        fs::read_dir(path)?.map(|entry| entry.map(|entry| entry.path())),
        path,
        gaps,
    ))
}

fn collect_dir_entries<I>(
    entries: I,
    path: &Path,
    gaps: &mut Vec<DiscoveryGap>,
) -> Vec<PathBuf>
where
    I: IntoIterator<Item = io::Result<PathBuf>>,
{
    let mut children = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => children.push(entry),
            Err(err) => gaps.push(DiscoveryGap {
                path: path.to_path_buf(),
                reason: format!("unreadable directory entry: {err}"),
            }),
        }
    }
    children
}

pub(crate) fn log_discovery_gaps(gaps: &[DiscoveryGap]) {
    for gap in gaps {
        eprintln!("discovery gap at {}: {}", gap.path.display(), gap.reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_dir_entries_skips_one_error_and_keeps_siblings() {
        let mut gaps = Vec::new();
        let children = collect_dir_entries(
            vec![
                Ok(PathBuf::from("readable.jsonl")),
                Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                Ok(PathBuf::from("another-readable.jsonl")),
            ],
            Path::new("source"),
            &mut gaps,
        );

        assert_eq!(
            children,
            vec![
                PathBuf::from("readable.jsonl"),
                PathBuf::from("another-readable.jsonl")
            ]
        );
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].path, PathBuf::from("source"));
        assert!(gaps[0].reason.contains("unreadable directory entry"));
    }
}
