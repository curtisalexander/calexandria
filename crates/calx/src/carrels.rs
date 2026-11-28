//! Carrels, the panel view: the conversation beside tiles that show what calx
//! is doing, such as the tool log, diffs, context use, and calx itself.
//! Named layouts swap the tiles. Below [`WIDE`] columns it becomes the
//! Reading room: the conversation and one side panel, switched with Tab.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use anyhow::Result;
use calx_core::agent::{Agent, Answer, Approval, DECLINED, MAX_STEPS, SKIPPED};
use calx_core::approvals::{Rule, Rules, session_key, warning, yes_covers};
use calx_core::message::{Event, Exposure, Item, Usage};
use calx_core::tools::FETCH;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event as Input, EventStream, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers,
};
use futures_util::StreamExt;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use tokio::sync::oneshot;

use crate::editor::{Editor, Keys};
use crate::marginalia::one_line;
use crate::notes::Notes;
use crate::palette::{AMBER, BRICK, CLAY, LAPIS, PLUM, SAGE, SLATE, STONE, VERDIGRIS};
use crate::settings::{self, Settings};
use crate::status::{self, Busy, Tally, Window, WindowFrom};

/// The narrowest terminal that shows the tiles; narrower ones get the Reading room.
pub const WIDE: u16 = 140;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Diff,
    Tools,
    Stats,
    Context,
    Inspect,
    Prefs,
    Trace,
    Memory,
}

impl Panel {
    /// The side panels in the order Tab visits them.
    const ALL: [Panel; 8] = [
        Panel::Diff,
        Panel::Tools,
        Panel::Trace,
        Panel::Memory,
        Panel::Stats,
        Panel::Context,
        Panel::Inspect,
        Panel::Prefs,
    ];

    fn title(self) -> &'static str {
        match self {
            Panel::Diff => "Diff",
            Panel::Tools => "Tools",
            Panel::Stats => "Stats",
            Panel::Context => "Context",
            Panel::Inspect => "Self",
            Panel::Prefs => "Prefs",
            Panel::Trace => "Trace",
            Panel::Memory => "Memory",
        }
    }
}

/// Named layouts: the tile under the conversation, then the right column's two.
pub const LAYOUTS: [(&str, [Panel; 3]); 3] = [
    ("coding", [Panel::Diff, Panel::Tools, Panel::Stats]),
    ("research", [Panel::Context, Panel::Tools, Panel::Memory]),
    ("inspect", [Panel::Trace, Panel::Inspect, Panel::Context]),
];

/// What the body of the screen shows at a width.
#[derive(Debug, PartialEq, Eq)]
pub enum Arrangement {
    Tiles([Panel; 3]),
    ReadingRoom(Panel),
}

pub fn arrange(width: u16, layout: usize, side: Panel) -> Arrangement {
    if width >= WIDE {
        Arrangement::Tiles(LAYOUTS[layout].1)
    } else {
        Arrangement::ReadingRoom(side)
    }
}

