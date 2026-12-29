//! Drawing. `draw` turns an `App` into one frame:
//!
//! ```text
//! ┌ ralph · GitHub · owner/repo ───────────────── ● agent running ┐
//! ┌ Runs ─────────────┐┌ #12 Fix the thing · ralph/issue-12 ───────┐
//! │ 1 ✔ #7 Add foo    ││ ◆ Bash  cargo test                        │
//! │▶2 ⠹ #12 Fix thing ││   ⎿ test result: ok. 12 passed            │
//! └───────────────────┘└───────────────────────────────────────────┘
//!  q quit · s stop after run · x kill run · e expand · f follow · …
//! ```

use crate::{
    app::{App, Focus, Run},
    prompt::Outcome,
    stream::Entry,
    util::format_duration,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, List, ListItem, ListState, Paragraph, Wrap},
};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Lines of tool output shown while collapsed.
const PREVIEW_LINES: usize = 4;

pub fn draw(frame: &mut Frame, app: &mut App) {
    // `areas` splits a Rect and hands back a fixed-size array, which
    // destructures straight into names.
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [runs, transcript] =
        Layout::horizontal([Constraint::Length(34), Constraint::Min(0)]).areas(body);

    draw_header(frame, app, header);
    draw_runs(frame, app, runs);
    draw_transcript(frame, app, transcript);
    draw_footer(frame, app, footer);
}

