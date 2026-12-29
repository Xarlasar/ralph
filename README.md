# ralph

Run Claude Code in a **Ralph loop**: the same kind of task, over and over, each
run with a fresh context, with progress kept *outside* the agent (GitHub issues
or a tracker your instruction files name). A ratatui TUI shows the live run,
and you can browse back through every earlier run of the session.

```sh
cd ~/repos/some-project
ralph                       # loop until there's no work left
ralph -n 3 --model opus     # at most 3 runs, on Opus
ralph --milestone M3        # GitHub mode: only issues in milestone M3
ralph --role reviewer       # review and fix the PRs ralph opened
ralph --focus "only M3"     # temporary instructions for this session
ralph -- --effort high      # anything after -- goes to `claude`
ralph init-labels           # create the ralph:* labels on this repo
```

## How it decides what to do

**Preflight**, in the plain terminal before the TUI opens:

1. **GitHub mode** if `gh` finds a repo for this folder *and* it has all five
   `ralph:*` labels. The labels are the opt-in: create them with
   `ralph init-labels`.
2. Otherwise **local mode**, if RALPH.md, AGENTS.md or CLAUDE.md names a
   tracker (a TODO.md, a Notion database, ...). A quick tool-less `claude`
   call reads the files and answers that question.
3. Otherwise **abort**: with nowhere to keep state, every run would redo the
   same work.

**GitHub mode, per run.** ralph picks the issue itself: open, not parked,
not **In Progress** or **In Review** on a project board (a human has those),
`ralph:next` first, then oldest first. The agent gets that one issue in a
fresh worktree on `ralph/issue-<n>`, and takes one of these paths:

| agent verdict       | what the agent does                         | label ralph applies       |
|---------------------|---------------------------------------------|---------------------------|
| `pr`                | commits, pushes the branch, opens a PR      | `ralph:pr` (after checking the PR exists) |
| `needs-info`        | comments with specific questions            | `ralph:needs-info`        |
| `needs-interactive` | comments on why a human is needed, and what it tried | `ralph:needs-interactive` |
| `skip`              | comments with the reason                    | `ralph:skip`              |

Work the agent notices outside its issue becomes a new issue rather than a
note in the PR: it checks all open issues for a duplicate first (ignoring
`--milestone`), then files it with the repo's own labels, on the same project
boards, linked back to the issue it came from. It sets a milestone only if the
project's instructions say how to choose one; a `--milestone` run then also
picks up the follow-ups filed in that milestone.

`--milestone` filters the issues before ralph picks one, so no run is spent
on the rest. `--focus` is free text the agent weighs; with it, an issue
outside the focus gets the verdict `out-of-scope`: no comment and no label,
so ralph skips it for this session only.

If the issue is on a GitHub project board, ralph also sets its Status: `pr`
moves it to **Ready for review**, `needs-info` to **In Progress**; the other
verdicts leave it as is. Boards without that column are left alone. Reading
and setting board columns needs the `project` scope on your `gh` token
(`gh auth refresh -s project`); without it, ralph goes by labels alone.

Labelled issues are *parked*: later runs skip them. Remove the label to put an
issue back in the queue (after answering its questions, say). Add `ralph:next`
to jump the queue. `ralph:next` also overrides the In Progress / In Review
skip, so for a `needs-info` issue (which ralph moved to In Progress), replace
`ralph:needs-info` with `ralph:next`, or move it to another column.

**Local mode.** All runs share one `ralph/local` branch, so each run sees the
tracker edits of the runs before it. The agent marks blocked tasks with
`[ralph:needs-info]` and the like in the tracker. Nothing is ever pushed:
review and merge `ralph/local` yourself.

## Reviewing its own PRs

`ralph --role reviewer` goes through the open `ralph/issue-<n>` PRs instead of
the issues, oldest first. Each review is a fresh agent that didn't write the
code. Run it after the author loop, or next to it in a second terminal.

| reviewer verdict | what happens                                                   |
|------------------|----------------------------------------------------------------|
| `clean`          | labelled `ralph:can-merge` if it's within the merge rules, otherwise `ralph:needs-human` |
| `fixed`          | the agent pushed fixes to the PR, and another review follows   |
| `needs-human`    | labelled `ralph:needs-human`, with what has to be decided      |

After two rounds of fixes, the next reviewer can only report. Every review ends
with a comment, and a hidden line in it is how ralph knows which version of the
change was reviewed: push new commits and it's reviewed again. A PR that comes to
conflict with the default branch goes back to a reviewer to resolve.

**Merging is off unless you pass `--merge`.** Without it, ralph only labels, so you
can see whether you agree with it first. With it, ralph (never the agent) merges a
PR when all of these hold:

