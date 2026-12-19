//! Git hooks that keep the agent on its own branch.
//!
//! How it works: git reads extra config from environment variables
//! (`GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_<n>`, `GIT_CONFIG_VALUE_<n>`, git
//! 2.31+), and those take precedence over the repository's config. ralph
//! sets `core.hooksPath` that way **only in the agent's environment**, which
//! the agent's shell commands inherit. Every `git commit` / `git push` the
//! agent runs then goes through our hooks, while your own terminal and your
//! repo's `.git/config` are untouched.
//!
//! This is a guardrail, not a sandbox: an agent determined to bypass it
//! could (e.g. `git -c core.hooksPath=...`). The real guarantee is GitHub
//! branch protection on your default branch, which is worth enabling.

use crate::{project::Project, util};
use anyhow::{Context, Result};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

// `include_str!` embeds the scripts into the binary at compile time, so the
// installed ralph is one self-contained file.
const PRE_COMMIT: &str = include_str!("hooks/pre-commit");
const PRE_PUSH: &str = include_str!("hooks/pre-push");
const PASSTHROUGH: &str = include_str!("hooks/passthrough");

/// Every other client-side hook git knows about; each gets the passthrough
/// script so the repository's own hooks keep running.
const OTHER_HOOKS: [&str; 13] = [
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "post-rewrite",
    "reference-transaction",
    "pre-auto-gc",
];

pub struct Guard {
    hooks_dir: PathBuf,
    /// Where the repository's own hooks live, so ours can chain to them.
    orig_hooks: PathBuf,
}

impl Guard {
    /// Write the hook scripts and work out where the repo's own hooks are.
    pub fn install(project: &Project) -> Result<Self> {
        let hooks_dir = util::state_dir()?.join("hooks");
        Self::install_at(project, hooks_dir)
    }

    fn install_at(project: &Project, hooks_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&hooks_dir)
            .with_context(|| format!("can't create {}", hooks_dir.display()))?;

        let scripts = [("pre-commit", PRE_COMMIT), ("pre-push", PRE_PUSH)]
            .into_iter()
            .chain(OTHER_HOOKS.map(|name| (name, PASSTHROUGH)));
        for (name, script) in scripts {
            let path = hooks_dir.join(name);
            fs::write(&path, script)?;
            // rwxr-xr-x: git silently ignores hooks that aren't executable.
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }

        // A repo-configured core.hooksPath wins over .git/hooks. Read it
        // before we override it. `--path-format=absolute` matters: the agent
        // runs in a different directory (its worktree).
        let orig_hooks = match util::git(&project.root, &["config", "--get", "core.hooksPath"]) {
            Ok(path) if !path.is_empty() => project.root.join(path),
            _ => PathBuf::from(util::git(
                &project.root,
                &["rev-parse", "--path-format=absolute", "--git-path", "hooks"],
            )?),
        };

        Ok(Guard {
            hooks_dir,
            orig_hooks,
        })
    }

    /// Environment variables for one agent run.
    pub fn env(&self, branch: &str, allow_push: bool) -> Vec<(String, String)> {
        let pairs = [
            ("GIT_CONFIG_COUNT", "1".to_string()),
            ("GIT_CONFIG_KEY_0", "core.hooksPath".to_string()),
            ("GIT_CONFIG_VALUE_0", self.hooks_dir.display().to_string()),
            ("RALPH_BRANCH", branch.to_string()),
            (
                "RALPH_ALLOW_PUSH",
                if allow_push { "1" } else { "0" }.to_string(),
            ),
            ("RALPH_ORIG_HOOKS", self.orig_hooks.display().to_string()),
        ];
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }
}

#[cfg(test)]
mod tests {
    //! These tests run real git against a throwaway repository: the hooks are
    //! the safety guarantee, so they're worth testing end to end.
    use super::*;
    use std::{path::Path, process::Command};

    fn git_ok(dir: &Path, env: &[(String, String)], args: &[&str]) -> bool {
        Command::new("git")
            .current_dir(dir)
            .args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap()
            .status
            .success()
    }

    #[test]
    fn commits_only_on_the_run_branch() {
        let tmp = std::env::temp_dir().join(format!("ralph-guard-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        fs::create_dir_all(&repo).unwrap();
        assert!(git_ok(&repo, &[], &["init", "-q", "-b", "main"]));
        assert!(git_ok(
            &repo,
            &[],
            &["commit", "-q", "--allow-empty", "-m", "init"]
        ));

        let project = Project {
            cwd: repo.clone(),
            root: repo.clone(),
            subdir: PathBuf::new(),
            instructions: vec![],
        };
        let guard = Guard::install_at(&project, tmp.join("hooks")).unwrap();
        let env = guard.env("ralph/issue-1", false);

        // On main: rejected.
        assert!(!git_ok(
            &repo,
            &env,
            &["commit", "-q", "--allow-empty", "-m", "x"]
        ));
        // On the run branch: allowed.
        assert!(git_ok(
            &repo,
            &env,
            &["switch", "-q", "-c", "ralph/issue-1"]
        ));
        assert!(git_ok(
            &repo,
            &env,
            &["commit", "-q", "--allow-empty", "-m", "y"]
        ));
        // Without ralph's environment, the hooks don't apply at all.
        assert!(git_ok(&repo, &[], &["switch", "-q", "main"]));
        assert!(git_ok(
            &repo,
            &[],
            &["commit", "-q", "--allow-empty", "-m", "z"]
        ));

        fs::remove_dir_all(&tmp).unwrap();
    }
}
