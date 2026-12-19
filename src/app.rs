//! TUI state and input handling. Drawing lives in `ui.rs`.
//!
//! ratatui is an *immediate-mode* library: there are no widgets that persist
//! between frames. Each frame we redraw everything from `App`'s state, so
//! the whole TUI is "state + a function from state to screen". This file is
//! the state; `ui::draw` is the function.

use crate::{
    prompt::Outcome,
    runner::{Controls, Event},
    stream::Entry,
    ui,
    util::format_duration,
};
use anyhow::Result;
use ratatui::{
    DefaultTerminal,
    crossterm::event::{self, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
};
use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering::SeqCst, mpsc::Receiver},
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub struct Run {
    pub title: String,
    pub branch: String,
    pub worktree: PathBuf,
    pub pid: u32,
    pub started: Instant,
    pub entries: Vec<Entry>,
    /// `None` while the run is still going.
    pub finished: Option<Finished>,
}

pub struct Finished {
    pub outcome: Outcome,
    pub summary: String,
    pub note: String,
    pub cost: Option<f64>,
    pub elapsed: Duration,
}

impl Run {
    pub fn elapsed(&self) -> Duration {
        match &self.finished {
            Some(f) => f.elapsed,
            None => self.started.elapsed(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Runs,
    Transcript,
}

pub struct App {
    pub mode: String,
    pub status: String,
    pub runs: Vec<Run>,
    pub selected: usize,
    pub focus: Focus,
    /// Track the newest run and stick to the bottom of its transcript.
    pub follow: bool,
    /// First visible transcript line. `ui::draw` clamps it, because only
    /// the drawing code knows how many lines the text wraps to.
    pub scroll: usize,
    pub page: usize,
    /// Show tool inputs, full tool output and full thinking.
    pub expanded: bool,
    pub stop_requested: bool,
    pub quitting: bool,
    pub loop_ended: Option<String>,
}

impl App {
    pub fn new(mode: String) -> Self {
        App {
            mode,
            status: "starting".into(),
            runs: vec![],
            selected: 0,
            focus: Focus::Runs,
            follow: true,
            scroll: 0,
            page: 10,
            expanded: false,
            stop_requested: false,
            quitting: false,
            loop_ended: None,
        }
    }

    /// The main loop: apply runner events, draw, handle a key, repeat. Ends
    /// when you quit and the runner has wound down.
    pub fn run(
        mut self,
        terminal: &mut DefaultTerminal,
        events: &Receiver<Event>,
        controls: &Arc<Controls>,
        runner: &JoinHandle<()>,
    ) -> Result<Self> {
        loop {
            // `try_recv` never blocks: take whatever has arrived, then move on.
            while let Ok(event) = events.try_recv() {
                self.apply(event);
            }
            if self.quitting && (self.loop_ended.is_some() || runner.is_finished()) {
                return Ok(self);
            }

            terminal.draw(|frame| ui::draw(frame, &mut self))?;

            // Wait up to 100ms for a key. This timeout sets the frame rate
            // (spinner, elapsed times) when nothing else is happening.
            if event::poll(Duration::from_millis(100))?
                && let TermEvent::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                self.on_key(key, controls);
            }
        }
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Status(s) => self.status = s,
            Event::RunStarted {
                title,
                branch,
                worktree,
                pid,
            } => {
                self.runs.push(Run {
                    title,
                    branch,
                    worktree,
                    pid,
                    started: Instant::now(),
                    entries: vec![],
                    finished: None,
                });
                if self.follow {
                    self.selected = self.runs.len() - 1;
                }
            }
            Event::Entry(entry) => {
                if let Some(run) = self.runs.last_mut() {
                    run.entries.push(entry);
                }
            }
            Event::RunFinished {
                title,
                outcome,
                summary,
                note,
                cost,
            } => {
                if let Some(run) = self.runs.last_mut() {
                    if let Some(title) = title {
                        run.title = title;
                    }
                    run.finished = Some(Finished {
                        outcome,
                        summary,
                        note,
                        cost,
                        elapsed: run.started.elapsed(),
                    });
                }
                self.status = "between runs".into();
            }
            Event::LoopEnded(reason) => {
                self.status = format!("loop ended: {reason}");
                self.loop_ended = Some(reason);
            }
        }
    }

    fn on_key(&mut self, key: KeyEvent, controls: &Controls) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit(controls),
            KeyCode::Char('q') => self.quit(controls),
            KeyCode::Char('s') => {
                self.stop_requested = !self.stop_requested;
                controls
                    .stop_after_current
                    .store(self.stop_requested, SeqCst);
            }
            KeyCode::Char('x') => {
                if self.runs.last().is_some_and(|r| r.finished.is_none()) {
                    controls.kill_current.store(true, SeqCst);
                    self.status = "killing current run…".into();
                }
            }
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Runs => Focus::Transcript,
                    Focus::Transcript => Focus::Runs,
                }
            }
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => self.focus = Focus::Transcript,
            KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => self.focus = Focus::Runs,
            KeyCode::Char('e') => self.expanded = !self.expanded,
            KeyCode::Char('f') => {
                self.follow = !self.follow;
                if self.follow {
                    self.select(self.runs.len().saturating_sub(1));
                }
            }
            KeyCode::Char('[') => self.select(self.selected.saturating_sub(1)),
            KeyCode::Char(']') => self.select(self.selected + 1),
            KeyCode::Char('j') | KeyCode::Down => match self.focus {
                Focus::Runs => self.select(self.selected + 1),
                Focus::Transcript => self.scroll_by(1),
            },
            KeyCode::Char('k') | KeyCode::Up => match self.focus {
                Focus::Runs => self.select(self.selected.saturating_sub(1)),
                Focus::Transcript => self.scroll_by(-1),
            },
            KeyCode::Char('d') if ctrl => self.scroll_by(self.page as isize / 2),
            KeyCode::Char('u') if ctrl => self.scroll_by(-(self.page as isize) / 2),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_by(self.page as isize),
            KeyCode::PageUp => self.scroll_by(-(self.page as isize)),
            KeyCode::Char('g') | KeyCode::Home => {
                self.follow = false;
                self.scroll = 0;
            }
            // usize::MAX is clamped to the bottom by `ui::draw`.
            KeyCode::Char('G') | KeyCode::End => self.scroll = usize::MAX,
            _ => {}
        }
    }

    fn select(&mut self, index: usize) {
        if self.runs.is_empty() {
            return;
        }
        let index = index.min(self.runs.len() - 1);
        if index != self.selected {
            self.scroll = 0;
        }
        self.selected = index;
        // Selecting an older run means you're reading it: stop following.
        self.follow = self.follow && index == self.runs.len() - 1;
    }

    fn scroll_by(&mut self, delta: isize) {
        self.follow = false;
        self.scroll = self.scroll.saturating_add_signed(delta);
    }

    fn quit(&mut self, controls: &Controls) {
        controls.quit.store(true, SeqCst);
        self.quitting = true;
        self.status = "stopping…".into();
    }

    /// Printed to the normal terminal after the TUI closes.
    pub fn print_summary(&self) {
        println!(
            "ralph: {} run(s){}",
            self.runs.len(),
            self.loop_ended
                .as_ref()
                .map(|r| format!("; loop ended: {r}"))
                .unwrap_or_default()
        );
        for (i, run) in self.runs.iter().enumerate() {
            let (outcome, note, cost) = match &run.finished {
                Some(f) => (f.outcome.describe(), f.note.as_str(), f.cost),
                None => ("interrupted", "", None),
            };
            let cost = cost.map(|c| format!(" ${c:.2}")).unwrap_or_default();
            println!(
                "  {:>2}. {} → {outcome} ({}{cost}) {note}",
                i + 1,
                run.title,
                format_duration(run.elapsed())
            );
        }
    }
}
