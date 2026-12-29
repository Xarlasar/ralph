//! One isolated checkout per run, via `git worktree`.
//!
//! A worktree is a second working directory attached to the same repository:
//! same objects and branches, separate files and HEAD. The agent works in
//! one, so it never touches the checkout you have open, and it starts on its
//! own branch, so it never starts on main.

use crate::{project::Project, util};
use anyhow::{Result, bail};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    /// What the branch was created from; used to tell whether the run
    /// committed anything.
    pub base: String,
    /// Kept between runs (local mode) instead of removed after each one.
    pub persistent: bool,
}

/// `~/.local/state/ralph/worktrees/home-wiz-repos-foo`: one folder per repo.
fn base_dir(project: &Project) -> Result<PathBuf> {
    let slug = project
        .root
        .to_string_lossy()
        .trim_matches('/')
        .replace('/', "-");
    Ok(util::state_dir()?.join("worktrees").join(slug))
}

/// GitHub mode: a fresh `ralph/issue-<n>` branch from the remote default
/// branch.
pub fn for_issue(project: &Project, default_branch: &str, issue: u64) -> Result<Worktree> {
    let root = &project.root;
    let branch = format!("ralph/issue-{issue}");
    let path = base_dir(project)?.join(format!("issue-{issue}"));
    let base = format!("origin/{default_branch}");

    clear(root, &path)?;

    util::git(root, &["fetch", "--quiet", "origin", default_branch])?;
    // -B: create the branch, or reset it if an earlier attempt left one.
    util::git(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-B",
            &branch,
            &path.to_string_lossy(),
            &base,
        ],
    )?;
    Ok(Worktree {
        path,
        branch,
        base,
        persistent: false,
    })
}

/// Reviewer role: the pull request's own branch, as it is on GitHub.
pub fn for_pr(project: &Project, branch: &str, pr: u64) -> Result<Worktree> {
    let root = &project.root;
    let path = base_dir(project)?.join(format!("review-{pr}"));
    let base = format!("origin/{branch}");
    clear(root, &path)?;

    // -B below resets the local branch, so make sure it holds nothing that
    // was never pushed (work of yours, or of a run that was killed).
    let local = format!("refs/heads/{branch}");
    if util::git(root, &["rev-parse", "--verify", "--quiet", &local]).is_ok() {
        let range = format!("{base}..{local}");
        if util::git(root, &["rev-list", "--count", &range])? != "0" {
            bail!("local branch {branch} has commits that aren't on GitHub");
        }
    }
    util::git(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-B",
            branch,
            &path.to_string_lossy(),
            &base,
        ],
    )?;
    Ok(Worktree {
        path,
        branch: branch.to_string(),
        base,
        persistent: false,
    })
}

/// Forget worktrees whose folders are gone, then clear a leftover at `path`
/// from a crashed run. Anything it had committed is still on its branch.
fn clear(root: &Path, path: &Path) -> Result<()> {
    util::git(root, &["worktree", "prune"])?;
    if path.exists() {
        let p = path.to_string_lossy();
        if util::git(root, &["worktree", "remove", "--force", &p]).is_err() {
            fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

/// Local mode: one long-lived `ralph/local` branch. The tracker (e.g. a
/// TODO.md) is updated on this branch, so the next run has to see the
/// previous run's commits.
pub fn local(project: &Project) -> Result<Worktree> {
    let root = &project.root;
    let branch = "ralph/local".to_string();
    let path = base_dir(project)?.join("local");
    util::git(root, &["worktree", "prune"])?;

    if !path.join(".git").exists() {
        let p = path.to_string_lossy();
        let exists = util::git(
            root,
            &["rev-parse", "--verify", "--quiet", "refs/heads/ralph/local"],
        )
        .is_ok();
        if exists {
            util::git(root, &["worktree", "add", "--quiet", &p, &branch])?;
        } else {
            util::git(
                root,
                &["worktree", "add", "--quiet", "-b", &branch, &p, "HEAD"],
            )?;
        }
    }
    let base = util::git(root, &["rev-parse", "HEAD"])?;
    Ok(Worktree {
        path,
        branch,
        base,
        persistent: true,
    })
}

impl Worktree {
    /// Where the agent starts: the same subfolder ralph was opened in, if
    /// the branch has it.
    pub fn agent_cwd(&self, subdir: &Path) -> PathBuf {
        // Joining an empty path would add a trailing slash, hence the check.
        let dir = self.path.join(subdir);
        if !subdir.as_os_str().is_empty() && dir.is_dir() {
            dir
        } else {
            self.path.clone()
        }
    }

    /// After a run: remove the worktree (unless persistent or dirty), and
    /// delete the branch if the run produced nothing worth keeping.
    /// Returns a note for the TUI, or an empty string.
    pub fn cleanup(&self, project: &Project, keep_branch: bool) -> Result<String> {
        if self.persistent {
            return Ok(String::new());
        }
        let root = &project.root;
        let dirty = !util::git(&self.path, &["status", "--porcelain"])?.is_empty();
        if dirty {
            return Ok(format!(
                "left worktree with uncommitted changes at {}",
                self.path.display()
            ));
        }
        util::git(root, &["worktree", "remove", &self.path.to_string_lossy()])?;

        let range = format!("{}..{}", self.base, self.branch);
        let ahead: u32 = util::git(root, &["rev-list", "--count", &range])?
            .parse()
            .unwrap_or(0);
        if keep_branch || ahead > 0 {
            return Ok(if ahead > 0 && !keep_branch {
                format!("kept branch {} ({ahead} commits)", self.branch)
            } else {
                String::new()
            });
        }
        util::git(root, &["branch", "-q", "-D", &self.branch])?;
        Ok(String::new())
    }

    /// Projects using direnv/devenv only load their environment in a folder
    /// that's been `direnv allow`ed, and a new worktree hasn't been. Allow it
    /// (it's your own repo's .envrc) so `direnv exec` works for the agent.
    pub fn allow_direnv(dir: &Path) {
        if dir.join(".envrc").exists() {
            // Best-effort: no direnv installed just means no dev environment.
            let _ = Command::new("direnv").arg("allow").arg(dir).output();
        }
    }
}