/// What calx knows about itself, gathered before a turn borrows the agent.
pub struct Info {
    pub model: String,
    /// The API, server, and auth, such as "chat · http://localhost:11434/v1 · no key".
    pub backend: String,
    pub effort: Option<String>,
    pub session_id: String,
    pub system: String,
    pub shell: String,
    pub cwd: String,
    pub home: String,
    /// Each tool's name, legs, and whether it asks first.
    pub tools: Vec<(&'static str, Exposure, bool)>,
    pub tool_tokens: u64,
    pub started: Instant,
    pub compact_at: Option<u64>,
}

impl Info {
    pub fn new(agent: &Agent, shell: &str, cwd: &str) -> Self {
        let specs = agent.toolbox.specs();
        let tools = specs
            .iter()
            .filter_map(|s| {
                let t = agent.toolbox.get(s.name)?;
                Some((s.name, t.exposure(), t.needs_approval()))
            })
            .collect();
        let tool_tokens = specs
            .iter()
            .map(|s| status::estimate(&s.description) + status::estimate(&s.parameters.to_string()))
            .sum();
        Self {
            model: agent.model.clone(),
            backend: agent.client.describe(),
            effort: agent.effort.clone(),
            session_id: agent.session_id.clone(),
            system: agent.system.clone(),
            shell: shell.to_string(),
            cwd: cwd.to_string(),
            home: calx_core::calx_home()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            tools,
            tool_tokens,
            started: Instant::now(),
            compact_at: agent.compact_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Waiting,
    Ok,
    Failed,
    Declined,
    Skipped,
}

struct ToolRow {
    seq: usize,
    name: String,
    summary: String,
    state: State,
    duration_ms: Option<u64>,
    output: String,
    preview: Option<String>,
}

enum Entry {
    User {
        seq: usize,
        text: String,
    },
    Thinking(String),
    Reply(String),
    /// Points at the tool row with this `seq`.
    Tool(usize),
    Note {
        text: String,
        error: bool,
    },
}

/// The settings Prefs can change, in order.
const PREFS: [&str; 8] = [
    "model",
    "effort",
    "compact at",
    "approvals",
    "while busy, Enter",
    "prompt keys",
    "layout",
    "context window",
];

const EFFORTS: [&str; 5] = ["none", "low", "medium", "high", "xhigh"];

/// The Prefs row chosen, and its text while one is typed.
#[derive(Default)]
struct PrefsEdit {
    row: usize,
    text: Option<String>,
}

const TRACE_HEADER: &str = "step    sent     in   +added  cache   out    time  → result";

/// One line of the Trace panel: a prompt, then the requests it took.
enum Trace {
    Turn { seq: usize, text: String },
    Request(Request),
}

/// One model request, for the Trace panel.
#[derive(Default)]
struct Request {
    /// The step in the turn, or `None` for a compaction request.
    step: Option<usize>,
    /// Items sent, §1 to this.
    sent: usize,
    /// `None` until the request finishes.
    usage: Option<Usage>,
    duration_ms: u64,
    /// The tools the reply called, and the estimated tokens of its text.
    calls: Vec<String>,
    text: u64,
    /// For a compaction request, the linter's problems with its plan, once
    /// known; empty when the plan was accepted.
    problems: Option<Vec<String>>,
}

/// Estimated tokens by kind, for the Context panel. The model counts the real
/// total; these show where it goes.
#[derive(Default)]
struct Mix {
    messages: u64,
    reasoning: u64,
    tool_output: u64,
}

pub struct App {
    pub yes: bool,
    /// Tools the user answered "always" for, this session.
    pub always: HashSet<String>,
    /// Approvals saved for this project.
    rules: Rules,
    pub tally: Tally,
    info: Info,
    /// The Prefs being edited, while they have focus.
    prefs: Option<PrefsEdit>,
    /// Saved defaults, which `s` in Prefs updates.
    pub settings: Settings,
    /// Names this server among the saved defaults.
    pub server_key: String,
    /// Whether the compaction size follows the context window, because the
    /// user has not set one.
    compact_auto: bool,
    /// Whether --context-window set the window, for every model.
    window_flag: bool,
    /// The model the window was found for.
    window_model: String,
    entries: Vec<Entry>,
    tools: Vec<ToolRow>,
    mix: Mix,
    /// Every request this run, by turn, for the Trace panel.
    trace: Vec<Trace>,
    /// Whether requests now are compaction's.
    compacting: bool,
    input: Editor,
    prompt_keys: Keys,
    /// Conversation lines scrolled up from the bottom.
    scroll: u16,
    layout: usize,
    side: Panel,
    pending: Option<(Approval, oneshot::Sender<Answer>)>,
    /// Whether the prompt holds the pending memory's text, being rewritten.
    editing: bool,
    /// The prompt's text, set aside while a memory is edited.
    held: String,
    show_why: bool,
    /// What Enter does while a turn runs; Alt-Enter does [`alternative`].
    pub busy: Busy,
    /// Messages for the running turn, read at its next pause.
    steering: Vec<String>,
    /// Prompts to send, in order, once the turn ends.
    queued: VecDeque<String>,
    /// A prompt to send after the turn the user stopped for it.
    restart: Option<String>,
    notes: Notes,
    notes_open: bool,
    /// Keys go to the notes instead of the prompt.
    notes_focus: bool,
    /// Set while a turn runs: when it started and its current request.
    running: Option<(Instant, usize)>,
    /// Items sent with the latest request.
    sent_items: usize,
    items: usize,
}

enum Outcome {
    Done,
    Failed(anyhow::Error),
    Cancelled,
}

impl App {
    pub fn new(agent: &Agent, info: Info, yes: bool, rules: Rules, tally: Tally) -> Self {
        let mut app = Self {
            yes,
            always: HashSet::new(),
            rules,
            tally,
            info,
            prefs: None,
            settings: Settings::default(),
            server_key: String::new(),
            compact_auto: false,
            window_flag: false,
            window_model: agent.model.clone(),
            entries: Vec::new(),
            tools: Vec::new(),
            mix: Mix::default(),
            trace: Vec::new(),
            compacting: false,
            input: Editor::plain(),
            prompt_keys: Keys::Plain,
            scroll: 0,
            layout: 0,
            side: Panel::Diff,
            pending: None,
            editing: false,
            held: String::new(),
            show_why: false,
            busy: Busy::default(),
            steering: Vec::new(),
            queued: VecDeque::new(),
            restart: None,
            notes: Notes::load(),
            notes_open: false,
            notes_focus: false,
            running: None,
            sent_items: 0,
            items: agent.items.len(),
        };
        app.load_history(agent);
        app
    }

    /// Fills the views from a resumed session's items.
    fn load_history(&mut self, agent: &Agent) {
        for (i, item) in agent.items.iter().enumerate() {
            let seq = i + 1;
            match item {
                Item::User { text } => {
                    self.mix.messages += status::estimate(text);
                    self.entries.push(Entry::User {
                        seq,
                        text: text.clone(),
                    });
                }
                Item::Assistant { text, .. } => {
                    self.mix.messages += status::estimate(text);
                    self.entries.push(Entry::Reply(text.clone()));
                }
                Item::Reasoning { summary, .. } => {
                    self.mix.reasoning += status::estimate(summary);
                    if !summary.is_empty() {
                        self.entries.push(Entry::Thinking(summary.clone()));
                    }
                }
                Item::ToolCall { call, .. } => {
                    let summary = serde_json::from_str(&call.arguments)
                        .ok()
                        .zip(agent.tool(&call.name))
                        .map(|(args, tool)| tool.summary(&args))
                        .unwrap_or_else(|| call.arguments.clone());
                    self.tools.push(ToolRow {
                        seq,
                        name: call.name.clone(),
                        summary,
                        state: State::Ok,
                        duration_ms: None,
                        output: String::new(),
                        preview: None,
                    });
                    self.entries.push(Entry::Tool(seq));
                }
                Item::ToolResult { call_id, output } => {
                    self.mix.tool_output += status::estimate(output);
                    let call_seq = agent.items[..i].iter().rposition(
                        |it| matches!(it, Item::ToolCall { call, .. } if &call.id == call_id),
                    );
                    if let Some(row) = call_seq.and_then(|at| self.row(at + 1)) {
                        row.state = if output == DECLINED {
                            State::Declined
                        } else if output == SKIPPED {
                            State::Skipped
                        } else if output.starts_with("Error:") {
                            State::Failed
                        } else {
                            State::Ok
                        };
                        row.output = output.clone();
                    }
                }
                Item::Compaction {
                    before,
                    after,
                    trims,
                    squishes,
                    attempts,
                } => {
                    let event = Event::Compacted {
                        seq,
                        before: *before,
                        after: *after,
                        trims: trims.len(),
                        squishes: squishes.len(),
                        attempts: *attempts,
                    };
                    if let Some((text, error)) = status::compaction_note(&event) {
                        self.note(format!("§{seq} {text}"), error);
                    }
                }
            }
        }
        self.remix(agent);
        if !agent.items.is_empty() {
            self.note(
                format!("Resumed session ({} items).", agent.items.len()),
                false,
            );
        }
    }

    /// Records requests and what they produced, for the Trace panel.
    fn observe_trace(&mut self, event: &Event) {
        let last = self.trace.iter_mut().rev().find_map(|t| match t {
            Trace::Request(r) => Some(r),
            Trace::Turn { .. } => None,
        });
        match event {
            Event::RequestStarted { step, items } => self.trace.push(Trace::Request(Request {
                step: Some(*step),
                sent: *items,
                ..Request::default()
            })),
            Event::CompactionStarted { .. } => self.compacting = true,
            Event::Compacted { .. } | Event::CompactionFailed { .. } => self.compacting = false,
            // Compaction requests report only when they finish.
            Event::RequestFinished { usage, duration_ms } if self.compacting => {
                self.trace.push(Trace::Request(Request {
                    usage: Some(*usage),
                    duration_ms: *duration_ms,
                    ..Request::default()
                }))
            }
            Event::RequestFinished { usage, duration_ms } => {
                if let Some(r) = last {
                    r.usage = Some(*usage);
                    r.duration_ms = *duration_ms;
                }
            }
            Event::CompactionPlan { problems, .. } => {
                if let Some(r) = last {
                    r.problems = Some(problems.clone());
                }
            }
            Event::TextDelta(delta) => {
                if let Some(r) = last {
                    r.text += status::estimate(delta);
                }
            }
            Event::ToolStarted { name, .. } => {
                if let Some(r) = last {
                    r.calls.push(name.clone());
                }
            }
            _ => {}
        }
    }

    /// Recounts the Context panel's parts from what the model sees now,
    /// which compaction shrinks.
    fn remix(&mut self, agent: &Agent) {
        let mut mix = Mix::default();
        for item in calx_core::compaction::request_items(&agent.items) {
            match item {
                Item::User { text } | Item::Assistant { text, .. } => {
                    mix.messages += status::estimate(&text)
                }
                Item::Reasoning { summary, .. } => mix.reasoning += status::estimate(&summary),
                Item::ToolResult { output, .. } => mix.tool_output += status::estimate(&output),
                Item::ToolCall { .. } | Item::Compaction { .. } => {}
            }
        }
        self.mix = mix;
    }

    fn row(&mut self, seq: usize) -> Option<&mut ToolRow> {
        self.tools.iter_mut().rev().find(|r| r.seq == seq)
    }

    fn note(&mut self, text: String, error: bool) {
        self.entries.push(Entry::Note { text, error });
    }

    fn observe(&mut self, event: Event) {
        self.tally.observe(&event);
        self.observe_trace(&event);
        match event {
            Event::RequestStarted { step, items } => {
                if let Some((_, current)) = &mut self.running {
                    *current = step;
                }
                self.sent_items = items;
                self.items = items;
            }
            Event::ReasoningDelta(delta) => {
                self.mix.reasoning += status::estimate(&delta);
                match self.entries.last_mut() {
                    Some(Entry::Thinking(text)) => text.push_str(&delta),
                    _ => self.entries.push(Entry::Thinking(delta)),
                }
            }
            Event::TextDelta(delta) => {
                self.mix.messages += status::estimate(&delta);
                match self.entries.last_mut() {
                    Some(Entry::Reply(text)) => text.push_str(&delta),
                    _ => self.entries.push(Entry::Reply(delta)),
                }
            }
            Event::RequestFinished { .. } => {}
            Event::CompactionStarted { .. }
            | Event::Compacted { .. }
            | Event::CompactionPlan { .. }
            | Event::CompactionFailed { .. } => {
                if let Event::Compacted { seq, .. } = event {
                    self.items = seq;
                }
                if let Some((text, error)) = status::compaction_note(&event) {
                    self.note(text, error);
                }
            }
            Event::Steered { seq, text } => {
                self.mix.messages += status::estimate(&text);
                self.items = seq;
                self.entries.push(Entry::User { seq, text });
            }
            Event::ToolStarted {
                seq, name, summary, ..
            } => {
                self.items = self.items.max(seq);
                self.tools.push(ToolRow {
                    seq,
                    name,
                    summary,
                    state: State::Running,
                    duration_ms: None,
                    output: String::new(),
                    preview: None,
                });
                self.entries.push(Entry::Tool(seq));
            }
            Event::ToolFinished {
                seq,
                output,
                is_error,
                duration_ms,
                ..
            } => {
                self.mix.tool_output += status::estimate(&output);
                if let Some(row) = self.row(seq) {
                    row.state = match (output.as_str(), is_error) {
                        (DECLINED, _) => State::Declined,
                        (SKIPPED, _) => State::Skipped,
                        (_, true) => State::Failed,
                        _ => State::Ok,
                    };
                    row.duration_ms = Some(duration_ms);
                    row.output = output;
                }
            }
        }
    }

    fn ask(&mut self, ask: Approval, answer: oneshot::Sender<Answer>) {
        if let Some(row) = self.row(ask.seq) {
            row.state = State::Waiting;
            row.preview = ask.preview.clone();
        }
        // A fetch's preview is where the request goes, not a diff.
        if ask.preview.is_some() && ask.name != FETCH {
            self.side = Panel::Diff;
        }
        self.scroll = 0;
        self.show_why = false;
        self.pending = Some((ask, answer));
    }

    /// Answers the pending approval; `always` also allows the tool for the
    /// rest of the session.
    fn answer(&mut self, yes: bool, always: bool) {
        self.reply(yes.into(), always);
    }

    fn reply(&mut self, answer: Answer, always: bool) {
        if let Some((ask, tx)) = self.pending.take() {
            if always && let Some(key) = session_key(&ask) {
                self.always.insert(key);
            }
            if let Some(row) = self.row(ask.seq) {
                row.state = State::Running;
            }
            let _ = tx.send(answer);
        }
    }

    /// Whether the pending approval is one that asks every time, a memory.
    fn pending_always_asks(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(ask, _)| session_key(ask).is_none())
    }

    /// The rule `p` would save for the pending approval.
    fn suggested_rule(&self) -> Option<Rule> {
        let (ask, _) = self.pending.as_ref()?;
        Rule::suggest(self.rules.project(), ask)
    }

    /// Saves a rule allowing the pending call in this project, and runs it.
    fn allow_in_project(&mut self) {
        let Some(rule) = self.suggested_rule() else {
            return;
        };
        let label = rule.label();
        match self.rules.add(rule) {
            Ok(()) => self.note(format!("Saved: always {label} in this project."), false),
            Err(e) => self.note(format!("could not save the rule: {e:#}"), true),
        }
        self.answer(true, false);
    }

    /// Keys that work while a turn runs and when idle. Returns whether it used the key.
    fn common_key(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.scroll = self.scroll.saturating_add(1)
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.scroll = self.scroll.saturating_sub(1)
            }
            KeyCode::Tab => self.side = cycle(&Panel::ALL, self.side, 1),
            KeyCode::BackTab => self.side = cycle(&Panel::ALL, self.side, Panel::ALL.len() - 1),
            KeyCode::Char('l') if ctrl => self.layout = (self.layout + 1) % LAYOUTS.len(),
            // Opens the notes, then closes them; from the prompt it moves into open notes.
            KeyCode::Char('n') if ctrl => {
                if self.notes_open && self.notes_focus {
                    self.notes_open = false;
                    self.leave_notes();
                } else {
                    self.notes_open = true;
                    self.notes_focus = true;
                }
            }
            _ => return false,
        }
        true
    }

