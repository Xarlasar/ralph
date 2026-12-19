//! Small helpers shared by every module: running external commands, and where
//! ralph keeps its on-disk state.

use anyhow::{Context, Result, bail};
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

/// Run a command to completion and return its trimmed stdout.
///
/// A non-zero exit becomes an `Err` carrying the command's stderr, so callers
/// can just use `?`. This is the one place ralph turns "a process failed" into
/// a Rust error.
pub fn run(cmd: &mut Command) -> Result<String> {
    // `get_program` / `get_args` let us describe the command in errors without
    // having to thread its name through every caller.
    let shown = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|s| s.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let out = cmd
        .output()
        .with_context(|| format!("could not start `{shown}`"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Keep the first line: gh and git put the useful part there, and the
        // message has to fit in a TUI status line.
        let first = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        bail!("`{shown}` failed: {}", first.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `git -C <dir> <args...>`
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    run(Command::new("git").arg("-C").arg(dir).args(args))
}

/// `$XDG_STATE_HOME/ralph` (default `~/.local/state/ralph`): hook scripts and
/// worktrees live here, outside the repository, so they never show up in
/// `git status` and never need a .gitignore entry.
pub fn state_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME").context("$HOME is not set")?)
            .join(".local/state"),
    };
    Ok(base.join("ralph"))
}

/// The first sentence of `s`, cut to at most `max` characters (with "…").
/// Counts `char`s, not bytes: slicing a `str` mid-character would panic.
pub fn headline(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    let sentence = match line.find(". ") {
        Some(end) => &line[..=end],
        None => line,
    };
    if sentence.chars().count() <= max {
        return sentence.trim_end_matches('.').to_string();
    }
    let cut: String = sentence.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// 75s -> "1m15s", 3725s -> "1h02m": compact enough for a list row.
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(format_duration(Duration::from_secs(5)), "5s");
        assert_eq!(format_duration(Duration::from_secs(75)), "1m15s");
        assert_eq!(format_duration(Duration::from_secs(3725)), "1h02m");
    }

    #[test]
    fn headlines() {
        assert_eq!(headline("Fixed it. Then more.", 40), "Fixed it");
        assert_eq!(headline("héllo wörld", 6), "héllo…");
    }
}
