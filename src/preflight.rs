//! Before the loop starts: decide where state lives between runs, or abort.
//!
//! 1. GitHub, if `gh` finds a repo for this folder *and* it has every
//!    `ralph:*` label. The labels are the opt-in.
//! 2. Otherwise, a tracker named in RALPH.md, AGENTS.md or CLAUDE.md
//!    (a TODO.md, a Notion database, ...).
//! 3. Otherwise, abort: with nowhere to save state, every run would start from
//!    scratch and redo the same work.

use crate::{agent, github, project::Project, prompt};
use anyhow::{Result, bail};

pub enum Mode {
    GitHub(github::Repo),
    Local { tracker: String },
}

impl Mode {
    pub fn describe(&self) -> String {
        match self {
            Mode::GitHub(repo) => format!("GitHub · {}", repo.name),
            Mode::Local { tracker } => {
                format!("local tracker · {}", crate::util::headline(tracker, 70))
            }
        }
    }
}

pub fn decide(project: &Project, agent: &agent::Config) -> Result<Mode> {
    // Each failure becomes a reason string, so the abort message can explain
    // why GitHub wasn't used as well as why the fallback failed.
    let why_not_github = match github::detect(&project.cwd) {
        Err(e) => format!("no GitHub repository found ({e:#})"),
        Ok(repo) => match github::missing_labels(&project.cwd, &repo, &github::LABELS) {
            Ok(missing) if missing.is_empty() => return Ok(Mode::GitHub(repo)),
            Ok(missing) => format!(
                "{} lacks the label(s) {} (create them with `ralph init-labels`)",
                repo.name,
                missing.join(", ")
            ),
            Err(e) => format!("couldn't list {}'s labels ({e:#})", repo.name),
        },
    };
    eprintln!("ralph: not using GitHub: {why_not_github}");

    if project.instructions.is_empty() {
        bail!(
            "no RALPH.md, AGENTS.md or CLAUDE.md in {} to say where to track progress, \
             so there's nowhere to keep state between runs",
            project.cwd.display()
        );
    }
    eprintln!(
        "ralph: asking the agent whether {} names a task tracker…",
        project.instruction_names()
    );
    match agent::find_tracker(agent, &project.cwd, &prompt::tracker_question(project))? {
        Some(tracker) => Ok(Mode::Local { tracker }),
        None => bail!(
            "the instructions ({}) don't name anywhere to track progress (e.g. a TODO.md or a Notion \
             database), so there's nowhere to keep state between runs. Add one, or set \
             up GitHub issues with `ralph init-labels`",
            project.instruction_names()
        ),
    }
}