    fn leave_notes(&mut self) {
        self.notes_focus = false;
        if let Err(e) = self.notes.save() {
            self.note(format!("could not save notes: {e:#}"), true);
        }
    }

    /// Edits the notes while they have focus. Returns whether it used the key.
    fn notes_key(&mut self, key: &KeyEvent) -> bool {
        if !self.notes_focus {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            // Esc leaves insert mode first, as in vim, then the notes.
            KeyCode::Esc if self.notes.editor.is_normal_mode() => self.leave_notes(),
            // Moves the last paragraph into the prompt, where Enter sends it.
            KeyCode::Char('s') if ctrl => {
                if let Some(draft) = self.notes.take_draft() {
                    if !self.input.is_empty() {
                        self.input.paste("\n");
                    }
                    self.input.paste(&draft);
                }
                self.leave_notes();
            }
            _ => self.notes.editor.key(*key),
        }
        true
    }

    /// Pasted text goes to whichever of the notes and the prompt has focus.
    fn paste(&mut self, text: &str) {
        if self.notes_focus {
            self.notes.editor.paste(text);
        } else {
            self.input.paste(text);
        }
    }

    /// Prompt keys that work idle and during a turn. Returns whether it used the key.
    fn prompt_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => return false,
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => return false,
            KeyCode::Char('u') if ctrl => {
                self.input.set("");
            }
            KeyCode::Char('c' | 'd') if ctrl => return false,
            _ => self.input.key(key),
        }
        true
    }

    /// Sets which keys the prompt edits with.
    pub fn set_prompt_keys(&mut self, keys: Keys) {
        self.prompt_keys = keys;
        self.input = Editor::prompt(keys);
    }

    /// Handles a key during a turn. Returns true to stop the turn.
    fn running_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return true;
        }
        // In the notes, Esc only leaves them, and y or n is just text.
        if self.common_key(&key) || self.notes_key(&key) || self.prefs_key(&key) {
            return false;
        }
        if self.editing {
            match key.code {
                // Back to the question; what was typed before comes back.
                KeyCode::Esc => {
                    self.editing = false;
                    let typed = std::mem::take(&mut self.held);
                    self.input.set(&typed);
                }
                KeyCode::Enter if !key.modifiers.contains(KeyModifiers::ALT) => {
                    let text = self.input.take().trim().to_string();
                    self.editing = false;
                    let typed = std::mem::take(&mut self.held);
                    self.input.set(&typed);
                    if !text.is_empty() {
                        self.reply(Answer::Edited(text), false);
                    }
                }
                _ => self.input.key(key),
            }
            return false;
        }
        if self.pending.is_some() {
            match key.code {
                KeyCode::Esc => return true,
                KeyCode::Char('e') => {
                    let text = self
                        .pending
                        .as_ref()
                        .and_then(|(ask, _)| ask.editable.clone());
                    if let Some(text) = text {
                        // The prompt edits the memory; what was typed waits.
                        self.held = self.input.take();
                        self.input.set(&text);
                        self.editing = true;
                    }
                }
                KeyCode::Char('y') => self.answer(true, false),
                KeyCode::Char('a') if !self.pending_always_asks() => self.answer(true, true),
                KeyCode::Char('p') => self.allow_in_project(),
                KeyCode::Char('n') => self.answer(false, false),
                KeyCode::Char('?') => self.show_why = !self.show_why,
                _ => {}
            }
            return false;
        }
        let empty = self.input.is_empty();
        let vim = self.prompt_keys == Keys::Vim;
        match key.code {
            // With vim keys, Esc leaves insert mode first. Then, or with plain
            // keys, it clears what you are typing, and then stops the turn.
            KeyCode::Esc if vim && !self.input.is_normal_mode() => self.input.key(key),
            KeyCode::Esc if empty => return true,
            KeyCode::Esc if vim => {}
            KeyCode::Esc => {
                self.input.set("");
            }
            KeyCode::Enter => {
                let mode = if key.modifiers.contains(KeyModifiers::ALT) {
                    alternative(self.busy)
                } else {
                    self.busy
                };
                return self.send_while_busy(mode);
            }
            // Takes back the last message not yet delivered.
            KeyCode::Char('u') if ctrl && empty => {
                if let Some(text) = self.steering.pop().or_else(|| self.queued.pop_back()) {
                    self.input.set(&text);
                }
            }
            _ => {
                self.prompt_key(key);
            }
        }
        false
    }

    /// Sends what was typed during a turn. Returns true to stop the turn.
    fn send_while_busy(&mut self, mode: Busy) -> bool {
        let text = self.input.take().trim().to_string();
        if text.is_empty() {
            return false;
        }
        match mode {
            Busy::Steer => self.steering.push(text),
            Busy::Queue => self.queued.push_back(text),
            Busy::Stop => {
                self.restart = Some(text);
                return true;
            }
        }
        false
    }

    // Drawing.

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        // The prompt grows with its text, up to a third of the screen.
        let rows = self
            .input
            .rows(area.width.saturating_sub(2))
            .clamp(1, (area.height / 3).max(1));
        let [header, body, footer, input] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(rows),
        ])
        .areas(area);

        let arrangement = arrange(area.width, self.layout, self.side);
        let where_ = match &arrangement {
            Arrangement::Tiles(_) => {
                format!(
                    "layout: {} · Ctrl-L next · Ctrl-N notes · Ctrl-P prefs",
                    LAYOUTS[self.layout].0
                )
            }
            Arrangement::ReadingRoom(_) => {
                "reading room · Tab next panel · Ctrl-N notes · Ctrl-P prefs".to_string()
            }
        };
        let effort = self.info.effort.as_deref().unwrap_or("no reasoning");
        self.split_line(
            f,
            header,
            vec![
                Span::styled("calx", Style::new().fg(AMBER).add_modifier(Modifier::BOLD)),
                dim(format!(
                    " · {} · {} · {effort} · {}",
                    &self.info.session_id[..8],
                    self.info.model,
                    self.info.cwd
                )),
            ],
            vec![dim(where_)],
        );

        match arrangement {
            Arrangement::Tiles([under, top, bottom]) => {
                // No layout shows Prefs, so editing them borrows the top tile.
                let top = if self.prefs.is_some() {
                    Panel::Prefs
                } else {
                    top
                };
                let [left, right] =
                    Layout::horizontal([Constraint::Percentage(56), Constraint::Fill(1)])
                        .areas(body);
                let [conv, low] =
                    Layout::vertical([Constraint::Fill(1), Constraint::Percentage(34)]).areas(left);
                let [up, down] =
                    Layout::vertical([Constraint::Percentage(55), Constraint::Fill(1)])
                        .areas(right);
                self.conversation(f, conv);
                self.panel(f, low, under, false);
                self.panel(f, up, top, false);
                if self.notes_open {
                    self.notes_aside(f, down);
                } else {
                    self.panel(f, down, bottom, false);
                }
            }
            Arrangement::ReadingRoom(side) => {
                let [conv, panel] =
                    Layout::horizontal([Constraint::Percentage(62), Constraint::Fill(1)])
                        .areas(body);
                self.conversation(f, conv);
                if self.notes_open {
                    self.notes_aside(f, panel);
                } else {
                    self.panel(f, panel, side, true);
                }
            }
        }

        self.footer(f, footer);
        self.input_line(f, input);
    }

    /// One line with text on the left and on the right.
    fn split_line(&self, f: &mut Frame, area: Rect, left: Vec<Span>, right: Vec<Span>) {
        f.render_widget(
            Paragraph::new(Line::from(right)).alignment(Alignment::Right),
            area,
        );
        f.render_widget(Paragraph::new(Line::from(left)), area);
    }

    fn footer(&self, f: &mut Frame, area: Rect) {
        let t = &self.tally;
        let ctx = t.last.input_tokens;
        let cache = t
            .cache_percent()
            .map(|p| format!(" · cache {p}%"))
            .unwrap_or_default();
        let left = vec![
            dim(format!("§{} · ctx ", self.items + 1)),
            Span::styled(status::tokens(ctx), Style::new().fg(LAPIS)),
            dim(format!(" {}%{cache}", ctx * 100 / t.window())),
        ];
        let open = status::legs(t.exposure)
            .iter()
            .filter(|(_, on)| *on)
            .count();
        let color = if open == 3 { BRICK } else { AMBER };
        let mut right = Vec::new();
        for (name, on) in status::legs(t.exposure) {
            right.push(dim(format!("  {name} ")));
            right.push(if on {
                Span::styled("●", Style::new().fg(color))
            } else {
                dim("○")
            });
        }
        self.split_line(f, area, left, right);
    }

    /// The notes, in place of the side panel or the lower right tile.
    fn notes_aside(&mut self, f: &mut Frame, area: Rect) {
        let (border, hint) = if self.notes_focus {
            (VERDIGRIS, " Esc Esc leaves · Ctrl-S to prompt ")
        } else {
            (Color::DarkGray, " Ctrl-N to edit ")
        };
        let block = Block::bordered()
            .border_style(Style::new().fg(border))
            .title(Span::styled(" Notes ", Style::new().fg(AMBER)))
            .title_bottom(dim(hint));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if self.notes.editor.is_empty() && !self.notes_focus {
            let hint =
                "Notes for you, never sent to the model. Draft a prompt in the last paragraph.";
            f.render_widget(Paragraph::new(dim(hint)).wrap(Wrap { trim: false }), inner);
        } else {
            let focused = self.notes_focus;
            self.notes.editor.render(f, inner, focused);
        }
    }

    fn input_line(&mut self, f: &mut Frame, area: Rect) {
        let rule = self.suggested_rule();
        let line = match (&self.pending, self.running) {
            (Some(_), _) if self.editing => {
                let [mark, text] =
                    Layout::horizontal([Constraint::Length(2), Constraint::Fill(1)]).areas(area);
                f.render_widget(Span::styled("✎ ", Style::new().fg(CLAY)), mark);
                self.input.render(f, text, true);
                return;
            }
            (Some((ask, _)), _) => {
                let mut spans = vec![
                    bold(question(&ask.name)),
                    Span::raw("  "),
                    bold("y"),
                    Span::raw(" yes  "),
                    bold("n"),
                    Span::raw(" no  "),
                ];
                if ask.editable.is_some() {
                    spans.extend([bold("e"), Span::raw(" edit first  ")]);
                }
                match session_key(ask) {
                    Some(key) if key != ask.name => spans.extend([
                        bold("a"),
                        Span::raw(format!(" always {key} this session  ")),
                    ]),
                    Some(_) => spans.extend([bold("a"), Span::raw(" always this session  ")]),
                    None => {}
                }
                if let Some(rule) = &rule {
                    spans.push(bold("p"));
                    spans.push(Span::raw(format!(
                        " always {} in this project  ",
                        rule.label()
                    )));
                }
                spans.extend([bold("?"), Span::raw(" why  "), dim("· Esc stops the turn")]);
                Line::from(spans)
            }
            (None, Some((started, step))) if self.input.is_empty() => Line::from(dim(format!(
                "working · request {step} · {} · type and Enter to {}, Alt-Enter to {} · Esc stops",
                status::duration(started.elapsed().as_millis() as u64),
                self.busy.name(),
                alternative(self.busy).name(),
            ))),
            (None, _) => {
                let [mark, text] =
                    Layout::horizontal([Constraint::Length(2), Constraint::Fill(1)]).areas(area);
                // Vim's normal mode shows in the margin.
                let mark_span = if self.input.is_normal_mode() {
                    Span::styled("N ", Style::new().fg(Color::Black).bg(AMBER))
                } else {
                    Span::styled("> ", Style::new().fg(AMBER).add_modifier(Modifier::BOLD))
                };
                f.render_widget(mark_span, mark);
                let focused = !self.notes_focus;
                self.input.render(f, text, focused);
                return;
            }
        };
        f.render_widget(Paragraph::new(line), area);
    }

    fn conversation(&self, f: &mut Frame, area: Rect) {
        let block = Block::bordered()
            .border_style(Style::new().fg(Color::DarkGray))
            .title(Span::styled(" Conversation ", Style::new().fg(AMBER)));
        let inner = block.inner(area);
        f.render_widget(block, area);
        let paragraph =
            Paragraph::new(Text::from(self.conversation_lines())).wrap(Wrap { trim: false });
        let total = paragraph.line_count(inner.width) as u16;
        let top = total
            .saturating_sub(inner.height)
            .saturating_sub(self.scroll);
        f.render_widget(paragraph.scroll((top, 0)), inner);
    }

    fn conversation_lines(&self) -> Vec<Line<'_>> {
        let mut lines = Vec::new();
        for entry in &self.entries {
            match entry {
                Entry::User { seq, text } => {
                    lines.push(Line::default());
                    let mut first = true;
                    for l in text.lines() {
                        let margin = if first {
                            format!("§{seq:<4}")
                        } else {
                            " ".repeat(5)
                        };
                        let label = if first { "you " } else { "    " };
                        lines.push(Line::from(vec![
                            dim(margin),
                            Span::styled(label, Style::new().fg(PLUM).add_modifier(Modifier::BOLD)),
                            Span::raw(l),
                        ]));
                        first = false;
                    }
                }
                Entry::Thinking(text) => {
                    for (i, l) in text.trim().lines().enumerate() {
                        let label = if i == 0 { "     think " } else { "          " };
                        lines.push(Line::from(dim(format!("{label}{l}"))));
                    }
                }
                Entry::Reply(text) => {
                    lines.push(Line::default());
                    for l in text.lines() {
                        lines.push(Line::from(vec![Span::raw("     "), Span::raw(l)]));
                    }
                }
                Entry::Tool(seq) => {
                    let Some(row) = self.tools.iter().rev().find(|r| r.seq == *seq) else {
                        continue;
                    };
                    let mut spans = vec![
                        dim(format!("§{seq:<4}")),
                        Span::styled(format!("▸ {} ", row.name), Style::new().fg(VERDIGRIS)),
                        Span::raw(one_line(&row.summary, 70)),
                        Span::raw("  "),
                    ];
                    spans.extend(state_spans(row));
                    lines.push(Line::from(spans));
                    let waiting = self.pending.as_ref().is_some_and(|(a, _)| a.seq == *seq);
                    if waiting {
                        for l in row.preview.iter().flat_map(|p| p.lines()).take(12) {
                            lines.push(Line::from(vec![Span::raw("       "), diff_span(l)]));
                        }
                        if let Some((ask, _)) = &self.pending
                            && let Some(warning) = warning(ask)
                        {
                            lines.push(Line::from(Span::styled(
                                format!("       {warning}"),
                                Style::new().fg(CLAY),
                            )));
                        }
                        if let Some((ask, _)) = &self.pending
                            && self.show_why
                        {
                            lines.push(Line::from(dim(format!(
                                "       {}",
                                status::why(&ask.name, ask.exposure)
                            ))));
                        }
                    } else if let Some(first) = row.output.lines().next()
                        && !matches!(row.state, State::Declined | State::Skipped)
                    {
                        let style = if row.state == State::Failed {
                            Style::new().fg(BRICK)
                        } else {
                            Style::new().fg(Color::DarkGray)
                        };
                        lines.push(Line::from(Span::styled(
                            format!("       {}", one_line(first, 100)),
                            style,
                        )));
                    }
                }
                Entry::Note { text, error } => {
                    let style = if *error {
                        Style::new().fg(BRICK)
                    } else {
                        Style::new().fg(Color::DarkGray)
                    };
                    lines.push(Line::from(Span::styled(format!("     {text}"), style)));
                }
            }
        }
        let waiting = self
            .steering
            .iter()
            .map(|t| ("steer, at the next pause", t))
            .chain(self.queued.iter().map(|t| ("queued, after this turn", t)));
        for (label, text) in waiting {
            lines.push(Line::from(vec![
                Span::styled(format!("     ↳ {label}: "), Style::new().fg(CLAY)),
                Span::raw(one_line(text, 200)),
            ]));
        }
        lines
    }

    fn panel(&self, f: &mut Frame, area: Rect, panel: Panel, tabs: bool) {
        let all_tabs: usize = Panel::ALL
            .iter()
            .map(|p| p.title().len() + 1)
            .sum::<usize>()
            + 1;
        let title = if tabs && all_tabs + 2 > area.width as usize {
            // Too narrow for every tab: the current one, and where it is.
            let at = Panel::ALL.iter().position(|p| *p == panel).unwrap_or(0) + 1;
            Line::from(vec![
                Span::styled(format!(" ‹ {} › ", panel.title()), Style::new().fg(AMBER)),
                dim(format!("{at}/{} · Tab ", Panel::ALL.len())),
            ])
        } else if tabs {
            let mut spans = vec![Span::raw(" ")];
            for p in Panel::ALL {
                let style = if p == panel {
                    Style::new().fg(AMBER)
                } else {
                    Style::new().fg(Color::DarkGray)
                };
                spans.push(Span::styled(format!("{} ", p.title()), style));
            }
            Line::from(spans)
        } else {
            Line::from(Span::styled(
                format!(" {} ", panel.title()),
                Style::new().fg(AMBER),
            ))
        };
        let block = Block::bordered()
            .border_style(Style::new().fg(Color::DarkGray))
            .title(title);
        let mut inner = block.inner(area);
        f.render_widget(block, area);
        // The Trace columns' header stays put while the rows scroll under it.
        if panel == Panel::Trace && !self.trace.is_empty() && inner.height > 1 {
            let header = Rect { height: 1, ..inner };
            f.render_widget(Paragraph::new(Line::from(dim(TRACE_HEADER))), header);
            inner.y += 1;
            inner.height -= 1;
        }
        let width = inner.width as usize;
        let (lines, stick_to_bottom) = match panel {
            Panel::Diff => (self.diff_lines(), false),
            Panel::Tools => (self.tool_lines(width), true),
            Panel::Stats => (self.stats_lines(width), false),
            Panel::Context => (self.context_lines(width), false),
            Panel::Inspect => (self.self_lines(width), false),
            Panel::Prefs => (self.prefs_lines(width), false),
            Panel::Trace => (self.trace_lines(), true),
            Panel::Memory => (self.memory_lines(), false),
        };
        let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
        let top = if stick_to_bottom {
            (paragraph.line_count(inner.width) as u16).saturating_sub(inner.height)
        } else {
            0
        };
        f.render_widget(paragraph.scroll((top, 0)), inner);
    }

    /// The pending change, or else the latest one, then the earlier ones.
    fn diff_lines(&self) -> Vec<Line<'_>> {
        let with_preview: Vec<&ToolRow> = self
            .tools
            .iter()
            .filter(|r| r.preview.is_some() && r.name != FETCH)
            .collect();
        let Some(shown) = with_preview
            .iter()
            .find(|r| r.state == State::Waiting)
            .or(with_preview.last())
        else {
            return vec![
                dim("No changes yet. Edits and writes show here before you approve them.").into(),
            ];
        };
        let preview = shown.preview.as_deref().unwrap_or_default();
        let added = preview.lines().filter(|l| l.starts_with('+')).count();
        let removed = preview.lines().filter(|l| l.starts_with('-')).count();
        let mut lines = vec![Line::from(vec![
            bold(format!("{} ", shown.summary)),
            dim(format!("§{} ", shown.seq)),
            Span::styled(format!("+{added} "), Style::new().fg(SAGE)),
            Span::styled(format!("−{removed}  "), Style::new().fg(BRICK)),
        ])];
        lines[0].spans.extend(state_spans(shown));
        lines.extend(preview.lines().map(|l| Line::from(diff_span(l))));
        let earlier: Vec<&&ToolRow> = with_preview.iter().filter(|r| r.seq != shown.seq).collect();
        if !earlier.is_empty() {
            lines.push(Line::default());
            lines.push(dim("earlier this run").into());
            for r in earlier.iter().rev().take(8) {
                let mut spans = vec![
                    dim(format!("§{:<4}", r.seq)),
                    Span::raw(format!("{}  ", r.summary)),
                ];
                spans.extend(state_spans(r));
                lines.push(Line::from(spans));
            }
        }
        lines
    }

    fn tool_lines(&self, width: usize) -> Vec<Line<'_>> {
        if self.tools.is_empty() {
            return vec![dim("No tool calls yet.").into()];
        }
        // The name column fits the longest name shown, such as
        // search_sessions, plus a gap, up to 16 columns.
        let name = self
            .tools
            .iter()
            .map(|r| r.name.chars().count())
            .max()
            .unwrap_or(0)
            .clamp(4, 16)
            + 2;
        // § 5, then the name, then time 9 and state 8.
        let target = width.saturating_sub(5 + name + 9 + 8).max(8);
        let mut lines = vec![
            dim(format!(
                "{:<5}{:<name$}{:<target$}{:>8} {}",
                "§", "tool", "target", "time", "state"
            ))
            .into(),
        ];
        for r in &self.tools {
            let time = r.duration_ms.map(status::duration).unwrap_or_default();
            let (state, color) = match r.state {
                State::Running => ("running", Color::DarkGray),
                State::Waiting => ("waiting", CLAY),
                State::Ok => ("ok", SAGE),
                State::Failed => ("failed", BRICK),
                State::Declined => ("declined", Color::DarkGray),
                State::Skipped => ("skipped", Color::DarkGray),
            };
            lines.push(Line::from(vec![
                Span::raw(format!(
                    "{:<5}{:<name$}{:<target$}{:>8} ",
                    r.seq,
                    one_line(&r.name, name - 2),
                    one_line(&r.summary, target.saturating_sub(2)),
                    time
                )),
                Span::styled(state, Style::new().fg(color)),
            ]));
        }
        lines
    }

    /// Every request this run: what it sent, what it cost, and what came
    /// back, so a slow or expensive turn can be read step by step.
    fn trace_lines(&self) -> Vec<Line<'_>> {
        if self.trace.is_empty() {
            return vec![dim("No requests yet this run.").into()];
        }
        let mut lines = Vec::new();
        let mut previous_in = 0;
        for t in &self.trace {
            let r = match t {
                Trace::Turn { seq, text } => {
                    lines.push(Line::from(vec![
                        bold(format!("§{seq} ")),
                        Span::raw(one_line(text, 80)),
                    ]));
                    continue;
                }
                Trace::Request(r) => r,
            };
            let (what, sent) = match r.step {
                Some(step) => (format!("{step:<4}"), format!("§1–§{}", r.sent)),
                None => ("plan".to_string(), String::new()),
            };
            let mut spans = vec![Span::raw(format!("{what}{sent:>8}"))];
            let Some(u) = r.usage else {
                spans.push(dim("  waiting for the model…"));
                lines.push(Line::from(spans));
                continue;
            };
            let added = match r.step {
                Some(_) if previous_in > 0 => {
                    let d = u.input_tokens as i64 - previous_in as i64;
                    let sign = if d < 0 { "−" } else { "+" };
                    format!("{sign}{}", status::tokens(d.unsigned_abs()))
                }
                _ => String::new(),
            };
            if r.step.is_some() {
                previous_in = u.input_tokens;
            }
            let cache = match u.input_tokens {
                0 => "–".to_string(),
                n => format!("{}%", u.cached_input_tokens * 100 / n),
            };
            spans.push(Span::raw(format!(
                "{:>7}{:>9}{:>7}{:>6}{:>8}  ",
                status::tokens(u.input_tokens),
                added,
                cache,
                status::tokens(u.output_tokens),
                status::duration(r.duration_ms),
            )));
            match &r.problems {
                Some(p) if p.is_empty() => {
                    spans.push(Span::styled("→ plan accepted", Style::new().fg(SAGE)))
                }
                Some(_) => spans.push(Span::styled("→ plan refused", Style::new().fg(CLAY))),
                None if r.step.is_none() => spans.push(dim("→ planning")),
                None if !r.calls.is_empty() => {
                    spans.push(Span::raw(format!("→ {}", r.calls.join(", "))))
                }
                None if r.text > 0 => spans.push(Span::raw(format!(
                    "→ reply, ~{} tok",
                    status::tokens(r.text)
                ))),
                None => spans.push(dim("→ nothing")),
            }
            lines.push(Line::from(spans));
            for problem in r.problems.iter().flatten() {
                lines.push(Line::from(Span::styled(
                    format!("        · {problem}"),
                    Style::new().fg(CLAY),
                )));
            }
        }
        lines
    }

    /// What calx remembers for you and this project, read fresh from the
    /// database so it shows memories saved during this session.
    fn memory_lines(&self) -> Vec<Line<'_>> {
        let project = crate::marginalia::project_here();
        let memories =
            calx_core::session::Sessions::open().and_then(|db| db.memories(Some(&project)));
        let mut lines = Vec::new();
        match memories {
            Err(e) => lines.push(Line::from(Span::styled(
                format!("{e:#}"),
                Style::new().fg(BRICK),
            ))),
            Ok(all) if all.is_empty() => lines.push(dim("No memories yet.").into()),
            Ok(all) => {
                for m in all {
                    let scope = if m.project.is_some() { "here" } else { "you " };
                    let mut spans = vec![
                        dim(format!("{:>3} ", m.id)),
                        Span::styled(format!("{scope} "), Style::new().fg(PLUM)),
                        Span::raw(m.text.replace('\n', " ")),
                    ];
                    if m.untrusted {
                        spans.push(Span::styled(
                            "  ! after untrusted content",
                            Style::new().fg(CLAY),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
            }
        }
        lines.extend([
            Line::default(),
            dim("/remember TEXT for you, /remember-here TEXT for this project, /forget N, /memories. calx asks before saving any memory it suggests, even with -y. `calx memory --search WORDS` searches past sessions.").into(),
        ]);
        lines
    }

    fn stats_lines(&self, width: usize) -> Vec<Line<'_>> {
        let t = &self.tally;
        let row = |label: &str, value: String| kv(label, value, width);
        vec![
            row("requests this turn", t.turn_requests.to_string()),
            row("requests this run", t.session_requests.to_string()),
            row(
                "model / tool time this turn",
                format!(
                    "{} / {}",
                    status::duration(t.turn_model_ms),
                    status::duration(t.turn_tool_ms)
                ),
            ),
            row(
                "cache hit, last request",
                t.cache_percent()
                    .map(|p| format!("{p}%"))
                    .unwrap_or("–".into()),
            ),
            row(
                "in · cached · out, this run",
                format!(
                    "{} · {} · {}",
                    status::tokens(t.session.input_tokens),
                    status::tokens(t.session.cached_input_tokens),
                    status::tokens(t.session.output_tokens)
                ),
            ),
            row("input tokens per request", sparkline(&t.history, 24)),
        ]
    }

    fn context_lines(&self, width: usize) -> Vec<Line<'_>> {
        let total = self.tally.last.input_tokens;
        let system = status::estimate(&self.info.system) + self.info.tool_tokens;
        let known = system + self.mix.messages + self.mix.reasoning + self.mix.tool_output;
        let mut parts = vec![
            ("system, tools", system),
            ("messages", self.mix.messages),
            ("reasoning text", self.mix.reasoning),
            ("tool output", self.mix.tool_output),
        ];
        if total > known {
            parts.push(("other, encrypted", total - known));
        }
        let max = parts.iter().map(|p| p.1).max().unwrap_or(1).max(1);
        let bar_room = width.saturating_sub(16 + 8).clamp(4, 24) as u64;
        let mut lines = vec![Line::from(vec![
            bold(if total > 0 {
                status::tokens(total)
            } else {
                "–".into()
            }),
            dim(format!(" of {} · last request", self.tally.window_label())),
        ])];
        // One pigment per part, so the bars read as a key to the total.
        let colors = [STONE, PLUM, AMBER, VERDIGRIS, SLATE];
        for ((label, n), color) in parts.into_iter().zip(colors) {
            let bar = "█".repeat(((n * bar_room).div_ceil(max)) as usize);
            lines.push(Line::from(vec![
                Span::raw(format!("{label:<16}")),
                Span::styled(
                    format!("{bar:<w$}", w = bar_room as usize),
                    Style::new().fg(color),
                ),
                Span::raw(format!(" ~{}", status::tokens(n))),
            ]));
        }
        if let Some(big) = self
            .tools
            .iter()
            .max_by_key(|r| r.output.len())
            .filter(|r| !r.output.is_empty())
        {
            lines.push(
                dim(format!(
                    "largest: §{} {} output ~{}",
                    big.seq,
                    big.name,
                    status::tokens(status::estimate(&big.output))
                ))
                .into(),
            );
        }
        lines.push(dim("Parts are estimates at 4 characters a token.").into());
        lines
    }

    /// How calx is running, to understand it and to improve it.
    fn self_lines(&self, width: usize) -> Vec<Line<'_>> {
        let i = &self.info;
        let row = |label: &str, value: String| kv(label, value, width);
        let mut lines = vec![
            row(
                "calx",
                format!("{} · pid {}", env!("CARGO_PKG_VERSION"), std::process::id()),
            ),
            row(
                "up",
                status::duration(i.started.elapsed().as_millis() as u64),
            ),
            row("session", i.session_id.clone()),
            row("items", self.items.to_string()),
            row("last request sent", format!("§1–§{}", self.sent_items)),
            row("step limit per prompt", MAX_STEPS.to_string()),
            row("home", i.home.clone()),
            row("notes", self.notes.path()),
            Line::default(),
            dim("tools (P private · U untrusted · E egress)").into(),
        ];
        for (name, e, asks) in &i.tools {
            let legs = format!(
                "{}{}{}",
                if e.private { "P" } else { "·" },
                if e.untrusted { "U" } else { "·" },
                if e.egress { "E" } else { "·" }
            );
            let policy = if self.yes && yes_covers(name, *e) {
                "runs (-y)".to_string()
            } else if !asks {
                "runs".to_string()
            } else if self.always.contains(*name) {
                "runs (always)".to_string()
            } else {
                match self.rules.here().filter(|r| r.tool == *name).count() {
                    0 => "asks".to_string(),
                    1 => "asks, 1 rule".to_string(),
                    n => format!("asks, {n} rules"),
                }
            };
            lines.push(kv(name, format!("{legs}  {policy}"), width));
        }
        lines.push(Line::default());
        lines.push(
            dim(format!(
                "system prompt, ~{} tokens",
                status::tokens(status::estimate(&i.system))
            ))
            .into(),
        );
        lines.extend(i.system.lines().map(|l| Line::from(Span::raw(l))));
        lines
    }

    fn prefs_lines(&self, width: usize) -> Vec<Line<'_>> {
        let i = &self.info;
        let row = |label: &str, value: String| kv(label, value, width);
        let mut always: Vec<&str> = self.always.iter().map(String::as_str).collect();
        always.sort();
        let values = [
            i.model.clone(),
            i.effort.clone().unwrap_or("none (not sent)".into()),
            i.compact_at
                .map_or("never".into(), |n| format!("{} tokens", status::tokens(n))),
            if self.yes {
                "none: tools run without asking".into()
            } else {
                "ask".into()
            },
            format!(
                "{} (Alt-Enter: {})",
                self.busy.name(),
                alternative(self.busy).name()
            ),
            match self.prompt_keys {
                Keys::Plain => "plain".into(),
                Keys::Vim => "vim".into(),
            },
            LAYOUTS[self.layout].0.to_string(),
            self.tally.window_label(),
        ];
        let mut lines = Vec::new();
        for (n, (label, value)) in PREFS.iter().zip(values).enumerate() {
            let selected = self.prefs.as_ref().filter(|e| e.row == n);
            let value = match selected.and_then(|e| e.text.as_ref()) {
                Some(text) => format!("{text}▏"),
                None => value,
            };
            let mut line = row(label, value);
            if selected.is_some() {
                line = line.style(Style::new().add_modifier(Modifier::REVERSED));
            } else if n == 3 && self.yes {
                line = line.style(Style::new().fg(BRICK));
            }
            lines.push(line);
        }
        lines.push(Line::default());
        lines.push(
            dim(format!(
                "approval rules for {}",
                self.rules.project().display()
            ))
            .into(),
        );
        let indices = self.rules.here_indices();
        let add = PREFS.len() + indices.len();
        for (n, at) in (PREFS.len()..).zip(indices.iter().chain([&usize::MAX])) {
            let selected = self.prefs.as_ref().filter(|e| e.row == n);
            let typed = selected.and_then(|e| e.text.as_ref());
            let mut line = match (self.rules.rules.get(*at), typed) {
                (Some(r), Some(text)) => row(&r.tool, format!("`{text}▏ …`")),
                (Some(r), None) => row(&r.tool, format!("always {}", r.label())),
                (None, Some(text)) => row("shell", format!("`{text}▏ …`")),
                (None, None) if self.prefs.is_some() || n == add && indices.is_empty() => {
                    dim(if indices.is_empty() {
                        "none yet · + add a shell rule"
                    } else {
                        "+ add a shell rule"
                    })
                    .into()
                }
                (None, None) => continue,
            };
            if selected.is_some() {
                line = line.style(Style::new().add_modifier(Modifier::REVERSED));
            }
            lines.push(line);
        }
        lines.push(if self.prefs.is_some() {
            Line::from(Span::styled(
                "↑↓ choose · ←→ or Enter change · d remove a rule · s save as defaults · Esc done",
                Style::new().fg(VERDIGRIS),
            ))
        } else {
            dim("Ctrl-P changes these, from the next request on.").into()
        });
        lines.extend([
            Line::default(),
            row("backend", i.backend.clone()),
            row("shell", i.shell.clone()),
            row("always this session", if always.is_empty() { "–".into() } else { always.join(", ") }),
            Line::default(),
            dim("A shell rule allows commands starting with its words, never ones with shell syntax; an edit or write rule allows files in the project outside .git. `calx rules` lists every project's.").into(),
            dim("Saved defaults are in settings.json in the calx home; the model and effort are saved for this server only, and approvals never. A flag or CALX_ variable overrides a saved default. The backend comes from --api, --base-url, --key, and --gateway; the shell from CALX_SHELL.").into(),
        ]);
        lines
    }

    /// Edits the Prefs while they have focus (Ctrl-P). Returns whether it used the key.
    fn prefs_key(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('p') {
            if self.prefs.take().is_none() {
                self.prefs = Some(PrefsEdit::default());
                self.side = Panel::Prefs;
            }
            return true;
        }
        let Some(edit) = &mut self.prefs else {
            return false;
        };
        let row = edit.row;
        if let Some(text) = &mut edit.text {
            match key.code {
                KeyCode::Char(c) if !ctrl => text.push(c),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Esc => edit.text = None,
                KeyCode::Enter => {
                    let text = edit.text.take().unwrap_or_default();
                    self.set_pref(row, text.trim());
                }
                _ => {}
            }
            return true;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => edit.row = row.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                edit.row = (row + 1).min(PREFS.len() + self.rules.here_indices().len())
            }
            KeyCode::Char('d') if !ctrl => self.remove_rule(row),
            KeyCode::Right | KeyCode::Char('l' | ' ') | KeyCode::Enter => self.change_pref(row, 1),
            KeyCode::Left | KeyCode::Char('h') => self.change_pref(row, -1),
            KeyCode::Char('s') => self.save_prefs(),
            KeyCode::Esc => self.prefs = None,
            // Ctrl-C and Ctrl-D still quit.
            KeyCode::Char('c' | 'd') if ctrl => return false,
            _ => {}
        }
        true
    }

    /// Steps a setting to its next or previous value, or starts typing one.
    fn change_pref(&mut self, row: usize, by: isize) {
        fn step<T: PartialEq + Copy>(all: &[T], now: T, by: isize) -> T {
            let at = all.iter().position(|v| *v == now).unwrap_or(0) as isize;
            all[(at + by).rem_euclid(all.len() as isize) as usize]
        }
        if row >= PREFS.len() {
            match self.rule_at(row).map(|r| r.prefix.clone()) {
                Some(Some(prefix)) => self.start_typing(prefix),
                Some(None) => {
                    self.note("This rule has nothing to edit; d removes it.".into(), false)
                }
                None => self.start_typing(String::new()),
            }
            return;
        }
        match row {
            0 => self.start_typing(self.info.model.clone()),
            1 => {
                let now = self.info.effort.as_deref().unwrap_or("none");
                let next = step(&EFFORTS, now, by);
                self.info.effort = (next != "none").then(|| next.to_string());
            }
            7 => {
                let now = self
                    .tally
                    .window
                    .map_or(String::new(), |w| format!("{}k", w.tokens / 1000));
                self.start_typing(now);
            }
            2 => {
                let now = self
                    .info
                    .compact_at
                    .map_or("never".into(), |n| format!("{}k", n / 1000));
                self.start_typing(now);
            }
            3 => self.yes = !self.yes,
            4 => {
                use clap::ValueEnum;
                self.busy = step(Busy::value_variants(), self.busy, by);
            }
            5 => {
                let keys = step(&[Keys::Plain, Keys::Vim], self.prompt_keys, by);
                let text = self.input.take();
                self.set_prompt_keys(keys);
                self.input.set(&text);
            }
            _ => {
                self.layout =
                    (self.layout as isize + by).rem_euclid(LAYOUTS.len() as isize) as usize
            }
        }
    }

    fn start_typing(&mut self, text: String) {
        if let Some(edit) = &mut self.prefs {
            edit.text = Some(text);
        }
    }

    /// Sets a typed setting: the model, or the size to compact at.
    fn set_pref(&mut self, row: usize, text: &str) {
        if row >= PREFS.len() {
            return self.set_rule(row, text);
        }
        match row {
            0 if !text.is_empty() => self.info.model = text.to_string(),
            7 => match settings::parse_tokens(text) {
                Some(window) => {
                    self.tally.window = window.map(|tokens| Window {
                        tokens,
                        from: WindowFrom::Prefs,
                    });
                    self.window_model = self.info.model.clone();
                    self.follow_window();
                }
                None => self.note(
                    format!(
                        "{text:?} is not a token count; try 128k, 32768, or never to forget it"
                    ),
                    true,
                ),
            },
            2 => match settings::parse_tokens(text) {
                Some(at) => {
                    self.info.compact_at = at;
                    self.compact_auto = false;
                }
                None => self.note(
                    format!("{text:?} is not a token count; try 200k, 150000, or never"),
                    true,
                ),
            },
            _ => {}
        }
    }

    /// The position in `rules.rules` of the rule on Prefs row `row`, if it is one.
    fn rule_index(&self, row: usize) -> Option<usize> {
        self.rules
            .here_indices()
            .get(row.checked_sub(PREFS.len())?)
            .copied()
    }

    fn rule_at(&self, row: usize) -> Option<&Rule> {
        self.rules.rules.get(self.rule_index(row)?)
    }

    /// Saves a typed shell rule: a new one on the add row, else a change.
    fn set_rule(&mut self, row: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        let rule = match Rule::shell(self.rules.project(), text) {
            Ok(rule) => rule,
            Err(e) => return self.note(format!("{e:#}"), true),
        };
        let label = rule.label();
        let saved = match self.rule_index(row) {
            Some(at) => self.rules.replace(at, rule),
            None => self.rules.add(rule),
        };
        match saved {
            Ok(()) => self.note(format!("Saved: always {label} in this project."), false),
            Err(e) => self.note(format!("could not save the rule: {e:#}"), true),
        }
    }

    /// Removes the rule on Prefs row `row`, so its tool asks again.
    fn remove_rule(&mut self, row: usize) {
        let Some(at) = self.rule_index(row) else {
            return;
        };
        match self.rules.remove(at) {
            Ok(rule) => {
                let note = format!("Removed: always {}. calx will ask again.", rule.label());
                self.note(note, false);
            }
            Err(e) => self.note(format!("could not remove the rule: {e:#}"), true),
        }
        let last = PREFS.len() + self.rules.here_indices().len();
        if let Some(edit) = &mut self.prefs {
            edit.row = edit.row.min(last);
        }
    }

    /// Saves the settings as defaults, except approvals.
    fn save_prefs(&mut self) {
        let i = &self.info;
        let s = &mut self.settings;
        s.while_busy = Some(self.busy);
        s.prompt_keys = Some(self.prompt_keys);
        // A size that only follows the window is not saved, so it keeps following.
        s.compact_at = (!self.compact_auto).then(|| i.compact_at.unwrap_or(0));
        s.layout = Some(LAYOUTS[self.layout].0.to_string());
        let server = s.servers.entry(self.server_key.clone()).or_default();
        server.model = Some(i.model.clone());
        server.effort = Some(i.effort.clone().unwrap_or("none".into()));
        match self.tally.window {
            Some(w) if w.from == WindowFrom::Prefs => {
                server.windows.insert(i.model.clone(), w.tokens);
            }
            None => {
                server.windows.remove(&i.model);
            }
            Some(_) => {}
        }
        match s.save() {
            Ok(path) => self.note(
                format!(
                    "Saved as defaults in {} (the model and effort for {}). Approvals are not saved.",
                    path.display(),
                    self.server_key
                ),
                false,
            ),
            Err(e) => self.note(format!("could not save settings: {e:#}"), true),
        }
    }

    /// Says whether compaction follows the window, and whether a flag set it.
    pub fn set_window_source(&mut self, compact_auto: bool, flag: bool) {
        self.compact_auto = compact_auto;
        self.window_flag = flag;
    }

    /// Moves the compaction size with the window, unless the user set one.
    fn follow_window(&mut self) {
        if self.compact_auto {
            let window = self.tally.window.map(|w| w.tokens);
            self.info.compact_at = Some(calx_core::compaction::default_compact_at(window));
        }
    }

    /// Sets the layout by name, if there is one by that name.
    pub fn set_layout(&mut self, name: Option<&str>) {
        if let Some(at) = LAYOUTS.iter().position(|l| Some(l.0) == name) {
            self.layout = at;
        }
    }

    /// Hands the agent the model, effort, and compaction size from Prefs.
    fn apply(&self, agent: &mut Agent) {
        agent.model.clone_from(&self.info.model);
        agent.effort.clone_from(&self.info.effort);
        if agent.compact_at != self.info.compact_at {
            agent.compact_at = self.info.compact_at;
            agent.compact_again_at = 0;
        }
    }
}

