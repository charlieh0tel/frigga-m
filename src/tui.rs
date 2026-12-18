use std::mem;

use anyhow::Result;
use crossterm::event;
use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::layout::Constraint;
use ratatui::layout::Layout;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::List;
use ratatui::widgets::ListItem;
use ratatui::widgets::ListState;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;

use crate::settings::Changes;
use crate::settings::SETTINGS;
use crate::settings::Setting;
use crate::settings::State;
use crate::settings::Value;
use crate::settings::staged_form;
use crate::settings::timezone;
use crate::transport::Logger;

const HELP: &str = "Up/Down move  Enter edit  t sync clock  u undo  w write  r reload  q quit";
const LABEL_WIDTH: usize = 22;
const STAGED_MARK: &str = "*";
/// Read-only settings shown in the header line rather than the info line.
const HEADER_SETTINGS: [&str; 2] = ["model", "serial"];
const INFO_SEPARATOR: &str = "   ";
/// Rows for the info line; it wraps on narrow terminals.
const INFO_LINES: u16 = 2;
const UNKNOWN: &str = "?";

/// What keystrokes currently mean.
enum Mode {
    Browse,
    /// Line editor for the selected setting, holding the text typed so far.
    Edit(String),
    /// Waiting for y or n; holds the question and what "y" does.
    Confirm(String, Pending),
}

/// An action waiting for confirmation.
#[derive(Clone, Copy)]
enum Pending {
    Write,
    Quit,
    Reload,
}

/// Status-line message, if any.
enum Message {
    None,
    Info(String),
    Error(String),
}

/// Whether the event loop should keep going.
#[derive(PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
}

/// Editor state.
struct App<'a> {
    logger: &'a Logger,
    /// What the logger last reported.
    state: State,
    /// Edits not yet written.
    staged: Changes,
    /// Writable settings this logger answers, in table order.
    rows: Vec<&'static Setting>,
    list: ListState,
    mode: Mode,
    message: Message,
    /// Shown in the footer while the logger is busy.
    busy: Option<&'static str>,
}

pub(crate) fn run(logger: &Logger) -> Result<()> {
    let mut terminal = ratatui::init();
    let result = App::new(logger).run(&mut terminal);
    ratatui::restore();
    result
}

impl<'a> App<'a> {
    fn new(logger: &'a Logger) -> Self {
        Self {
            logger,
            state: State::default(),
            staged: Changes::new(),
            rows: Vec::new(),
            list: ListState::default().with_selected(Some(0)),
            mode: Mode::Browse,
            message: Message::None,
            busy: None,
        }
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        self.reload(terminal)?;
        loop {
            terminal.draw(|frame| self.draw(frame))?;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match self.handle(key, terminal) {
                Ok(Flow::Quit) => return Ok(()),
                Ok(Flow::Continue) => {}
                Err(error) => self.message = Message::Error(error.to_string()),
            }
        }
    }

    fn show_busy(&mut self, terminal: &mut DefaultTerminal, text: &'static str) -> Result<()> {
        self.busy = Some(text);
        terminal.draw(|frame| self.draw(frame))?;
        self.busy = None;
        Ok(())
    }

    fn reload(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        self.show_busy(terminal, "Reading settings...")?;
        self.state = State::read(self.logger, None)?;
        self.rows = SETTINGS
            .iter()
            .filter(|setting| setting.writable() && self.state.get(setting.name).is_some())
            .collect();
        let last = self.rows.len().saturating_sub(1);
        self.list
            .select(Some(self.list.selected().unwrap_or(0).min(last)));
        Ok(())
    }

