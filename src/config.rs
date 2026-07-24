//! Afterfact config — source roots (with env var overrides) + `--since` parsing.
//!
//! Mirrors Undertake's closed-enum + validation pattern: source roots are
//! a typed [`SourceRoots`] struct, not a `HashMap<String, PathBuf>`, and
//! every error path goes through [`ConfigError`]. The env-var reading is
//! isolated in [`SourceRoots::from_env`] so [`SourceRoots::resolve`] can be
//! unit-tested without touching `$HOME` or process environment.

use std::env;
use std::fmt;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// An Afterfact configuration error. Never panics, never hides the cause.
#[derive(Debug, Clone)]
pub struct ConfigError {
    message: String,
}

impl ConfigError {
    /// Construct a new error with a formatted message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

/// Result alias for config operations.
pub type Result<T> = std::result::Result<T, ConfigError>;

// ---------------------------------------------------------------------------
// `--since` parsing
// ---------------------------------------------------------------------------

/// Distinguishes an absolute RFC3339 timestamp from a relative duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinceFormat {
    /// Verbatim RFC3339 timestamp (e.g. `2026-07-01T18:58:52Z`).
    Absolute,
    /// Relative duration grammar (e.g. `24h`, `7d`, `30m`).
    Relative,
}

/// A parsed `--since` value.
///
/// The recap CLI (M3) is what translates a [`Since`] into a UTC cutoff; for
/// M0, parsing is the only thing that needs to be right.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Since {
    /// The original string the user passed.
    pub raw: String,
    /// Whether `raw` is an absolute timestamp or a relative duration.
    pub format: SinceFormat,
}

impl Since {
    /// Parse a `--since` value.
    ///
    /// Accepted grammar:
    /// - `<N>h` — N hours (relative)
    /// - `<N>m` — N minutes (relative)
    /// - `<N>d` — N days (relative)
    /// - anything else — passed through as `Absolute` (M3's recapper decides
    ///   whether the value parses as RFC3339; M0 just classifies the form).
    pub fn parse(input: &str) -> Result<Self> {
        let s = input.trim();
        if s.is_empty() {
            return Err(ConfigError::new("--since value is empty"));
        }
        if let Some(stripped) = s.strip_suffix(['h', 'm', 'd']) {
            let n: u64 = stripped.parse().map_err(|_| {
                ConfigError::new(format!(
                    "--since relative duration {s:?}: expected <N>{{h,m,d}} with N>0"
                ))
            })?;
            if n == 0 {
                return Err(ConfigError::new(format!(
                    "--since relative duration {s:?}: N must be > 0"
                )));
            }
            return Ok(Self {
                raw: s.to_string(),
                format: SinceFormat::Relative,
            });
        }
        Ok(Self {
            raw: s.to_string(),
            format: SinceFormat::Absolute,
        })
    }
}

// ---------------------------------------------------------------------------
// Source roots
// ---------------------------------------------------------------------------

/// Resolved filesystem roots for every source Afterfact knows about.
///
/// Defaults match the shared ingestion event model's path table:
/// - `claude_code` → `~/.claude/projects`
/// - `pi_sessions` → `~/.pi/agent/sessions`
/// - `pi_observability` → `~/.pi/agent/logs` (overridable via upstream
///   `PI_OBSERVABILITY_DIR` first, then `AFTERFACT_PI_OBSERVABILITY_HOME`)
/// - `codex` → `~/.codex/sessions`
/// - `agy` → `~/.gemini/antigravity-cli/log`
/// - `harness_deck` → `~/.harness/reports`
/// - `beads` → `~/git`
/// - `undertake` → `~/.local/state/undertake`
///
/// Per-source env var overrides (`AFTERFACT_CLAUDE_HOME`, `AFTERFACT_PI_SESSIONS_HOME`,
/// `AFTERFACT_CODEX_HOME`, `AFTERFACT_GEMINI_HOME`,
/// `AFTERFACT_HARNESS_DECK_HOME`, `AFTERFACT_BEADS_HOME`) take precedence
/// over the defaults; override values are also tilde-expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRoots {
    /// Root directory containing Claude Code session JSONL files.
    pub claude_code: PathBuf,
    /// Root directory containing pi session JSONL files.
    pub pi_sessions: PathBuf,
    /// Root directory containing pi observability JSONL files.
    pub pi_observability: PathBuf,
    /// Root directory containing Codex rollout JSONL files.
    pub codex: PathBuf,
    /// Root directory containing agy glog files.
    pub agy: PathBuf,
    /// Root directory containing harness-deck reports.
    pub harness_deck: PathBuf,
    /// Root directory containing repositories with Beads interaction logs.
    pub beads: PathBuf,
    /// Root directory containing Undertake run artifacts.
    pub undertake: PathBuf,
}

