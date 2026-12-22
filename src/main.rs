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

    /// GitHub mode: leave issues whose project-board Status is one of these
    /// (comma-separated, any case), e.g. "In progress,In review". `ralph:next`
    /// overrides it. Needs the `project` scope on your gh token
    #[arg(long, value_delimiter = ',')]
    skip_status: Vec<String>,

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
    if !cli.skip_status.is_empty() && !matches!(mode, preflight::Mode::GitHub(_)) {
        eprintln!("ralph: aborting: --skip-status needs GitHub mode (use --focus instead)");
        std::process::exit(1);
    }
    eprintln!("ralph: using {}", mode.describe());
    let guard = guard::Guard::install(&project)?;

    // Two threads: the runner (the loop) and this one (the TUI). `Arc` is a
    // thread-safe shared pointer: both hold the same `Controls`.
    let (tx, rx) = mpsc::channel();
    let controls = Arc::new(runner::Controls::default());
    let app = app::App::new(mode.describe());
    let runner = runner::Runner {
        project,
        mode,
        guard,
        agent,
        max_iterations: cli.max_iterations,
        focus: cli.focus,
        milestone: cli.milestone,
        skip_status: cli.skip_status,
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