    fn selected(&self) -> Option<&'static Setting> {
        self.list
            .selected()
            .and_then(|index| self.rows.get(index).copied())
    }

    fn current(&self, setting: &Setting) -> Option<Value> {
        self.staged
            .get(setting.name)
            .or_else(|| self.state.get(setting.name))
            .cloned()
    }

    fn stage(&mut self, setting: &'static Setting, value: Value) {
        let unchanged = !setting.is_clock()
            && self
                .state
                .get(setting.name)
                .is_some_and(|current| setting.same(current, &value));
        if unchanged {
            self.staged.remove(setting.name);
        } else {
            self.staged.insert(setting.name, value);
        }
    }

    fn write(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        self.show_busy(terminal, "Writing...")?;
        let outcomes = self.state.apply(self.logger, &self.staged);
        let failures: Vec<String> = outcomes
            .iter()
            .filter(|outcome| !outcome.ok)
            .map(|outcome| format!("{}: {}", outcome.setting.name, outcome.message))
            .collect();
        for outcome in outcomes.iter().filter(|outcome| outcome.ok) {
            self.staged.remove(outcome.setting.name);
        }
        self.message = if failures.is_empty() {
            Message::Info(format!(
                "Wrote {} setting(s); read back and verified.",
                outcomes.len()
            ))
        } else {
            Message::Error(failures.join("; "))
        };
        Ok(())
    }

    /// Starts editing the selected setting: enums cycle, others open the
    /// line editor.
    fn edit(&mut self) {
        let Some(setting) = self.selected() else {
            return;
        };
        let Some(current) = self.current(setting) else {
            return;
        };
        if let Some(choices) = setting.choices() {
            let index = choices
                .iter()
                .position(|(raw, _)| Value::Choice(*raw) == current)
                .map_or(0, |index| (index + 1) % choices.len());
            self.stage(setting, Value::Choice(choices[index].0));
            self.message = Message::None;
            return;
        }
        let initial = match current {
            Value::Clock(clock) => offset_text(clock.offset.to_string()),
            Value::Offset(offset) => offset_text(offset.to_string()),
            Value::Duration(seconds) => seconds.to_string(),
            Value::Temperature(tenths) => format!("{:.1}", tenths.celsius()),
            Value::Integer(n) | Value::Choice(n) => n.to_string(),
            Value::Text(text) | Value::Info(text) => text,
        };
        self.mode = Mode::Edit(initial);
    }

    fn finish_edit(&mut self, text: &str) {
        let Some(setting) = self.selected() else {
            return;
        };
        match setting.parse(text) {
            Ok(value) => {
                self.stage(setting, value);
                self.message = Message::None;
            }
            Err(error) => self.message = Message::Error(format!("{}: {error}", setting.name)),
        }
    }

    fn confirm(&mut self, question: String, pending: Pending) {
        self.mode = Mode::Confirm(question, pending);
    }

    fn handle(&mut self, key: KeyEvent, terminal: &mut DefaultTerminal) -> Result<Flow> {
        match &mut self.mode {
            Mode::Edit(text) => {
                match key.code {
                    KeyCode::Enter => {
                        let text = mem::take(text);
                        self.mode = Mode::Browse;
                        self.finish_edit(&text);
                    }
                    KeyCode::Esc => {
                        self.mode = Mode::Browse;
                        self.message = Message::Info("Edit cancelled.".to_owned());
                    }
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        text.clear()
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        text.push(c)
                    }
                    _ => {}
                }
                Ok(Flow::Continue)
            }
            Mode::Confirm(_, pending) => {
                let pending = *pending;
                self.mode = Mode::Browse;
                if !matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    if let Pending::Write = pending {
                        self.message = Message::Info("Not written.".to_owned());
                    }
                    return Ok(Flow::Continue);
                }
                match pending {
                    Pending::Quit => return Ok(Flow::Quit),
                    Pending::Write => self.write(terminal)?,
                    Pending::Reload => {
                        self.staged.clear();
                        self.reload(terminal)?;
                        self.message = Message::Info("Reloaded.".to_owned());
                    }
                }
                Ok(Flow::Continue)
            }
            Mode::Browse => self.handle_browse(key, terminal),
        }
    }

    fn handle_browse(&mut self, key: KeyEvent, terminal: &mut DefaultTerminal) -> Result<Flow> {
        let last = self.rows.len().saturating_sub(1);
        let selected = self.list.selected().unwrap_or(0);
        match key.code {
            KeyCode::Char('q' | 'Q') | KeyCode::Esc => {
                if self.staged.is_empty() {
                    return Ok(Flow::Quit);
                }
                let question = format!(
                    "Discard {} unsaved change(s) and quit? [y/N] ",
                    self.staged.len()
                );
                self.confirm(question, Pending::Quit);
            }
            KeyCode::Up | KeyCode::Char('k') => self.list.select(Some(selected.saturating_sub(1))),
            KeyCode::Down | KeyCode::Char('j') => self.list.select(Some((selected + 1).min(last))),
            KeyCode::Home | KeyCode::Char('g') => self.list.select(Some(0)),
            KeyCode::End | KeyCode::Char('G') => self.list.select(Some(last)),
            KeyCode::Enter | KeyCode::Char(' ' | 'e') => self.edit(),
            KeyCode::Char('t') => {
                if let Some(Value::Clock(clock)) = self.state.get(timezone().name) {
                    let staged = self
                        .staged
                        .get(timezone().name)
                        .cloned()
                        .unwrap_or(Value::Offset(clock.offset));
                    self.staged.insert(timezone().name, staged);
                    self.message =
                        Message::Info("Clock will be set from this computer on write.".to_owned());
                }
            }
            KeyCode::Char('u') => {
                if let Some(setting) = self.selected()
                    && self.staged.remove(setting.name).is_some()
                {
                    self.message = Message::Info("Change undone.".to_owned());
                }
            }
            KeyCode::Char('w') => {
                if self.staged.is_empty() {
                    self.message = Message::Info("Nothing to write.".to_owned());
                } else if let Err(problem) = self.state.merged(&self.staged).check_limits() {
                    self.message = Message::Error(problem.to_string());
                } else {
                    let question = format!(
                        "Write {} change(s) to the logger? [y/N] ",
                        self.staged.len()
                    );
                    self.confirm(question, Pending::Write);
                }
            }
            KeyCode::Char('r') => {
                if self.staged.is_empty() {
                    self.reload(terminal)?;
                    self.message = Message::Info("Reloaded.".to_owned());
                } else {
                    self.confirm(
                        "Discard unsaved changes and reload? [y/N] ".to_owned(),
                        Pending::Reload,
                    );
                }
            }
            _ => {}
        }
        Ok(Flow::Continue)
    }

    fn draw(&mut self, frame: &mut Frame) {
        let reverse = Style::new().add_modifier(Modifier::REVERSED);
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let dim = Style::new().add_modifier(Modifier::DIM);
        let [header, info, _, list, hint, status, _, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(INFO_LINES),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let [model, serial] =
            HEADER_SETTINGS.map(|name| self.state.info_text(name).unwrap_or(UNKNOWN));
        frame.render_widget(
            Paragraph::new(format!(" Frigga {model}  {serial} ")).style(reverse),
            header,
        );

        let info_text = SETTINGS
            .iter()
            .filter(|setting| !setting.writable() && !HEADER_SETTINGS.contains(&setting.name))
            .filter_map(|setting| {
                let value = self.state.get(setting.name)?;
                Some(format!(
                    "{}: {}",
                    setting.label,
                    setting.display(value, &self.state)
                ))
            })
            .collect::<Vec<_>>()
            .join(INFO_SEPARATOR);
        frame.render_widget(
            Paragraph::new(format!(" {info_text}"))
                .style(dim)
                .wrap(Wrap { trim: true }),
            info,
        );

        let view = self.state.merged(&self.staged);
        let items: Vec<ListItem> = self
            .rows
            .iter()
            .map(|setting| {
                let staged = self.staged.get(setting.name);
                let text = match staged.or_else(|| self.state.get(setting.name)) {
                    Some(value) if staged.is_some() => setting.display(&staged_form(value), &view),
                    Some(value) => setting.display(value, &view),
                    None => String::new(),
                };
                let mark = if staged.is_some() { STAGED_MARK } else { " " };
                let line = format!(" {mark} {:<LABEL_WIDTH$} {text}", setting.label);
                let style = if staged.is_some() { bold } else { Style::new() };
                ListItem::new(line).style(style)
            })
            .collect();
        frame.render_stateful_widget(
            List::new(items).highlight_style(reverse),
            list,
            &mut self.list,
        );

        if let Some(setting) = self.selected() {
            let text = format!(" {}: {}", setting.name, setting.hint());
            frame.render_widget(Paragraph::new(text).style(dim), hint);
        }

        let pending = if self.staged.is_empty() {
            String::new()
        } else {
            format!(
                "{} unsaved change(s) marked {STAGED_MARK}  ",
                self.staged.len()
            )
        };
        let (message, style) = match &self.message {
            Message::None => (String::new(), bold),
            Message::Info(text) => (
                text.clone(),
                if self.staged.is_empty() {
                    Style::new()
                } else {
                    bold
                },
            ),
            Message::Error(text) => (text.clone(), bold.fg(Color::Red)),
        };
        frame.render_widget(
            Paragraph::new(format!(" {pending}{message}")).style(style),
            status,
        );

        self.draw_footer(frame, footer, reverse, bold);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect, reverse: Style, bold: Style) {
        if let Some(busy) = self.busy {
            frame.render_widget(Paragraph::new(busy).style(bold), area);
            return;
        }
        match &self.mode {
            Mode::Browse => {
                frame.render_widget(Paragraph::new(format!(" {HELP}")).style(reverse), area);
            }
            Mode::Confirm(question, _) => {
                frame.render_widget(Paragraph::new(question.as_str()).style(bold), area);
            }
            Mode::Edit(text) => {
                let label = format!("{}: ", self.selected().map_or("", |setting| setting.label));
                let room =
                    usize::from(area.width).saturating_sub(Line::from(label.as_str()).width() + 1);
                let visible = tail_fitting(text, room);
                let cursor = Line::from(label.as_str()).width() + Line::from(visible).width();
                let line = Line::from(vec![Span::styled(label, bold), Span::raw(visible)]);
                frame.render_widget(Paragraph::new(line), area);
                let x = area
                    .x
                    .saturating_add(u16::try_from(cursor).unwrap_or(u16::MAX));
                frame.set_cursor_position(Position::new(
                    x.min(area.right().saturating_sub(1)),
                    area.y,
                ));
            }
        }
    }
}

/// Drops "UTC" from a formatted offset, leaving "+08:00".
fn offset_text(formatted: String) -> String {
    formatted.trim_start_matches("UTC").to_owned()
}

/// The longest end of `text` that fits in `width` columns.
fn tail_fitting(text: &str, width: usize) -> &str {
    let mut start = text.len();
    for (index, _) in text.char_indices().rev() {
        if Line::from(&text[index..]).width() > width {
            break;
        }
        start = index;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::tail_fitting;

    #[test]
    fn tail() {
        assert_eq!(tail_fitting("abcdef", 3), "def");
        assert_eq!(tail_fitting("ab", 3), "ab");
        assert_eq!(tail_fitting("a\u{51b7}\u{94fe}", 3), "\u{94fe}");
    }
}