- the last review was `clean`, of exactly this change, and rated it low risk;
- it's within the rules in `.ralph.json`, read from the default branch so a PR
  can't relax them:

  ```json
  { "merge": { "max_lines": 150, "protected": ["**/migrations/**", "**/settings/**"] } }
  ```

  `max_lines` counts added plus removed lines. `protected` takes git glob patterns.
  Binary files and `.ralph.json` itself always need you. No file, no merging;
- its branch has everything from the default branch, and CI passed on that. If it's
  behind, ralph updates it and waits for CI, one PR at a time.

The reviewer needs two more labels: run `ralph init-labels` again.

## When it stops

**The loop ends** when there's no eligible work, after `-n` runs, after 3
failed runs in a row, or when you ask it to.

## Instruction files

Read from the folder ralph is started in, and passed to the agent:

- **RALPH.md**: instructions for the loop specifically; they override the
  others where they conflict. A good place to say "run `just check` before
  committing" or "never touch `migrations/`".
- **AGENTS.md**: passed along, since Claude Code doesn't load it itself.
- **CLAUDE.md**: Claude Code loads it from the worktree on its own. ralph only
  passes it along when your copy is uncommitted or differs.

## Safety rails

- The agent works in a **git worktree** under `~/.local/state/ralph/worktrees/`,
  never in your checkout, and starts on its own branch.
- **Git hooks** reject any commit that isn't on the run's branch and any push
  of another ref (in local mode, every push). They're injected through the
  agent's environment (`GIT_CONFIG_*` setting `core.hooksPath`), so your
  repo's config is untouched, and your repo's own hooks still run behind
  them. See `src/guard.rs`.
- **Denied tool rules**: force-push, `--no-verify`, `gh pr merge`. Merging with
  `--merge` is done by ralph itself, by fixed rules (see `src/review.rs`).
- **Permission mode** `auto` with `--permission-prompts none`: Claude Code's
  safety classifier still gates risky actions, and anything that would prompt
  is denied, since nobody is there to answer.

These are guardrails, not a sandbox. **Turn on branch protection** for your
default branch on GitHub: that's the real guarantee.

## The TUI

| key           | does                                                |
|---------------|-----------------------------------------------------|
| `tab` / `enter` / `esc` | move focus between the run list and the transcript |
| `j`/`k`, arrows | select a run, or scroll the transcript            |
| `[` `]`       | previous / next run, from anywhere                  |
| `e`           | expand tool inputs, full tool output and thinking   |
| `f`           | follow the live run (on by default)                 |
| `g` / `G`     | transcript top / bottom                             |
| `s`           | stop after the current run (press again to cancel)  |
| `x`           | kill the current run; the loop moves on             |
| `q`           | kill the current run and quit                       |

After every run (and when the loop ends) you get a desktop notification, sent
over D-Bus, so any notification daemon works.

## Reading the code

It's written to be studied, so the comments explain the *Rust* as well as the
logic. A suggested order:

1. `main.rs`: the module map, clap's derive-based CLI, and how the two threads
   are wired together.
2. `util.rs`, `project.rs`: `Result`/`?`/`anyhow::Context` error handling, and
   iterator chains (`filter_map`, `collect`).
3. `github.rs`: serde `Deserialize` structs for JSON, and a pure function
   (`pick_next`) with unit tests.
4. `stream.rs`: serde *enum* representations (`tag`, `untagged`, `other`),
   the heart of parsing Claude's streaming output.
5. `guard.rs` + `src/hooks/`: `include_str!`, Unix permissions, and an
   integration test that drives real git.
6. `agent.rs`: spawning processes, process groups, reader threads, and a
   generic closure parameter (`F: Fn(Entry) + Send + Clone + 'static`).
7. `runner.rs`: the loop. It shows ownership moving into a thread, `mpsc`
   channels and `AtomicBool`s.
8. `app.rs` + `ui.rs`: immediate-mode UI. State in, frame out, every 100ms.

## Development

`direnv allow` (or `devenv shell`) gets you cargo, clippy, rustfmt and
rust-analyzer. Then:

```sh
just check      # fmt + clippy + tests
just run -- -n 1
just nix-build  # build exactly as tome will
```

## Using it from tome

```nix
# flake.nix inputs
ralph = {
  url = "git+ssh://git@github.com/Xarlasar/ralph.git?ref=main";
  inputs.nixpkgs.follows = "nixpkgs";
};

# somewhere in the config
nixpkgs.overlays = [ inputs.ralph.overlays.default ];
home.packages = [ pkgs.ralph ];
```

ralph expects `claude`, `gh` and `git` on PATH, plus a running notification
daemon. It uses your existing logins for all of them.