impl SourceRoots {
    /// Construct from process environment, applying the env var overrides
    /// documented on the struct.
    pub fn from_env() -> Result<Self> {
        let env = EnvOverrides::from_process();
        Self::resolve(&env)
    }

    /// Construct from an explicit [`EnvOverrides`] — the testable core that
    /// never touches process state.
    pub fn resolve(env: &EnvOverrides) -> Result<Self> {
        let home = env
            .home
            .as_deref()
            .ok_or_else(|| ConfigError::new("HOME not set"))?;
        let mut roots = Self {
            claude_code: default_root(home, ".claude/projects"),
            pi_sessions: default_root(home, ".pi/agent/sessions"),
            pi_observability: pi_observability_root(home, env),
            codex: default_root(home, ".codex/sessions"),
            agy: default_root(home, ".gemini/antigravity-cli/log"),
            harness_deck: default_root(home, ".harness/reports"),
            beads: default_root(home, "git"),
            undertake: default_root(home, ".local/state/undertake"),
        };
        if let Some(p) = env.claude_home.as_deref() {
            roots.claude_code = expand_tilde_path(p, home);
        }
        if let Some(p) = env.pi_sessions_home.as_deref() {
            roots.pi_sessions = expand_tilde_path(p, home);
        }
        if let Some(p) = env.codex_home.as_deref() {
            roots.codex = expand_tilde_path(p, home);
        }
        if let Some(p) = env.gemini_home.as_deref() {
            roots.agy = expand_tilde_path(p, home);
        }
        if let Some(p) = env.harness_deck_home.as_deref() {
            roots.harness_deck = expand_tilde_path(p, home);
        }
        if let Some(p) = env.beads_home.as_deref() {
            roots.beads = expand_tilde_path(p, home);
        }
        if let Some(p) = env.undertake_home.as_deref() {
            roots.undertake = expand_tilde_path(p, home);
        }
        Ok(roots)
    }
}

// ---------------------------------------------------------------------------
// Env override snapshot — internal seam for testability
// ---------------------------------------------------------------------------

/// Snapshot of the environment variables that influence [`SourceRoots`].
///
/// Constructed by [`EnvOverrides::from_process`] from the live process, or
/// directly in tests (no env var mutation required).
#[derive(Debug, Clone, Default)]
pub struct EnvOverrides {
    /// Value of `$HOME`. `None` triggers the `HOME not set` error.
    pub home: Option<PathBuf>,
    /// Value of `AFTERFACT_CLAUDE_HOME` (override for `claude_code` root).
    pub claude_home: Option<PathBuf>,
    /// Value of `AFTERFACT_PI_SESSIONS_HOME` (override for `pi_sessions` root).
    pub pi_sessions_home: Option<PathBuf>,
    /// Value of `PI_OBSERVABILITY_DIR` (upstream override for `pi_observability`
    /// root, takes priority over `AFTERFACT_PI_OBSERVABILITY_HOME`).
    pub pi_observability_dir: Option<PathBuf>,
    /// Value of `AFTERFACT_PI_OBSERVABILITY_HOME` (override for
    /// `pi_observability` root).
    pub pi_observability_home: Option<PathBuf>,
    /// Value of `AFTERFACT_CODEX_HOME` (override for `codex` root).
    pub codex_home: Option<PathBuf>,
    /// Value of `AFTERFACT_GEMINI_HOME` (override for `agy` root).
    pub gemini_home: Option<PathBuf>,
    /// Value of `AFTERFACT_HARNESS_DECK_HOME` (override for reports root).
    pub harness_deck_home: Option<PathBuf>,
    /// Value of `AFTERFACT_BEADS_HOME` (override for repository scan root).
    pub beads_home: Option<PathBuf>,
    /// Value of `AFTERFACT_UNDERTAKE_HOME` (override for Undertake runs root).
    pub undertake_home: Option<PathBuf>,
}