/// Runs the panel view until the user quits.
pub async fn run(app: App, agent: &mut Agent, save: &dyn Fn(&Agent, usize)) -> Result<()> {
    let mut terminal = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), EnableBracketedPaste);
    let app = RefCell::new(app);
    let result = main_loop(&app, &mut terminal, agent, save).await;
    let saved = app.borrow_mut().notes.save();
    let _ = crossterm::execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    result?;
    saved
}

async fn main_loop(
    app: &RefCell<App>,
    terminal: &mut DefaultTerminal,
    agent: &mut Agent,
    save: &dyn Fn(&Agent, usize),
) -> Result<()> {
    let mut keys = EventStream::new();
    loop {
        terminal.draw(|f| app.borrow_mut().draw(f))?;
        let Some(input) = keys.next().await else {
            return Ok(());
        };
        let prompt = {
            let mut a = app.borrow_mut();
            match input? {
                Input::Paste(text) => {
                    a.paste(&text);
                    continue;
                }
                Input::Key(key) if key.kind == KeyEventKind::Press => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        // Ctrl-C clears the prompt, then quits; Ctrl-D quits when it is empty.
                        KeyCode::Char('c') if ctrl && !a.input.is_empty() => {
                            a.input.set("");
                            continue;
                        }
                        KeyCode::Char('c') if ctrl => return Ok(()),
                        _ => {}
                    }
                    if a.common_key(&key)
                        || a.notes_key(&key)
                        || a.prefs_key(&key)
                        || a.prompt_key(key)
                    {
                        continue;
                    }
                    match key.code {
                        KeyCode::Char('d') if ctrl && a.input.is_empty() => return Ok(()),
                        KeyCode::Enter => a.input.take(),
                        _ => continue,
                    }
                }
                _ => continue,
            }
        };
        match prompt.trim() {
            "" => {}
            "/exit" | "/quit" => return Ok(()),
            command
                if command.starts_with('/')
                    && let Some((text, error)) = status::memory_command(
                        command,
                        &crate::marginalia::project_here(),
                        &agent.session_id,
                    ) =>
            {
                let mut a = app.borrow_mut();
                for line in text.lines() {
                    a.note(line.to_string(), error);
                }
                a.side = Panel::Memory;
            }
            "/compact" => {
                let before = agent.items.len();
                refresh_window(app, agent).await;
                {
                    let mut a = app.borrow_mut();
                    a.apply(agent);
                    a.running = Some((Instant::now(), 1));
                    a.trace.push(Trace::Turn {
                        seq: before + 1,
                        text: "/compact".into(),
                    });
                }
                let compacted = {
                    let mut on_event = |event: Event| app.borrow_mut().observe(event);
                    let run = agent.compact(&mut on_event);
                    tokio::pin!(run);
                    // Keys wait in the terminal until it is done.
                    let mut tick = tokio::time::interval(Duration::from_millis(80));
                    loop {
                        terminal.draw(|f| app.borrow_mut().draw(f))?;
                        tokio::select! {
                            compacted = &mut run => break compacted,
                            _ = tick.tick() => {}
                        }
                    }
                };
                if compacted {
                    save(agent, before);
                }
                let mut a = app.borrow_mut();
                a.running = None;
                a.remix(agent);
                a.items = agent.items.len();
            }
            prompt => {
                // Then any prompts queued or sent with a stop during it.
                let mut next = Some(prompt.to_string());
                while let Some(prompt) = next {
                    let done = turn(app, terminal, &mut keys, agent, &prompt, save).await?;
                    let mut a = app.borrow_mut();
                    next = a.restart.take();
                    if next.is_none() && done {
                        next = a.queued.pop_front();
                    }
                }
            }
        }
    }
}

