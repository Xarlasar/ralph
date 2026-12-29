//! ralph: run Claude Code in a "Ralph loop" (the same agent prompt, over and
//! over, with a fresh context each time), with a TUI to watch it.
//!
//! Module map, roughly in the order the program uses them:
//!
//! | module      | job                                                         |
//! |-------------|-------------------------------------------------------------|
//! | `project`   | which folder/repo we're in, and its RALPH/AGENTS/CLAUDE.md   |
//! | `github`    | `gh` wrappers: repo, labels, issues, PRs                    |
//! | `preflight` | GitHub mode, local-tracker mode, or abort                   |
//! | `guard`     | git hooks that keep the agent on its own branch             |
//! | `worktree`  | an isolated checkout for each run                           |
//! | `prompt`    | what the agent is told, and the verdict it returns          |
//! | `review`    | reviewer role: which PR, past reviews, merge rules          |
//! | `agent`     | spawning / streaming / killing `claude`                     |
//! | `stream`    | parsing `claude`'s stream-json output                       |
//! | `runner`    | the loop itself, on a background thread                     |
//! | `app`, `ui` | TUI state + input, and drawing                              |
//! | `notify`    | desktop notifications between runs                          |

mod agent;
mod app;
mod github;
mod guard;
mod notify;
mod preflight;
mod project;
mod prompt;
mod review;
mod runner;
mod stream;
mod ui;
mod util;
mod worktree;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::sync::{Arc, mpsc};

/// `#[derive(Parser)]` generates the whole argument parser, including
/// --help, from this struct. Doc comments become the help text.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Write pull requests, or review the ones ralph wrote
    #[arg(long, value_enum, default_value_t)]
    role: prompt::Role,

    /// Reviewer: merge clean PRs that are within the rules in .ralph.json.
    /// Without this, ralph only labels them
    #[arg(long)]
    merge: bool,

    /// Stop after this many runs (default: until there's no work left)
    #[arg(short = 'n', long)]
    max_iterations: Option<u32>,

    /// Model for the agent, e.g. `opus` (passed to `claude --model`)
    #[arg(long)]
    model: Option<String>,

    /// Claude Code permission mode for the agent
    #[arg(long, default_value = "auto")]
    permission_mode: String,

    /// Temporary instructions for this session's runs, e.g. "only work on M3".
    /// They take precedence over the instruction files
    #[arg(long)]
    focus: Option<String>,

    /// GitHub mode: only work on issues in this milestone (title or number)
    #[arg(long)]
    milestone: Option<String>,

    /// Don't send desktop notifications
    #[arg(long)]
    no_notify: bool,

    /// Extra arguments for `claude`, after `--` (e.g. `ralph -- --effort high`)
    #[arg(last = true)]
    claude_args: Vec<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Create the ralph:* labels in this folder's GitHub repository
    InitLabels,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let project = project::Project::discover()?;

    if let Some(Command::InitLabels) = cli.command {
        let repo = github::detect(&project.cwd).context("no GitHub repository here")?;
        github::create_labels(&project.cwd, &repo)?;
        println!("ralph: created the ralph:* labels in {}", repo.name);
        return Ok(());
    }

    let reviewer = cli.role == prompt::Role::Reviewer;
    if cli.merge && !reviewer {
        eprintln!("ralph: aborting: --merge needs --role reviewer");
        std::process::exit(1);
    }
    if cli.milestone.is_some() && reviewer {
        eprintln!("ralph: aborting: --milestone only works with --role author");
        std::process::exit(1);
    }

    let agent = agent::Config {
        model: cli.model,
        permission_mode: cli.permission_mode,
        extra_args: cli.claude_args,
    };

    // Preflight runs in the plain terminal, so an abort reads like any
    // other CLI error.
    let mode = match preflight::decide(&project, &agent) {
        Ok(mode) => mode,
        Err(e) => {
            eprintln!("ralph: aborting: {e:#}");
            std::process::exit(1);
        }
    };
    if cli.milestone.is_some() && !matches!(mode, preflight::Mode::GitHub(_)) {
        eprintln!("ralph: aborting: --milestone needs GitHub mode (use --focus instead)");
        std::process::exit(1);
    }
    if reviewer {
        let preflight::Mode::GitHub(repo) = &mode else {
            eprintln!("ralph: aborting: --role reviewer needs GitHub mode");
            std::process::exit(1);
        };
        let missing = github::missing_labels(&project.cwd, repo, &github::REVIEW_LABELS)?;
        if !missing.is_empty() {
            eprintln!(
                "ralph: aborting: {} lacks the label(s) {} (create them with `ralph init-labels`)",
                repo.name,
                missing.join(", ")
            );
            std::process::exit(1);
        }
    }
    let describe = match (reviewer, cli.merge) {
        (false, _) => mode.describe(),
        (true, false) => format!("reviewer · {}", mode.describe()),
        (true, true) => format!("reviewer, merging · {}", mode.describe()),
    };
    eprintln!("ralph: using {describe}");
    let guard = guard::Guard::install(&project)?;

    // Two threads: the runner (the loop) and this one (the TUI). `Arc` is a
    // thread-safe shared pointer: both hold the same `Controls`.
    let (tx, rx) = mpsc::channel();
    let controls = Arc::new(runner::Controls::default());
    let app = app::App::new(describe);
    let runner = runner::Runner {
        project,
        mode,
        guard,
        agent,
        role: cli.role,
        merge: cli.merge,
        max_iterations: cli.max_iterations,
        focus: cli.focus,
        milestone: cli.milestone,
        notify: !cli.no_notify,
    }
    .spawn(tx, controls.clone());

    // `ratatui::init` enters the alternate screen and raw mode, and installs
    // a panic hook that restores the terminal if we crash. `restore` must run
    // on every normal exit path too, so it comes before `?` below.
    let mut terminal = ratatui::init();
    let result = app.run(&mut terminal, &rx, &controls, &runner);
    ratatui::restore();

    let app = result?;
    // Quitting sets `controls.quit`, so this returns once the runner has
    // killed its agent and cleaned up.
    let _ = runner.join();
    app.print_summary();
    Ok(())
}