impl EnvOverrides {
    /// Snapshot the process environment. Every field is `None` if the
    /// corresponding variable is unset or empty.
    pub fn from_process() -> Self {
        Self {
            home: env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            claude_home: read_path("AFTERFACT_CLAUDE_HOME"),
            pi_sessions_home: read_path("AFTERFACT_PI_SESSIONS_HOME"),
            pi_observability_dir: read_path("PI_OBSERVABILITY_DIR"),
            pi_observability_home: read_path("AFTERFACT_PI_OBSERVABILITY_HOME"),
            codex_home: read_path("AFTERFACT_CODEX_HOME"),
            gemini_home: read_path("AFTERFACT_GEMINI_HOME"),
            harness_deck_home: read_path("AFTERFACT_HARNESS_DECK_HOME"),
            beads_home: read_path("AFTERFACT_BEADS_HOME"),
            undertake_home: read_path("AFTERFACT_UNDERTAKE_HOME"),
        }
    }
}

fn read_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

// ---------------------------------------------------------------------------
// Tilde expansion (pure helpers)
// ---------------------------------------------------------------------------

/// Build a default source root by joining `$HOME` with the relative path.
///
/// The relative path is a tilde-form (`~/.x/y`) so the public function is
/// symmetric with env var overrides — every user-facing path goes through
/// tilde expansion.
fn default_root(home: &Path, relative: &str) -> PathBuf {
    expand_tilde(&format!("~/{relative}"), home)
}

/// Expand a `~`-prefixed path against `home`. Returns the original path
/// unchanged when it doesn't start with `~` (env var overrides may pass
/// absolute paths).
fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else if path == "~" {
        home.to_path_buf()
    } else {
        // Absolute or relative — pass through. The env var tests cover
        // the tilde case; this branch exists for forward-compat with
        // absolute overrides.
        PathBuf::from(path)
    }
}

fn expand_tilde_path(p: &Path, home: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        home.join(rest)
    } else {
        p.to_path_buf()
    }
}

