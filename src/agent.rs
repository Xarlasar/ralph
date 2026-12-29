//! Spawning, streaming and stopping the `claude` process.

use crate::{
    prompt,
    stream::{self, Entry, ResultEvent},
    util,
};
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// How to run the agent; set from the command line.
pub struct Config {
    pub model: Option<String>,
    pub permission_mode: String,
    /// Passed through after ralph's own flags (`ralph -- --effort high`).
    pub extra_args: Vec<String>,
}

/// Tool rules denied on top of the git hooks (see `guard`). Claude Code
/// matches `Bash(...)` rules against the command, and `*` is a wildcard.
const DISALLOWED: [&str; 7] = [
    "Bash(git push --force *)",
    "Bash(git push -f *)",
    "Bash(git push --force-with-lease *)",
    "Bash(git push --no-verify *)",
    "Bash(git commit --no-verify *)",
    "Bash(git commit -n *)",
    "Bash(gh pr merge *)",
];

impl Config {
    fn command(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new("claude");
        cmd.current_dir(cwd).arg("-p");
        if let Some(model) = &self.model {
            cmd.args(["--model", model]);
        }
        cmd
    }
}

/// A running agent. The stdout/stderr pipes are read on their own threads,
/// so the runner can poll for exit (and handle "kill") without blocking on
/// output.
pub struct Running {
    child: Child,
    stdout: JoinHandle<Option<ResultEvent>>,
    stderr: JoinHandle<()>,
}

/// Start an agent run. `on_entry` is called (from a reader thread) for every
/// transcript entry as it arrives.
///
/// `F: Fn(Entry) + Send + Clone + 'static` reads as: any closure we can call
/// repeatedly, move to another thread (`Send`), copy for the second reader
/// thread (`Clone`), and that borrows nothing short-lived (`'static`), since
/// the threads may outlive this function's stack frame.
#[allow(clippy::too_many_arguments)]
pub fn spawn<F>(
    cfg: &Config,
    cwd: &Path,
    task: &str,
    schema: &str,
    system: &str,
    env: &[(String, String)],
    on_entry: F,
) -> Result<Running>
where
    F: Fn(Entry) + Send + Clone + 'static,
{
    let mut cmd = cfg.command(cwd);
    cmd.args(["--output-format", "stream-json", "--verbose"])
        .args(["--permission-mode", &cfg.permission_mode])
        // Unattended: anything that would stop and ask is denied instead.
        .args(["--permission-prompts", "none"])
        .args(["--json-schema", schema])
        .args(["--append-system-prompt", system])
        .arg("--disallowedTools")
        .args(DISALLOWED)
        .args(&cfg.extra_args)
        // `--` ends option parsing, so a task starting with "-" can't be
        // mistaken for a flag (and ends --disallowedTools' list).
        .arg("--")
        .arg(task)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group: `terminate` can then signal claude *and*
        // every command it started, not just claude itself.
        .process_group(0);

    let mut child = cmd
        .spawn()
        .context("could not start `claude`; is it on PATH?")?;

    // `take()` moves the pipe out of the Child (leaving None), so the reader
    // thread can own it.
    let out = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("no stdout pipe"))?;
    let err = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("no stderr pipe"))?;

    let emit = on_entry.clone();
    let stdout = thread::spawn(move || {
        let mut result = None;
        // `map_while(Result::ok)`: stop at the first read error (pipe gone).
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let (entries, res) = stream::parse_line(&line);
            entries.into_iter().for_each(&emit);
            result = res.or(result);
        }
        result
    });
    let stderr = thread::spawn(move || {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            if !line.trim().is_empty() {
                on_entry(Entry::Stderr(line));
            }
        }
    });

    Ok(Running {
        child,
        stdout,
        stderr,
    })
}

impl Running {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    /// SIGTERM the whole process group. `kill -TERM -<pgid>`: the leading
    /// minus means "group". Shelling out to kill(1) avoids an unsafe libc call.
    pub fn terminate(&self) {
        let _ = Command::new("kill")
            .args(["-TERM", "--", &format!("-{}", self.pid())])
            .output();
    }

    /// After exit: stop anything claude left running (a dev server would hold
    /// our stdout pipe open forever), then collect the readers.
    pub fn finish(mut self) -> Option<ResultEvent> {
        self.terminate();
        let _ = self.child.wait();
        let result = self.stdout.join().ok().flatten();
        let _ = self.stderr.join();
        result
    }
}

/// Preflight (local mode): ask the agent, with no tools, whether the
/// instruction files name a tracker. Returns its description if so.
pub fn find_tracker(cfg: &Config, cwd: &Path, question: &str) -> Result<Option<String>> {
    let mut cmd = cfg.command(cwd);
    cmd.args(["--output-format", "json", "--no-session-persistence"])
        .args(["--tools", ""])
        .args(["--json-schema", prompt::TRACKER_SCHEMA])
        .arg("--")
        .arg(question)
        .stdin(Stdio::null());

    let started = Instant::now();
    let out = util::run(&mut cmd)?;
    let json: Value = serde_json::from_str(&out).context("claude's output wasn't JSON")?;
    let answer = json
        .get("structured_output")
        .ok_or_else(|| anyhow!("claude returned no structured output"))?;

    let found = answer["found"].as_bool().unwrap_or(false);
    let tracker = answer["tracker"].as_str().unwrap_or("").trim().to_string();
    eprintln!(
        "ralph: (preflight took {})",
        util::format_duration(started.elapsed().max(Duration::from_secs(1)))
    );
    Ok((found && !tracker.is_empty()).then_some(tracker))
}