/// Finds the window of a model chosen in Prefs: saved for it, else from the
/// server. A window from --context-window stays for every model.
async fn refresh_window(app: &RefCell<App>, agent: &Agent) {
    let (model, saved) = {
        let a = app.borrow();
        if a.window_flag || a.info.model == a.window_model {
            return;
        }
        let saved = a
            .settings
            .servers
            .get(&a.server_key)
            .and_then(|s| s.windows.get(&a.info.model))
            .copied();
        (a.info.model.clone(), saved)
    };
    let window = match saved {
        Some(tokens) => Some(Window {
            tokens,
            from: WindowFrom::Prefs,
        }),
        None => agent
            .client
            .context_window(&model)
            .await
            .map(|tokens| Window {
                tokens,
                from: WindowFrom::Server,
            }),
    };
    let mut a = app.borrow_mut();
    a.window_model = model;
    a.tally.window = window;
    a.follow_window();
}

/// Runs one prompt while drawing and answering keys, and returns whether it
/// finished. Only terminal errors return `Err`; a failed turn is shown in the
/// conversation.
async fn turn(
    app: &RefCell<App>,
    terminal: &mut DefaultTerminal,
    keys: &mut EventStream,
    agent: &mut Agent,
    prompt: &str,
    save: &dyn Fn(&Agent, usize),
) -> Result<bool> {
    let before = agent.items.len();
    refresh_window(app, agent).await;
    {
        let mut a = app.borrow_mut();
        a.apply(agent);
        a.tally.start_turn();
        a.scroll = 0;
        a.running = Some((Instant::now(), 1));
        a.mix.messages += status::estimate(prompt);
        a.entries.push(Entry::User {
            seq: before + 1,
            text: prompt.to_string(),
        });
        a.trace.push(Trace::Turn {
            seq: before + 1,
            text: prompt.to_string(),
        });
    }
    let outcome = {
        let mut on_event = |event: Event| app.borrow_mut().observe(event);
        let mut approve = async |ask: Approval| -> Answer {
            {
                let a = app.borrow();
                if a.rules.preapproves(&ask, a.yes, &a.always) {
                    return Answer::Yes;
                }
            }
            let (tx, rx) = oneshot::channel();
            app.borrow_mut().ask(ask, tx);
            rx.await.unwrap_or(Answer::No)
        };
        let mut steer = || std::mem::take(&mut app.borrow_mut().steering);
        let run = agent.run(prompt, &mut on_event, &mut approve, &mut steer);
        tokio::pin!(run);
        // Redraws streamed text and the clock between keys.
        let mut tick = tokio::time::interval(Duration::from_millis(80));
        loop {
            terminal.draw(|f| app.borrow_mut().draw(f))?;
            tokio::select! {
                result = &mut run => break match result {
                    Ok(_) => Outcome::Done,
                    Err(e) => Outcome::Failed(e),
                },
                Some(input) = keys.next() => match input? {
                    Input::Key(key) if key.kind == KeyEventKind::Press => {
                        if app.borrow_mut().running_key(key) {
                            break Outcome::Cancelled;
                        }
                    }
                    Input::Paste(text) => app.borrow_mut().paste(&text),
                    _ => {}
                },
                _ = tick.tick() => {}
            }
        }
    };
    let mut a = app.borrow_mut();
    a.running = None;
    a.pending = None;
    if a.editing {
        a.editing = false;
        let typed = std::mem::take(&mut a.held);
        a.input.set(&typed);
    }
    let done = matches!(outcome, Outcome::Done);
    if done {
        // Steering that came after the turn's last pause goes next.
        for text in std::mem::take(&mut a.steering).into_iter().rev() {
            a.queued.push_front(text);
        }
    } else {
        // Steering the turn never read goes back into the prompt, not lost.
        let mut back = std::mem::take(&mut a.steering);
        if !a.input.is_empty() {
            back.push(a.input.take());
        }
        let back = back.join("\n\n");
        a.input.set(&back);
    }
    match outcome {
        Outcome::Done => save(agent, before),
        Outcome::Failed(e) => {
            agent.items.truncate(before);
            a.note(format!("error: {e:#}"), true);
            a.note(
                "This turn was not saved; the next prompt starts from before it.".into(),
                false,
            );
        }
        Outcome::Cancelled => {
            agent.items.truncate(before);
            for row in a.tools.iter_mut() {
                if matches!(row.state, State::Running | State::Waiting) {
                    row.state = State::Declined;
                }
            }
            a.note("Stopped. This turn was not saved.".into(), false);
        }
    }
    a.items = agent.items.len();
    a.remix(agent);
    Ok(done)
}