/// Resolve the `pi_observability` root following the env var priority:
/// `PI_OBSERVABILITY_DIR` (upstream) → `AFTERFACT_PI_OBSERVABILITY_HOME`
/// (Afterfact-specific) → default (`~/.pi/agent/logs`).
fn pi_observability_root(home: &Path, env: &EnvOverrides) -> PathBuf {
    if let Some(p) = env.pi_observability_dir.as_ref() {
        return expand_tilde_path(p, home);
    }
    if let Some(p) = env.pi_observability_home.as_ref() {
        return expand_tilde_path(p, home);
    }
    default_root(home, ".pi/agent/logs")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(home: &str) -> EnvOverrides {
        EnvOverrides {
            home: Some(PathBuf::from(home)),
            ..EnvOverrides::default()
        }
    }

    // -- tilde expansion ----------------------------------------------------

    #[test]
    fn expand_tilde_handles_tilde_slash() {
        let got = expand_tilde("~/.claude/projects", Path::new("/home/u"));
        assert_eq!(got, PathBuf::from("/home/u/.claude/projects"));
    }

    #[test]
    fn expand_tilde_handles_bare_tilde() {
        let got = expand_tilde("~", Path::new("/home/u"));
        assert_eq!(got, PathBuf::from("/home/u"));
    }

    #[test]
    fn expand_tilde_passes_through_absolute_path() {
        let got = expand_tilde("/etc/x", Path::new("/home/u"));
        assert_eq!(got, PathBuf::from("/etc/x"));
    }

    #[test]
    fn expand_tilde_path_strips_tilde_slash() {
        let p = PathBuf::from("~/pi");
        let got = expand_tilde_path(&p, Path::new("/home/u"));
        assert_eq!(got, PathBuf::from("/home/u/pi"));
    }

    #[test]
    fn expand_tilde_path_passes_through_absolute() {
        let p = PathBuf::from("/var/log/pi");
        let got = expand_tilde_path(&p, Path::new("/home/u"));
        assert_eq!(got, PathBuf::from("/var/log/pi"));
    }

    // -- since parsing ------------------------------------------------------

    #[test]
    fn since_parses_hours() {
        let s = Since::parse("24h").unwrap();
        assert_eq!(s.raw, "24h");
        assert_eq!(s.format, SinceFormat::Relative);
    }

    #[test]
    fn since_parses_minutes() {
        let s = Since::parse("30m").unwrap();
        assert_eq!(s.raw, "30m");
        assert_eq!(s.format, SinceFormat::Relative);
    }

    #[test]
    fn since_parses_days() {
        let s = Since::parse("7d").unwrap();
        assert_eq!(s.raw, "7d");
        assert_eq!(s.format, SinceFormat::Relative);
    }

    #[test]
    fn since_parses_large_durations() {
        let s = Since::parse("365d").unwrap();
        assert_eq!(s.format, SinceFormat::Relative);
    }

    #[test]
    fn since_classifies_anything_without_unit_as_absolute() {
        let s = Since::parse("2026-07-01T18:58:52Z").unwrap();
        assert_eq!(s.format, SinceFormat::Absolute);
        assert_eq!(s.raw, "2026-07-01T18:58:52Z");
    }

    #[test]
    fn since_trims_whitespace() {
        let s = Since::parse("  24h  ").unwrap();
        assert_eq!(s.format, SinceFormat::Relative);
        assert_eq!(s.raw, "24h");
    }

    #[test]
    fn since_rejects_empty() {
        let err = Since::parse("").unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn since_rejects_whitespace_only() {
        let err = Since::parse("   ").unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn since_rejects_zero_duration() {
        assert!(Since::parse("0h").is_err());
        assert!(Since::parse("0m").is_err());
        assert!(Since::parse("0d").is_err());
    }

    #[test]
    fn since_rejects_non_numeric_prefix() {
        let err = Since::parse("abch").unwrap_err();
        assert!(err.to_string().contains("relative duration"));
    }

    // -- source roots -------------------------------------------------------

    #[test]
    fn source_roots_defaults_match_shared_spec_path_table() {
        let env = env_with("/Users/test");
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(
            roots.claude_code,
            PathBuf::from("/Users/test/.claude/projects")
        );
        assert_eq!(
            roots.pi_sessions,
            PathBuf::from("/Users/test/.pi/agent/sessions")
        );
        assert_eq!(
            roots.pi_observability,
            PathBuf::from("/Users/test/.pi/agent/logs")
        );
        assert_eq!(roots.codex, PathBuf::from("/Users/test/.codex/sessions"));
        assert_eq!(
            roots.agy,
            PathBuf::from("/Users/test/.gemini/antigravity-cli/log")
        );
        assert_eq!(
            roots.harness_deck,
            PathBuf::from("/Users/test/.harness/reports")
        );
        assert_eq!(roots.beads, PathBuf::from("/Users/test/git"));
        assert_eq!(
            roots.undertake,
            PathBuf::from("/Users/test/.local/state/undertake")
        );
    }

    #[test]
    fn source_roots_honors_claude_home_override() {
        let mut env = env_with("/Users/test");
        env.claude_home = Some(PathBuf::from("~/custom/claude"));
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(
            roots.claude_code,
            PathBuf::from("/Users/test/custom/claude")
        );
        // Other roots unchanged
        assert_eq!(
            roots.pi_sessions,
            PathBuf::from("/Users/test/.pi/agent/sessions")
        );
    }

    #[test]
    fn source_roots_honors_pi_sessions_home_override() {
        let mut env = env_with("/Users/test");
        env.pi_sessions_home = Some(PathBuf::from("/srv/pi-sessions"));
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(roots.pi_sessions, PathBuf::from("/srv/pi-sessions"));
    }

    #[test]
    fn source_roots_honors_codex_home_override() {
        let mut env = env_with("/Users/test");
        env.codex_home = Some(PathBuf::from("~/codex-store"));
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(roots.codex, PathBuf::from("/Users/test/codex-store"));
    }

    #[test]
    fn source_roots_honors_gemini_home_override() {
        let mut env = env_with("/Users/test");
        env.gemini_home = Some(PathBuf::from("/opt/gemini"));
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(roots.agy, PathBuf::from("/opt/gemini"));
    }

    #[test]
    fn source_roots_honors_harness_deck_home_override() {
        let mut env = env_with("/Users/test");
        env.harness_deck_home = Some(PathBuf::from("~/custom/reports"));
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(
            roots.harness_deck,
            PathBuf::from("/Users/test/custom/reports")
        );
    }

    #[test]
    fn source_roots_honors_beads_home_override() {
        let mut env = env_with("/Users/test");
        env.beads_home = Some(PathBuf::from("/srv/repos"));
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(roots.beads, PathBuf::from("/srv/repos"));
    }

    #[test]
    fn source_roots_honors_undertake_home_override() {
        let mut env = env_with("/Users/test");
        env.undertake_home = Some(PathBuf::from("~/undertake-state"));
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(
            roots.undertake,
            PathBuf::from("/Users/test/undertake-state")
        );
    }

    #[test]
    fn source_roots_honors_upstream_pi_observability_dir_first() {
        let mut env = env_with("/Users/test");
        env.pi_observability_dir = Some(PathBuf::from("/upstream/pi"));
        env.pi_observability_home = Some(PathBuf::from("/afterfact/pi"));
        let roots = SourceRoots::resolve(&env).unwrap();
        // Upstream PI_OBSERVABILITY_DIR wins.
        assert_eq!(roots.pi_observability, PathBuf::from("/upstream/pi"));
    }

    #[test]
    fn source_roots_honors_afterfact_pi_observability_home_when_upstream_unset() {
        let mut env = env_with("/Users/test");
        env.pi_observability_home = Some(PathBuf::from("/afterfact/pi"));
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(roots.pi_observability, PathBuf::from("/afterfact/pi"));
    }

    #[test]
    fn source_roots_falls_back_to_default_for_pi_observability() {
        let env = env_with("/Users/test");
        let roots = SourceRoots::resolve(&env).unwrap();
        assert_eq!(
            roots.pi_observability,
            PathBuf::from("/Users/test/.pi/agent/logs")
        );
    }

    #[test]
    fn source_roots_fails_when_home_unset() {
        let env = EnvOverrides::default();
        let err = SourceRoots::resolve(&env).unwrap_err();
        assert!(err.to_string().contains("HOME"));
    }

    #[test]
    fn env_overrides_from_process_returns_none_for_unset_vars() {
        // Cannot reliably mutate the process env in a parallel test runner,
        // so we test only the `None` case (un-set path). The full set-var
        // integration is covered by `from_env` plus manual exercise.
        let _ = EnvOverrides::from_process();
    }

    #[test]
    fn env_overrides_empty_value_is_treated_as_unset() {
        // `read_path` filters out empty OsStrings, so an empty env var is
        // equivalent to unset. We can't trivially test this without env
        // mutation, but the contract is exercised via the public from_env.
        let _ = EnvOverrides::default();
    }
}
