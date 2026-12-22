//! The loop itself. It runs on a background thread and talks to the TUI
//! only through messages:
//!
//! ```text
//!   runner thread ── Event (mpsc channel) ──▶ UI thread
//!   runner thread ◀── Controls (atomic flags) ── UI thread
//! ```
//!
//! A channel suits the event stream: ordered, and the receiver drains it
//! whenever it's ready. Atomics suit controls: the runner only checks
//! "has stop been requested?", and an `AtomicBool` answers that without a
//! lock.

use crate::{
    agent, github,
    guard::Guard,
    notify,
    preflight::Mode,
    project::Project,
    prompt::{self, Outcome, Verdict},
    stream::Entry,
    worktree::{self, Worktree},
};
use anyhow::Result;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc::Sender,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// Messages from the loop to the TUI. Entries always belong to the newest run.
pub enum Event {
    Status(String),
    RunStarted {
        title: String,
        branch: String,
        worktree: PathBuf,
        pid: u32,
    },
    Entry(Entry),
    RunFinished {
        /// Replaces the run's title, once the agent has said what it did.
        title: Option<String>,
        outcome: Outcome,
        summary: String,
        note: String,
        cost: Option<f64>,
    },
    LoopEnded(String),
}

/// Requests from the TUI. `Default` makes them all `false`.
#[derive(Default)]
pub struct Controls {
    /// Finish the current run, then end the loop.
    pub stop_after_current: AtomicBool,
    /// Kill the current run; the loop goes on to the next task.
    pub kill_current: AtomicBool,
    /// Kill the current run and end the loop.
    pub quit: AtomicBool,
}

pub struct Runner {
    pub project: Project,
    pub mode: Mode,
    pub guard: Guard,
    pub agent: agent::Config,
    pub max_iterations: Option<u32>,
    pub focus: Option<String>,
    pub milestone: Option<String>,
    pub skip_status: Vec<String>,
    pub notify: bool,
}

/// Consecutive failed runs before the loop gives up, so a broken setup
/// (expired login, no network) doesn't burn through the whole backlog.
const MAX_FAILURES: u32 = 3;

impl Runner {
    /// Start the loop on its own thread. `self` is *moved* into the thread
    /// (`move ||`), so the thread owns the runner outright and needs no locks.
    pub fn spawn(self, tx: Sender<Event>, controls: Arc<Controls>) -> JoinHandle<()> {
        thread::spawn(move || {
            let reason = match self.run(&tx, &controls) {
                Ok(reason) => reason,
                Err(e) => format!("error: {e:#}"),
            };
            self.notify(&tx, "Ralph loop ended", &reason);
            // The receiver may already be gone if the TUI exited; that's fine.
            let _ = tx.send(Event::LoopEnded(reason));
        })
    }

    fn run(&self, tx: &Sender<Event>, controls: &Controls) -> Result<String> {
        // Issues tried this session, so a run that failed without labelling
        // its issue doesn't get the same issue again next iteration.
        let mut tried = HashSet::new();
        let mut failures = 0;

        for iteration in 1.. {
            if controls.quit.load(SeqCst) {
                return Ok("quit".into());
            }
            if controls.stop_after_current.load(SeqCst) {
                return Ok("stopped on request".into());
            }
            if self.max_iterations.is_some_and(|max| iteration > max) {
                return Ok(format!("reached the {}-iteration limit", iteration - 1));
            }

            let outcome = match &self.mode {
                Mode::GitHub(repo) => {
                    let _ = tx.send(Event::Status("checking issues…".into()));
                    let milestone = self.milestone.as_deref();
                    let issues =
                        github::open_issues(&self.project.cwd, repo, milestone, &self.skip_status)?;
                    let Some(issue) = github::pick_next(&issues, &tried).cloned() else {
                        // gh returns nothing for an unknown milestone, so name it
                        // here in case of a typo.
                        return Ok(match milestone {
                            Some(m) => format!("no eligible issues left in milestone \"{m}\""),
                            None => "no eligible issues left".into(),
                        });
                    };
                    tried.insert(issue.number);
                    self.github_iteration(tx, controls, repo, &issue)?
                }
                Mode::Local { tracker } => self.local_iteration(tx, controls, tracker)?,
            };

            match outcome {
                Outcome::NoWork => return Ok("no work left".into()),
                Outcome::Failed => {
                    failures += 1;
                    if failures >= MAX_FAILURES {
                        return Ok(format!("{MAX_FAILURES} failed runs in a row"));
                    }
                }
                _ => failures = 0,
            }
        }
        unreachable!("`1..` never ends")
    }

