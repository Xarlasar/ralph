//! The folder ralph was started in: its git repository and its instruction
//! files (RALPH.md, AGENTS.md, CLAUDE.md).

use crate::util::git;
use anyhow::{Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Instruction files ralph reads from the opened folder, in precedence order.
///
/// - RALPH.md: written for this loop specifically; overrides the others.
/// - AGENTS.md: the cross-tool convention. Claude Code doesn't load it on
///   its own, so ralph passes it along.
/// - CLAUDE.md: Claude Code loads it automatically when it is in the
///   worktree; ralph only passes it along when it isn't (see `prompt`).
pub const INSTRUCTION_FILES: [&str; 3] = ["RALPH.md", "AGENTS.md", "CLAUDE.md"];

pub struct InstructionFile {
    /// One of `INSTRUCTION_FILES`. `&'static str` because the names are
    /// compile-time constants: no allocation, and no lifetime to track.
    pub name: &'static str,
    pub content: String,
}

pub struct Project {
    /// Where ralph was started (the "opened folder").
    pub cwd: PathBuf,
    /// The git repository's top-level directory.
    pub root: PathBuf,
    /// `cwd` relative to `root`; the agent starts in the same subfolder of
    /// its worktree.
    pub subdir: PathBuf,
    /// Which of `INSTRUCTION_FILES` exist in `cwd`, in precedence order.
    pub instructions: Vec<InstructionFile>,
}

impl Project {
    pub fn discover() -> Result<Self> {
        let cwd = std::env::current_dir().context("can't read the current directory")?;
        let root = git(&cwd, &["rev-parse", "--show-toplevel"])
            .map(PathBuf::from)
            .context(
                "not inside a git repository: ralph runs the agent in a git worktree \
                 to keep it off your main branch",
            )?;
        let subdir = cwd
            .strip_prefix(&root)
            .unwrap_or(Path::new(""))
            .to_path_buf();

        // `filter_map` keeps the files that read successfully and drops the
        // rest. A missing file is the normal case here, not an error.
        let instructions = INSTRUCTION_FILES
            .into_iter()
            .filter_map(|name| {
                let content = fs::read_to_string(cwd.join(name)).ok()?;
                Some(InstructionFile { name, content })
            })
            .collect();

        Ok(Project {
            cwd,
            root,
            subdir,
            instructions,
        })
    }

    /// "RALPH.md, CLAUDE.md": for messages.
    pub fn instruction_names(&self) -> String {
        let names: Vec<_> = self.instructions.iter().map(|f| f.name).collect();
        names.join(", ")
    }
}