fn focus_style(focused: bool) -> Style {
    if focused {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().fg(Color::DarkGray)
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let running = app.runs.last().filter(|r| r.finished.is_none());
    let state = match (running, &app.loop_ended) {
        (_, Some(_)) => Span::from("■ loop ended").red(),
        (Some(run), None) => Span::from(format!(
            "{} running · pid {} · {}",
            spinner(run),
            run.pid,
            format_duration(run.elapsed())
        ))
        .green(),
        (None, None) => Span::from("○ idle").yellow(),
    };
    let mut line = vec![
        Span::from(format!("iteration {}", app.runs.len())).bold(),
        Span::from("  ·  "),
        state,
        Span::from("  ·  "),
        Span::from(app.status.as_str()).dim(),
    ];
    if app.stop_requested && app.loop_ended.is_none() {
        line.push(Span::from("  ·  stopping after this run").yellow().bold());
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(Line::from(vec![
            Span::from(" ralph ").bold().magenta(),
            Span::from(format!("· {} ", app.mode)),
        ]));
    frame.render_widget(Paragraph::new(Line::from(line)).block(block), area);
}

fn draw_runs(frame: &mut Frame, app: &App, area: Rect) {
    let items: Vec<ListItem> = app
        .runs
        .iter()
        .enumerate()
        .map(|(i, run)| {
            let (icon, style) = match &run.finished {
                None => (spinner(run), Style::new().green()),
                Some(f) => outcome_icon(f.outcome),
            };
            ListItem::new(Line::from(vec![
                Span::from(format!("{:>2} ", i + 1)).dim(),
                Span::styled(format!("{icon} "), style),
                Span::from(run.title.clone()),
            ]))
        })
        .collect();

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(focus_style(app.focus == Focus::Runs))
        .title(" Runs ");
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▶");
    // ListState is the one piece of per-frame widget state ratatui needs
    // (selection + scroll offset). We rebuild it from `app.selected` each
    // frame, which keeps App the single source of truth.
    let mut state = ListState::default().with_selected(Some(app.selected));
    frame.render_stateful_widget(list, area, &mut state);
}

fn draw_transcript(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Transcript;
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(focus_style(focused));

    let Some(run) = app.runs.get(app.selected) else {
        let text = Paragraph::new("Waiting for the first run…").dim();
        frame.render_widget(text.block(block.title(" Transcript ")), area);
        return;
    };

    let mut title = format!(
        " {} · {} · {}",
        run.title,
        run.branch,
        format_duration(run.elapsed())
    );
    if let Some(cost) = run.finished.as_ref().and_then(|f| f.cost) {
        title.push_str(&format!(" · ${cost:.2}"));
    }
    title.push(' ');
    let block = block.title(title).title_bottom(
        Line::from(format!(" {} ", run.worktree.display()))
            .dim()
            .right_aligned(),
    );

    // Render the border, then the text inside it. Splitting the two lets us
    // ask the paragraph how many lines it wraps to at exactly the inner width.
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = transcript_lines(run, app.expanded);
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total = paragraph.line_count(inner.width);
    let max_scroll = total.saturating_sub(inner.height as usize);

    let following = app.follow && app.selected + 1 == app.runs.len();
    if following || app.scroll > max_scroll {
        app.scroll = max_scroll;
    }
    app.page = (inner.height as usize).max(1);

    // Paragraph scrolls by a u16 (row, column) offset.
    let offset = app.scroll.min(u16::MAX as usize) as u16;
    frame.render_widget(paragraph.scroll((offset, 0)), inner);
}

/// One run's transcript as styled lines: the verdict (if finished) first,
/// then each entry.
fn transcript_lines(run: &Run, expanded: bool) -> Vec<Line<'static>> {
    let mut lines = vec![];
    if let Some(f) = &run.finished {
        let (icon, style) = outcome_icon(f.outcome);
        lines.push(Line::from(vec![
            Span::styled(format!("{icon} {}", f.outcome.describe()), style.bold()),
            Span::from(format!(": {}", f.summary)),
        ]));
        if !f.note.is_empty() {
            lines.push(Line::from(format!("  {}", f.note)).dim());
        }
        lines.push(Line::from(""));
    }

    for entry in &run.entries {
        match entry {
            Entry::Init { model } => {
                lines.push(Line::from(format!("● session started · {model}")).dim());
            }
            Entry::Text(text) => {
                lines.push(Line::from("Claude").bold().cyan());
                lines.extend(text.lines().map(|l| Line::from(l.to_string())));
            }
            Entry::Thinking(text) => {
                let style = Style::new().dim().italic();
                if expanded {
                    lines.extend(text.lines().map(|l| Line::styled(format!("✻ {l}"), style)));
                } else {
                    let first = text.lines().next().unwrap_or("");
                    lines.push(Line::styled(format!("✻ {first} …"), style));
                }
            }
            Entry::ToolUse {
                name,
                summary,
                detail,
            } => {
                lines.push(Line::from(vec![
                    Span::from(format!("◆ {name} ")).yellow().bold(),
                    Span::from(summary.clone()),
                ]));
                if expanded {
                    lines.extend(detail.lines().map(|l| Line::from(format!("    {l}")).dim()));
                }
            }
            Entry::ToolResult { text, is_error } => {
                let style = if *is_error {
                    Style::new().red()
                } else {
                    Style::new().dim()
                };
                let all: Vec<&str> = text.lines().collect();
                let shown = if expanded { all.len() } else { PREVIEW_LINES };
                for (i, l) in all.iter().take(shown).enumerate() {
                    let prefix = if i == 0 { "  ⎿ " } else { "    " };
                    lines.push(Line::styled(format!("{prefix}{l}"), style));
                }
                if all.is_empty() {
                    lines.push(Line::styled("  ⎿ (no output)", style));
                }
                if all.len() > shown {
                    let more = all.len() - shown;
                    lines.push(Line::from(format!("    … +{more} lines (e to expand)")).dim());
                }
            }
            Entry::Note(text) => {
                lines.extend(text.lines().map(|l| Line::from(format!("↳ {l}")).dim()));
            }
            Entry::Finished {
                turns,
                cost,
                is_error,
            } => {
                let text = format!(
                    "■ session ended · {} turns · ${:.2}",
                    turns.unwrap_or(0),
                    cost.unwrap_or(0.0)
                );
                lines.push(if *is_error {
                    Line::from(text).red()
                } else {
                    Line::from(text).dim()
                });
            }
            Entry::Stderr(text) => lines.push(Line::from(format!("stderr: {text}")).red()),
            Entry::Raw(text) => lines.push(Line::from(text.clone()).dim()),
        }
        lines.push(Line::from(""));
    }
    lines
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let keys: &[(&str, &str)] = &[
        ("q", "quit"),
        (
            "s",
            if app.stop_requested {
                "don't stop"
            } else {
                "stop after run"
            },
        ),
        ("x", "kill run"),
        ("tab", "focus"),
        ("j/k", "move"),
        ("[ ]", "prev/next run"),
        ("e", if app.expanded { "collapse" } else { "expand" }),
        ("f", if app.follow { "unfollow" } else { "follow" }),
        ("g/G", "top/bottom"),
    ];
    let spans: Vec<Span> = keys
        .iter()
        .flat_map(|(key, what)| {
            [
                Span::from(format!(" {key} ")).bold().cyan(),
                Span::from(format!("{what} ")).dim(),
            ]
        })
        .collect();
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn spinner(run: &Run) -> &'static str {
    SPINNER[(run.started.elapsed().as_millis() / 100) as usize % SPINNER.len()]
}

fn outcome_icon(outcome: Outcome) -> (&'static str, Style) {
    match outcome {
        Outcome::Pr => ("✔", Style::new().green()),
        Outcome::Done => ("✔", Style::new().green()),
        Outcome::NeedsInfo => ("?", Style::new().yellow()),
        Outcome::NeedsInteractive => ("◐", Style::new().magenta()),
        Outcome::Skip => ("⊘", Style::new().dark_gray()),
        Outcome::OutOfScope => ("⊘", Style::new().dark_gray()),
        Outcome::Clean => ("✔", Style::new().green()),
        Outcome::Fixed => ("✎", Style::new().cyan()),
        Outcome::NeedsHuman => ("◐", Style::new().magenta()),
        Outcome::NoWork => ("·", Style::new().dark_gray()),
        Outcome::Failed => ("✘", Style::new().red()),
    }
}
