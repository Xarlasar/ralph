//! Everything ralph tells the agent, and the verdict the agent must return.
//!
//! The split between the two prompts:
//! - the **system prompt addition** (`system`) holds the standing rules and
//!   the project's instruction files;
//! - the **user prompt** (`github_task` / `local_task`) holds this run's
//!   task.

use crate::{github::Issue, github::Repo, preflight::Mode, project::Project};
use serde::Deserialize;
use std::{fmt::Write, path::Path};

/// What the agent did. It returns one of these through `--json-schema`, and
/// the runner acts on it: labelling the issue, notifying you, stopping the
/// loop.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")] // NeedsInfo <-> "needs-info"
pub enum Outcome {
    Pr,
    NeedsInfo,
    NeedsInteractive,
    Skip,
    OutOfScope,
    Done,
    NoWork,
    Failed,
}

impl Outcome {
    pub fn describe(self) -> &'static str {
        match self {
            Outcome::Pr => "PR opened",
            Outcome::NeedsInfo => "needs info",
            Outcome::NeedsInteractive => "needs interactive",
            Outcome::Skip => "skipped",
            Outcome::OutOfScope => "outside the focus",
            Outcome::Done => "done",
            Outcome::NoWork => "no work left",
            Outcome::Failed => "failed",
        }
    }

    /// The issue label this outcome maps to, in GitHub mode.
    pub fn github_label(self) -> Option<&'static str> {
        match self {
            Outcome::Pr => Some("ralph:pr"),
            Outcome::NeedsInfo => Some("ralph:needs-info"),
            Outcome::NeedsInteractive => Some("ralph:needs-interactive"),
            Outcome::Skip => Some("ralph:skip"),
            // Out of scope is session-only: the issue isn't parked for later loops.
            Outcome::OutOfScope | Outcome::Done | Outcome::NoWork | Outcome::Failed => None,
        }
    }

    /// The project-board Status column this outcome moves the issue to, in
    /// GitHub mode. `None` leaves the status as it is.
    pub fn board_status(self) -> Option<&'static str> {
        match self {
            Outcome::Pr => Some("Ready for review"),
            Outcome::NeedsInfo => Some("In Progress"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Verdict {
    pub outcome: Outcome,
    pub summary: String,
    // The schema also asks for `pr_url`, which nudges the model to actually
    // open the PR. We don't read it: the runner asks GitHub instead of
    // trusting the claim. serde ignores JSON fields a struct doesn't declare.
}

/// JSON Schema handed to `claude --json-schema`. Claude Code makes the model
/// call a `StructuredOutput` tool matching it before the session ends, and
/// puts the result in the final event's `structured_output`.
pub const VERDICT_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "outcome": {
      "type": "string",
      "enum": ["pr", "needs-info", "needs-interactive", "skip", "out-of-scope", "done", "no-work", "failed"]
    },
    "summary": {
      "type": "string",
      "description": "One or two sentences for the human: what you did, or why not."
    },
    "pr_url": { "type": "string", "description": "The PR's URL, when outcome is pr." }
  },
  "required": ["outcome", "summary"],
  "additionalProperties": false
}"#;