/// What Alt-Enter does while a turn runs: queue, or steer when Enter queues.
fn alternative(busy: Busy) -> Busy {
    match busy {
        Busy::Queue => Busy::Steer,
        Busy::Steer | Busy::Stop => Busy::Queue,
    }
}

fn cycle(all: &[Panel], current: Panel, by: usize) -> Panel {
    let at = all.iter().position(|p| *p == current).unwrap_or(0);
    all[(at + by) % all.len()]
}

fn question(tool: &str) -> &'static str {
    match tool {
        "edit" => "Apply this edit?",
        "write" => "Write this file?",
        "shell" => "Run this command?",
        "remember" => "Save this memory?",
        FETCH => "Fetch this page?",
        _ => "Run this tool?",
    }
}

fn state_spans(row: &ToolRow) -> Vec<Span<'static>> {
    let time = row.duration_ms.map(status::duration);
    let (text, color) = match row.state {
        State::Running => ("running".to_string(), Color::DarkGray),
        State::Waiting => ("waiting for you".to_string(), CLAY),
        State::Ok => (time.map(|t| format!("{t} ok")).unwrap_or("ok".into()), SAGE),
        State::Failed => (
            time.map(|t| format!("{t} failed"))
                .unwrap_or("failed".into()),
            BRICK,
        ),
        State::Declined => ("declined".to_string(), Color::DarkGray),
        State::Skipped => ("skipped".to_string(), Color::DarkGray),
    };
    vec![Span::styled(text, Style::new().fg(color))]
}