    fn github_iteration(
        &self,
        tx: &Sender<Event>,
        controls: &Controls,
        repo: &github::Repo,
        issue: &github::Issue,
    ) -> Result<Outcome> {
        let _ = tx.send(Event::Status(format!(
            "preparing worktree for #{}",
            issue.number
        )));
        let wt = worktree::for_issue(&self.project, &repo.default_branch, issue.number)?;
        let title = format!("#{} {}", issue.number, issue.title);
        let task = prompt::github_task(repo, issue, &wt.branch);

        let (verdict, cost) = match self.run_agent(tx, controls, &wt, &title, &task, true) {
            Ok(done) => done,
            Err(e) => {
                // Keep the error, but still clean up the worktree.
                let _ = wt.cleanup(&self.project, false);
                return Err(e);
            }
        };

        // Act on the verdict. The labels are applied here, by ralph, rather
        // than by the agent: we decide deterministically, and we check the
        // agent's claim (a reported PR must exist) before believing it.
        let mut notes = vec![];
        let mut outcome = verdict.as_ref().map_or(Outcome::Failed, |v| v.outcome);
        if outcome == Outcome::Pr {
            match github::pr_for_branch(&self.project.cwd, repo, &wt.branch)? {
                Some(url) => notes.push(url),
                None => {
                    outcome = Outcome::Failed;
                    notes.push(format!(
                        "agent reported a PR, but {} has none open",
                        wt.branch
                    ));
                }
            }
        }
        if let Some(label) = outcome.github_label() {
            github::add_label(&self.project.cwd, repo, issue.number, label)?;
            notes.push(format!("labelled {label}"));
        }
        // Best effort: a board we can't update shouldn't fail the run.
        if let Some(status) = outcome.board_status() {
            match github::set_board_status(&self.project.cwd, repo, issue.number, status) {
                Ok(boards) => notes.extend(
                    boards
                        .into_iter()
                        .map(|b| format!("moved to {status} on {b}")),
                ),
                Err(e) => notes.push(format!("board status not updated: {e}")),
            }
        }
        notes.push(wt.cleanup(&self.project, outcome == Outcome::Pr)?);

        self.finish(tx, &title, outcome, verdict, cost, notes);
        Ok(outcome)
    }

    fn local_iteration(
        &self,
        tx: &Sender<Event>,
        controls: &Controls,
        tracker: &str,
    ) -> Result<Outcome> {
        let _ = tx.send(Event::Status("preparing worktree".into()));
        let wt = worktree::local(&self.project)?;
        let title = "next task from the tracker".to_string();
        let task = prompt::local_task(tracker, &wt.branch);

        let (verdict, cost) = self.run_agent(tx, controls, &wt, &title, &task, false)?;
        let mut outcome = verdict.as_ref().map_or(Outcome::Failed, |v| v.outcome);
        // `pr` and `out-of-scope` make no sense without GitHub; don't let
        // them reset the failure counter.
        if matches!(outcome, Outcome::Pr | Outcome::OutOfScope) {
            outcome = Outcome::Failed;
        }
        let notes = vec![format!("branch {} at {}", wt.branch, wt.path.display())];
        self.finish(tx, &title, outcome, verdict, cost, notes);
        Ok(outcome)
    }

    /// Spawn the agent in `wt`, forward its transcript, and wait for it.
    fn run_agent(
        &self,
        tx: &Sender<Event>,
        controls: &Controls,
        wt: &Worktree,
        title: &str,
        task: &str,
        allow_push: bool,
    ) -> Result<(Option<Verdict>, Option<f64>)> {
        let cwd = wt.agent_cwd(&self.project.subdir);
        Worktree::allow_direnv(&cwd);
        let system = prompt::system(
            &self.project,
            &cwd,
            &wt.branch,
            &self.mode,
            self.focus.as_deref(),
        );
        let env = self.guard.env(&wt.branch, allow_push);

        // The closure owns its own clone of the sender (`move`), so the
        // reader threads can keep sending after this function returns.
        let entry_tx = tx.clone();
        let mut running = agent::spawn(&self.agent, &cwd, task, &system, &env, move |e| {
            let _ = entry_tx.send(Event::Entry(e));
        })?;
        let _ = tx.send(Event::RunStarted {
            title: title.to_string(),
            branch: wt.branch.clone(),
            worktree: wt.path.clone(),
            pid: running.pid(),
        });
        let _ = tx.send(Event::Status("agent running".into()));

        // Poll rather than block on wait(), so kill requests are noticed.
        let mut terminated = false;
        while running.try_wait()?.is_none() {
            // `swap(false)` reads the flag and clears it in one step, so one
            // keypress kills one run.
            let kill = controls.kill_current.swap(false, SeqCst) || controls.quit.load(SeqCst);
            if kill && !terminated {
                running.terminate();
                terminated = true;
            }
            thread::sleep(Duration::from_millis(100));
        }

        let result = running.finish();
        let cost = result.as_ref().and_then(|r| r.total_cost_usd);
        let verdict = result
            .and_then(|r| r.structured_output)
            .and_then(|v| serde_json::from_value(v).ok());
        Ok((verdict, cost))
    }

    fn finish(
        &self,
        tx: &Sender<Event>,
        title: &str,
        outcome: Outcome,
        verdict: Option<Verdict>,
        cost: Option<f64>,
        notes: Vec<String>,
    ) {
        let summary = verdict.map_or_else(
            || "the agent ended without a verdict (killed, crashed or out of budget)".into(),
            |v| v.summary,
        );
        let note = notes
            .into_iter()
            .filter(|n| !n.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        self.notify(
            tx,
            &format!("Ralph · {}: {title}", outcome.describe()),
            &summary,
        );
        // In local mode the agent picks the task itself, so the summary is
        // the first time we learn what the run was about.
        let title =
            matches!(self.mode, Mode::Local { .. }).then(|| crate::util::headline(&summary, 60));
        let _ = tx.send(Event::RunFinished {
            title,
            outcome,
            summary,
            note,
            cost,
        });
    }

    fn notify(&self, tx: &Sender<Event>, summary: &str, body: &str) {
        if !self.notify {
            return;
        }
        if let Err(e) = notify::send(summary, body) {
            let _ = tx.send(Event::Status(format!("notification failed: {e}")));
        }
    }
}