/// Appended to Claude Code's system prompt for every run.
pub fn system(
    project: &Project,
    agent_cwd: &Path,
    branch: &str,
    mode: &Mode,
    focus: Option<&str>,
) -> String {
    let (state, push_rule) = match mode {
        Mode::GitHub(repo) => (
            format!("the GitHub issues and pull requests of {}", repo.name),
            format!(
                "Push only `{branch}` (`git push -u origin {branch}`); the hook rejects any other ref."
            ),
        ),
        Mode::Local { .. } => (
            "the project's task tracker (described in your task)".to_string(),
            format!(
                "Never push: the hook rejects every push. A human will review and merge `{branch}`."
            ),
        ),
    };

    // `write!` into a String (via `std::fmt::Write`) builds text the way
    // `format!` does, without a new allocation per piece. It only fails if
    // the target does, and a String never does, hence `.ok()`.
    let mut s = String::new();
    write!(
        s,
        "\n\n# Ralph loop\n\n\
         You are one iteration of an unattended \"Ralph loop\": a harness runs Claude Code \
         over and over, each time with a fresh context. You remember nothing from earlier \
         iterations; everything durable lives in {state}. Nobody is watching this session \
         and nobody can answer questions, so never ask for input. When you'd need a human, \
         triage instead, as your task describes.\n\n\
         ## Hard rules (git hooks enforce these; never work around them)\n\n\
         - You are in a dedicated git worktree at `{cwd}`, on branch `{branch}`. Commit \
         only to `{branch}`. Never check out, commit to, merge into, or push the default branch.\n\
         - {push_rule}\n\
         - Never force-push, never pass `--no-verify`, never change git config or hooks, \
         never merge pull requests.\n\
         - Do exactly one task, then stop and return your verdict as structured output.\n\
         - Keep changes focused on the task, and follow the project instructions below for \
         style, tests and commit conventions.\n\
         - If the project has an `.envrc` (direnv/devenv), run its tooling through \
         `direnv exec . <command>` so the dev environment is loaded.\n",
        cwd = agent_cwd.display(),
    )
    .ok();

    if !project.instructions.is_empty() {
        s.push_str(
            "\n## Project instructions\n\n\
             These come from the folder the loop was started in. RALPH.md, if present, was \
             written for this loop specifically: where it conflicts with the others, it wins.\n",
        );
    }
    for file in &project.instructions {
        // Claude Code already loads a CLAUDE.md that's in the worktree;
        // only include ours if it's missing there or differs (uncommitted).
        if file.name == "CLAUDE.md" {
            let in_worktree = std::fs::read_to_string(agent_cwd.join("CLAUDE.md")).ok();
            if in_worktree.as_deref() == Some(file.content.as_str()) {
                s.push_str("\n### CLAUDE.md\n\n(Loaded automatically from the worktree.)\n");
                continue;
            }
        }
        write!(s, "\n### {}\n\n{}\n", file.name, file.content.trim()).ok();
    }

    if let Some(focus) = focus {
        let outside = match mode {
            Mode::GitHub(_) => {
                "If your issue falls outside it, change nothing, don't comment, and return \
                 `out-of-scope`."
            }
            Mode::Local { .. } => {
                "Pick only tasks within it; if none is left, change nothing and return `no-work`."
            }
        };
        write!(
            s,
            "\n## Focus for this session\n\n\
             The human running the loop gave these instructions for this session. They take \
             precedence over the project instructions above. {outside}\n\n{}\n",
            focus.trim()
        )
        .ok();
    }
    s
}

/// GitHub mode: the task is one issue.
pub fn github_task(repo: &Repo, issue: &Issue, branch: &str) -> String {
    let n = issue.number;
    let r = &repo.name;
    let base = &repo.default_branch;
    format!(
        "Your task this iteration is GitHub issue #{n} in {r}: \"{title}\".\n\n\
         Start with `gh issue view {n} --repo {r} --comments`. Then take exactly one of these paths:\n\n\
         1. **Implement it.** Make the change, run the project's checks and tests, commit to \
         `{branch}`, push with `git push -u origin {branch}`, and open a pull request with \
         `gh pr create --repo {r} --base {base} --head {branch}`. The body must include \
         `Closes #{n}` and say briefly what changed and how you verified it. \
         Verdict: `pr`, with `pr_url`.\n\
         2. **Needs information.** The issue is ambiguous or missing details only its author \
         can supply. Comment with specific questions. Verdict: `needs-info`.\n\
         3. **Needs an interactive session.** It's doable, but needs a human in the loop: \
         credentials, hardware, visual or manual checks, a design decision, or you tried and \
         couldn't get it working. Comment on why, and on what you learned or tried, so the \
         human starts ahead. Verdict: `needs-interactive`.\n\
         4. **Skip.** It isn't something an agent can do at all: not a code change, out of \
         scope, a duplicate, or already done. Comment with the reason. Verdict: `skip`.\n\n\
         **Follow-ups.** Don't fix work outside this issue, and don't leave it only in a PR \
         description. For each follow-up or unrelated problem you notice, first search all \
         open issues, whatever their milestone (`gh issue list --repo {r} --state open \
         --search ...`). If one already covers it, don't file another; comment on it only if \
         you have new context. Otherwise open one with `gh issue create --repo {r}`: give it \
         only labels the repo already has (`gh label list --repo {r}`), no `ralph:*` label and \
         no milestone, add it to the same project boards as #{n} (`--project <title>`; see \
         `gh issue view {n} --repo {r} --json projectItems`), and say in its body that it came \
         up while working on #{n}. List the follow-up issues in your PR or comment.\n\n\
         Comment with `gh issue comment {n} --repo {r} --body ...`, and begin every comment \
         with `**Ralph (automated):**`. Paths 2–4 always end with a comment, so the next run \
         and the human know why. Never open a PR for unfinished or failing work; take path 3 \
         instead. Don't add or remove `ralph:*` labels: the loop applies them from your verdict. \
         Use `failed` only if something outside the task broke (e.g. tooling) and you could \
         not comment.",
        title = issue.title,
    )
}