fn diff_span(line: &str) -> Span<'_> {
    let color = match line.chars().next() {
        Some('+') => SAGE,
        Some('-') => BRICK,
        Some('!') => CLAY,
        _ => Color::DarkGray,
    };
    Span::styled(line, Style::new().fg(color))
}

/// A label on the left and its value on the right of a `width`-wide row.
fn kv(label: &str, value: String, width: usize) -> Line<'static> {
    let gap = width
        .saturating_sub(label.chars().count() + value.chars().count())
        .max(1);
    Line::from(vec![
        Span::styled(label.to_string(), Style::new().fg(Color::DarkGray)),
        Span::raw(format!("{:gap$}{value}", "")),
    ])
}

/// The last `n` values as block characters scaled to the largest.
pub fn sparkline(values: &[u64], n: usize) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let shown = &values[values.len().saturating_sub(n)..];
    let max = shown.iter().copied().max().unwrap_or(0);
    if max == 0 {
        return "–".into();
    }
    shown.iter().map(|v| BARS[(v * 7 / max) as usize]).collect()
}

fn dim<'a>(text: impl Into<std::borrow::Cow<'a, str>>) -> Span<'a> {
    Span::styled(text, Style::new().fg(Color::DarkGray))
}

fn bold<'a>(text: impl Into<std::borrow::Cow<'a, str>>) -> Span<'a> {
    Span::styled(text, Style::new().add_modifier(Modifier::BOLD))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_terminals_get_the_reading_room() {
        assert_eq!(
            arrange(WIDE - 1, 2, Panel::Stats),
            Arrangement::ReadingRoom(Panel::Stats)
        );
        assert_eq!(
            arrange(WIDE, 2, Panel::Stats),
            Arrangement::Tiles(LAYOUTS[2].1)
        );
    }

    #[test]
    fn sparkline_scales_to_the_largest_of_the_last_values() {
        // The 1000 falls outside the last three, so 40 is the tallest bar.
        assert_eq!(sparkline(&[1000, 10, 20, 40], 3), "▂▄█");
        assert_eq!(sparkline(&[], 3), "–");
    }
}