/// Local mode: the agent picks the task from the tracker.
pub fn local_task(tracker: &str, branch: &str) -> String {
    format!(
        "There's no GitHub issue tracking for this project. Its instructions say progress \
         is tracked here:\n\n{tracker}\n\n\
         1. Read the tracker and pick the single highest-priority unfinished task that isn't \
         marked `[ralph:needs-info]`, `[ralph:needs-interactive]` or `[ralph:skip]`. If none \
         is left, change nothing and return `no-work`.\n\
         2. Implement it, run the project's checks and tests, commit to `{branch}`, and mark \
         the task done in the tracker. Verdict: `done`.\n\
         3. If you can't finish it, annotate the task in the tracker with \
         `[ralph:needs-info]`, `[ralph:needs-interactive]` or `[ralph:skip]` and a one-line \
         reason, and return that verdict. The markers keep future iterations from retrying it.\n\n\
         If the tracker is a file in this repository, commit your edits to it on `{branch}` \
         too: that branch is where this loop keeps its state between iterations."
    )
}

/// Preflight question: do the instruction files say where to track progress?
pub fn tracker_question(project: &Project) -> String {
    let mut s = String::from(
        "Below are the instruction files of a software project. An autonomous coding loop \
         needs a place to track tasks and progress between runs, because GitHub issues aren't \
         available. Do these instructions say where tasks or progress are tracked? Examples: \
         a TODO.md or similar file, a Notion page or database, or another tool an agent could \
         read and update.\n\n\
         If they do, answer found=true and set `tracker` to a self-contained description of \
         it: where it is, how to read and update it, and the instruction text that says so. \
         If they don't, answer found=false with an empty tracker. Count only what the \
         instructions actually say, and don't guess.\n",
    );
    for file in &project.instructions {
        write!(s, "\n=== {} ===\n{}\n", file.name, file.content.trim()).ok();
    }
    s
}

pub const TRACKER_SCHEMA: &str = r#"{
  "type": "object",
  "properties": { "found": { "type": "boolean" }, "tracker": { "type": "string" } },
  "required": ["found", "tracker"],
  "additionalProperties": false
}"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_parses_kebab_case() {
        let v: Verdict =
            serde_json::from_str(r#"{"outcome":"needs-interactive","summary":"needs a GPU"}"#)
                .unwrap();
        assert_eq!(v.outcome, Outcome::NeedsInteractive);
        assert_eq!(v.outcome.github_label(), Some("ralph:needs-interactive"));
    }

    #[test]
    fn out_of_scope_parks_nothing() {
        let v: Verdict =
            serde_json::from_str(r#"{"outcome":"out-of-scope","summary":"not M3"}"#).unwrap();
        assert_eq!(v.outcome, Outcome::OutOfScope);
        assert_eq!(v.outcome.github_label(), None);
    }

    #[test]
    fn schema_is_valid_json() {
        serde_json::from_str::<serde_json::Value>(VERDICT_SCHEMA).unwrap();
        serde_json::from_str::<serde_json::Value>(TRACKER_SCHEMA).unwrap();
    }
}
