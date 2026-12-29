//! The screen of `/artifact`: the list with its decisions, and the viewer with its comments.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

use maho_ext_api::{
    Component, CustomUiDone, CustomUiFactoryOptions, ExtensionApi, ExtensionContext,
    ExtensionFailure, ExtensionWidgetOptions, NotificationType, SendUserMessageOptions,
    StreamingBehavior, Theme, UserMessageContent, WidgetContent,
};
use maho_tui::{
    keys::matches_key,
    utils::{truncate_to_width, visible_width},
};
use regex::{Captures, Regex};
use serde_json::{Value, json};

use crate::review::{Artifact, Decision, Review, comments};

const PREVIEW_LINES: usize = 10;

/// Tells the model, after a note to the user.
pub type Send = Arc<dyn Fn(String, String) + std::marker::Send + Sync>;

pub struct Screen {
    review: Review,
    theme: Theme,
    rows: std::rc::Rc<dyn Fn() -> (u16, u16)>,
    send: Send,
    done: CustomUiDone,
    cursor: usize,
    preview: bool,
    /// On the row that ends a review with decisions still open; `true` on Submit.
    closing: Option<bool>,
    viewer: Option<Viewer>,
}

struct Line {
    /// Its number in the file; a table's rule has none.
    number: Option<usize>,
    text: String,
    heading: Option<usize>,
}

#[derive(Default)]
enum Mode {
    #[default]
    Reading,
    Outline(usize),
    Searching(String),
    Commenting(String),
    Closing,
}

struct Viewer {
    name: String,
    lines: Vec<Line>,
    cursor: usize,
    comments: BTreeMap<usize, String>,
    bare: bool,
    found: Option<String>,
    mode: Mode,
}

impl Screen {
    pub fn new(
        review: Review,
        theme: Theme,
        rows: std::rc::Rc<dyn Fn() -> (u16, u16)>,
        send: Send,
        done: CustomUiDone,
    ) -> Self {
        Self {
            review,
            theme,
            rows,
            send,
            done,
            cursor: 0,
            preview: false,
            closing: None,
            viewer: None,
        }
    }

    fn close(&self) {
        (self.done)(Value::Null);
    }

    fn submit(&mut self) -> io::Result<()> {
        let text = self.review.submit()?;
        (self.send)("Review submitted".into(), text);
        self.close();
        Ok(())
    }

    fn decide(&mut self, artifacts: &[Artifact], decision: Decision) -> io::Result<()> {
        let Some(artifact) = artifacts.get(self.cursor) else {
            return Ok(());
        };
        self.review.decide(&artifact.name, decision)?;
        let open = |at: &usize| *at != self.cursor && artifacts[*at].decision.is_none();
        match (self.cursor..artifacts.len())
            .chain(0..self.cursor)
            .find(open)
        {
            Some(next) => self.cursor = next,
            None => self.submit()?,
        }
        Ok(())
    }

    fn list_input(&mut self, data: &str) -> io::Result<()> {
        let artifacts = self.review.listed();
        let due = self.review.due();
        if let Some(submit) = self.closing {
            if matches_key(data, "left") || matches_key(data, "right") {
                self.closing = Some(!submit);
            } else if matches_key(data, "enter") && submit {
                self.submit()?;
            } else if matches_key(data, "enter") || matches_key(data, "escape") {
                self.close();
            } else {
                self.closing = None;
                self.list_input(data)?;
            }
            return Ok(());
        }
        let last = artifacts.len().saturating_sub(1);
        let selected = artifacts.get(self.cursor);
        if matches_key(data, "escape") {
            let decided = |a: &Artifact| a.decision.is_some() && !a.is_told();
            if due && artifacts.iter().any(decided) {
                self.closing = Some(true);
            } else {
                self.close();
            }
        } else if matches_key(data, "up") {
            self.cursor = self.cursor.checked_sub(1).unwrap_or(last);
        } else if matches_key(data, "down") {
            self.cursor = if self.cursor >= last {
                0
            } else {
                self.cursor + 1
            };
        } else if matches_key(data, "enter") {
            if let Some(artifact) = selected {
                self.viewer = Some(Viewer::open(
                    &self.review.path(&artifact.name),
                    &artifact.name,
                )?);
            }
        } else if matches_key(data, "ctrl+g") {
            if let Some(artifact) = selected {
                (self.done)(json!({"edit": artifact.name}));
            }
        } else if data == "p" {
            self.preview = !self.preview;
        } else if due {
            match data {
                "y" => self.decide(&artifacts, Decision::Approved)?,
                "n" => self.decide(&artifacts, Decision::Rejected)?,
                "A" => {
                    self.review.approve_rest()?;
                    self.submit()?;
                }
                _ if matches_key(data, "shift+a") => {
                    self.review.approve_rest()?;
                    self.submit()?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn viewer_input(&mut self, data: &str) -> io::Result<()> {
        let page = usize::from((self.rows)().1) / 2;
        let Some(viewer) = &mut self.viewer else {
            return Ok(());
        };
        match viewer.input(data, page) {
            Step::Stay => {}
            Step::Close => self.viewer = None,
            Step::Edit => (self.done)(json!({"edit": viewer.name})),
            Step::Send => {
                let said: Vec<(usize, String)> =
                    std::mem::take(&mut viewer.comments).into_iter().collect();
                let text = comments(&viewer.name, &said);
                let note = format!("Comments on {}:\n{}", viewer.name, text.trim_end());
                self.viewer = None;
                self.cursor = 0;
                self.review.end()?;
                (self.send)(note, text);
            }
        }
        Ok(())
    }

    fn list(&self) -> Vec<String> {
        let artifacts = self.review.listed();
        let due = self.review.due();
        let dim = |text: &str| self.theme.fg("dim", text);
        let open = artifacts.iter().filter(|a| a.decision.is_none()).count();
        let mut lines = vec![if due {
            format!("Action required ({open} left)")
        } else {
            "Artifacts".into()
        }];
        if artifacts.is_empty() {
            lines.push("  No artifacts".into());
        }
        for (index, artifact) in artifacts.iter().enumerate() {
            let here = index == self.cursor;
            let mark = if here { "›" } else { " " };
            let state = match (due, artifact.decision) {
                (false, _) => String::new(),
                (true, None) => "□ new ".into(),
                (true, Some(Decision::Approved)) => self.theme.fg("success", "✓ approved "),
                (true, Some(Decision::Rejected)) => self.theme.fg("error", "✗ rejected "),
            };
            let actions = match (here, due) {
                (true, true) => dim("   open  approve reject"),
                (true, false) => dim("   open"),
                (false, _) => String::new(),
            };
            lines.push(format!("{mark} {state}{}{actions}", artifact.name));
            if here && self.preview {
                let text = std::fs::read(self.review.path(&artifact.name)).unwrap_or_default();
                let text = String::from_utf8_lossy(&text);
                lines.extend(
                    text.lines()
                        .take(PREVIEW_LINES)
                        .map(|line| dim(format!("    │ {line}").trim_end())),
                );
            }
        }
        if let Some(submit) = self.closing {
            let button = |on: bool, text: &str| {
                if on {
                    format!("\x1b[7m {text} \x1b[27m")
                } else {
                    format!(" {text} ")
                }
            };
            lines.push(format!(
                "  {}{}",
                button(submit, "Submit"),
                button(!submit, "Dismiss")
            ));
        }
        lines.push(String::new());
        lines.push(dim(if due {
            "Keyboard: ↑/↓ Navigate  y/n Approve/reject  shift+a Approve all  p Preview  ctrl+g open in editor  esc Done"
        } else {
            "Keyboard: ↑/↓ Navigate  p preview  enter open  ctrl+g open in editor  esc Dismiss"
        }));
        lines
    }
}

impl Component for Screen {
    fn render(&mut self, width: usize) -> Vec<String> {
        let height = usize::from((self.rows)().1).saturating_sub(6).max(3);
        let lines = match &self.viewer {
            Some(viewer) => viewer.render(&self.theme, width, height),
            None => self.list(),
        };
        lines
            .iter()
            .map(|line| truncate_to_width(line, width, "…", false))
            .collect()
    }

    fn has_input_handler(&self) -> bool {
        true
    }

    fn handle_input(&mut self, data: &str) {
        let handled = if self.viewer.is_some() {
            self.viewer_input(data)
        } else {
            self.list_input(data)
        };
        if let Err(error) = handled {
            maho_ext_api::diagnostic(&format!("artifact review: {error}"));
            self.close();
        }
    }
}

/// Shows above the prompt how many artifacts wait for the user.
pub fn show_waiting(ctx: &ExtensionContext, artifacts: &Path) {
    if !ctx.has_ui {
        return;
    }
    let waiting = match Review::of(artifacts) {
        Ok(review) => review.waiting(),
        Err(error) => {
            maho_ext_api::diagnostic(&format!("artifact review: {error}"));
            return;
        }
    };
    let content = (waiting > 0).then(|| {
        let plural = if waiting == 1 { "" } else { "s" };
        let text = format!("{waiting} artifact{plural} · /artifact to review");
        WidgetContent::Component(Arc::new(move |theme: &Theme| {
            Box::new(Waiting {
                width: visible_width(&text),
                text: theme.fg("dim", &text),
            }) as Box<dyn Component>
        }))
    });
    ctx.ui
        .set_widget("agy-artifacts", content, ExtensionWidgetOptions::default());
}

struct Waiting {
    text: String,
    width: usize,
}

impl Component for Waiting {
    fn render(&mut self, width: usize) -> Vec<String> {
        let line = format!(
            "{}{}",
            " ".repeat(width.saturating_sub(self.width)),
            self.text
        );
        vec![truncate_to_width(&line, width, "…", false)]
    }
}

/// Runs `/artifact`.
pub async fn open(
    ctx: &ExtensionContext,
    sender: Arc<ExtensionApi>,
    artifacts: PathBuf,
) -> Result<(), ExtensionFailure> {
    let failed = |error: io::Error| ExtensionFailure::new(format!("artifact review: {error}"));
    if !ctx.has_ui {
        ctx.ui.notify("No UI available", NotificationType::Error);
        return Ok(());
    }
    let runtime = tokio::runtime::Handle::current();
    let sent = Arc::new(AtomicBool::new(false));
    let send: Send = {
        let (ctx, artifacts, sent) = (ctx.clone(), artifacts.clone(), Arc::clone(&sent));
        Arc::new(move |note, text| {
            let (ctx, artifacts, sender) = (ctx.clone(), artifacts.clone(), Arc::clone(&sender));
            sent.store(true, Ordering::SeqCst);
            runtime.spawn(async move {
                ctx.ui.notify(&note, NotificationType::Info);
                show_waiting(&ctx, &artifacts);
                let told = sender.send_user_message(
                    UserMessageContent::Text(text),
                    SendUserMessageOptions {
                        deliver_as: Some(StreamingBehavior::FollowUp),
                        ..Default::default()
                    },
                );
                if let Err(error) = told {
                    ctx.ui.notify(&error.message, NotificationType::Error);
                }
            });
        })
    };
    loop {
        let (shown, send) = (artifacts.clone(), Arc::clone(&send));
        let outcome = ctx
            .ui
            .custom_factory(
                Arc::new(move |host, theme, _, done| {
                    let screen = Review::of(&shown).map(|review| {
                        Screen::new(
                            review,
                            theme.clone(),
                            host.dimensions_reader(),
                            Arc::clone(&send),
                            done,
                        )
                    });
                    Box::pin(async move {
                        let screen = screen.map_err(|error| {
                            ExtensionFailure::new(format!("artifact review: {error}"))
                        })?;
                        Ok(Box::new(screen) as Box<dyn Component>)
                    })
                }),
                CustomUiFactoryOptions::default(),
            )
            .await?;
        let Some(name) = outcome["edit"].as_str() else {
            break;
        };
        let path = artifacts.join(name);
        let text = std::fs::read_to_string(&path).map_err(failed)?;
        if let Some(edited) = ctx.ui.editor(name, Some(&text)).await?
            && edited != text
        {
            std::fs::write(&path, edited).map_err(failed)?;
        }
    }
    show_waiting(ctx, &artifacts);
    if !sent.load(Ordering::SeqCst) {
        ctx.ui
            .notify("Exited /artifact command", NotificationType::Info);
    }
    Ok(())
}

enum Step {
    Stay,
    Close,
    Edit,
    Send,
}

impl Viewer {
    fn open(path: &Path, name: &str) -> io::Result<Self> {
        let text = String::from_utf8_lossy(&std::fs::read(path)?).into_owned();
        Ok(Self {
            name: name.to_owned(),
            lines: shown_lines(&text, name.ends_with(".md")),
            cursor: 0,
            comments: BTreeMap::new(),
            bare: false,
            found: None,
            mode: Mode::Reading,
        })
    }

    /// The lines the cursor can stand on.
    fn stops(&self) -> Vec<usize> {
        (0..self.lines.len())
            .filter(|at| {
                let line = &self.lines[*at];
                line.number.is_some() && !(self.bare && line.text.is_empty())
            })
            .collect()
    }

    fn go(&mut self, by: isize) {
        let stops = self.stops();
        let at = stops.partition_point(|stop| *stop < self.cursor);
        let to = at
            .saturating_add_signed(by)
            .min(stops.len().saturating_sub(1));
        self.cursor = stops.get(to).copied().unwrap_or(0);
    }

    fn headings(&self) -> Vec<usize> {
        (0..self.lines.len())
            .filter(|at| self.lines[*at].heading.is_some())
            .collect()
    }

    /// Moves to the next line with the searched text, from the cursor's own on when `here`.
    fn find(&mut self, forward: bool, here: bool) {
        let Some(text) = self.found.as_deref().map(str::to_lowercase) else {
            return;
        };
        let count = self.lines.len();
        let steps = if here { 0..count } else { 1..count + 1 };
        let at = steps
            .map(|step| {
                let step = if forward { step } else { count - step };
                (self.cursor + step) % count
            })
            .find(|at| {
                strip_marks(&self.lines[*at].text)
                    .to_lowercase()
                    .contains(&text)
            });
        self.cursor = at.unwrap_or(self.cursor);
    }

    fn line_number(&self) -> usize {
        self.lines
            .get(self.cursor)
            .and_then(|line| line.number)
            .unwrap_or(1)
    }

    fn input(&mut self, data: &str, page: usize) -> Step {
        let (enter, escape) = (matches_key(data, "enter"), matches_key(data, "escape"));
        match std::mem::take(&mut self.mode) {
            Mode::Closing => match data {
                "y" => return Step::Send,
                "n" => return Step::Close,
                _ if escape => {}
                _ => self.mode = Mode::Closing,
            },
            Mode::Commenting(mut text) => {
                if enter && !text.ends_with('\\') {
                    if !text.trim().is_empty() {
                        self.comments.insert(self.line_number(), text);
                    }
                } else if !escape {
                    if enter {
                        text.pop();
                        text.push('\n');
                    } else if matches_key(data, "shift+enter") || matches_key(data, "alt+enter") {
                        text.push('\n');
                    } else {
                        type_into(&mut text, data);
                    }
                    self.mode = Mode::Commenting(text);
                }
            }
            Mode::Searching(mut text) => {
                if enter {
                    self.found = Some(text).filter(|text| !text.is_empty());
                    self.find(true, true);
                } else if !escape {
                    type_into(&mut text, data);
                    self.mode = Mode::Searching(text);
                }
            }
            Mode::Outline(at) => {
                let headings = self.headings();
                if enter {
                    self.cursor = headings.get(at).copied().unwrap_or(self.cursor);
                } else if matches_key(data, "up") {
                    self.mode = Mode::Outline(at.saturating_sub(1));
                } else if matches_key(data, "down") {
                    self.mode = Mode::Outline((at + 1).min(headings.len().saturating_sub(1)));
                } else if data != "t" && !escape {
                    self.mode = Mode::Outline(at);
                }
            }
            Mode::Reading => return self.read(data, escape, page as isize),
        }
        Step::Stay
    }

    fn read(&mut self, data: &str, escape: bool, page: isize) -> Step {
        if escape {
            if self.found.take().is_none() {
                if self.comments.is_empty() {
                    return Step::Close;
                }
                self.mode = Mode::Closing;
            }
        } else if matches_key(data, "ctrl+g") {
            return Step::Edit;
        } else if matches_key(data, "up") {
            self.go(-1);
        } else if matches_key(data, "down") {
            self.go(1);
        } else if matches_key(data, "ctrl+u") {
            self.go(-page);
        } else if matches_key(data, "ctrl+d") {
            self.go(page);
        } else {
            match data {
                "c" => {
                    let said = self.comments.get(&self.line_number()).cloned();
                    self.mode = Mode::Commenting(said.unwrap_or_default());
                }
                "d" => {
                    self.comments.remove(&self.line_number());
                }
                "t" => self.mode = Mode::Outline(0),
                "l" => {
                    self.bare = !self.bare;
                    self.go(0);
                }
                "/" => self.mode = Mode::Searching(String::new()),
                "n" => self.find(true, false),
                "N" => self.find(false, false),
                "g" => self.go(isize::MIN),
                "G" => self.go(isize::MAX),
                _ => {}
            }
        }
        Step::Stay
    }

    fn render(&self, theme: &Theme, width: usize, height: usize) -> Vec<String> {
        let dim = |text: &str| theme.fg("dim", text);
        if let Mode::Outline(at) = &self.mode {
            let mut lines = vec![format!(" {} — Outline", self.name)];
            for (index, heading) in self.headings().into_iter().enumerate() {
                let line = &self.lines[heading];
                let indent = " ".repeat(line.heading.unwrap_or(1).saturating_sub(1) * 2);
                let mark = if index == *at { ">" } else { " " };
                lines.push(format!("{mark} {indent}{}", strip_marks(&line.text)));
            }
            lines.push(dim("  ↑/↓ navigate · enter jump · t back"));
            return lines;
        }
        let mut body = Vec::new();
        let mut at = 0;
        for (index, line) in self.lines.iter().enumerate() {
            if self.bare && line.text.is_empty() {
                continue;
            }
            let mark = if index == self.cursor { ">" } else { " " };
            if index == self.cursor {
                at = body.len();
            }
            let said = line.number.and_then(|number| self.comments.get(&number));
            let head = match line.number {
                _ if self.bare => format!("{mark}   "),
                Some(number) if said.is_some() => format!("{mark} {number:>3} 💬  "),
                Some(number) => format!("{mark} {number:>3}     "),
                None => " ".repeat(10),
            };
            let text = if line.text == RULE {
                "─".repeat(width.saturating_sub(visible_width(&head)))
            } else {
                line.text.clone()
            };
            body.push(format!("{head}{text}").trim_end().to_owned());
            for (index, row) in said.iter().flat_map(|said| said.lines()).enumerate() {
                let edge = if index == 0 { "╰─" } else { "  " };
                body.push(format!(
                    "          {}",
                    theme.fg("accent", &format!("{edge} {row}"))
                ));
            }
        }
        let from = at
            .saturating_sub(height / 2)
            .min(body.len().saturating_sub(height));
        let mut lines = vec![format!(" {}", self.name)];
        lines.extend(body.into_iter().skip(from).take(height));
        lines.push(String::new());
        match &self.mode {
            Mode::Commenting(text) => {
                lines.push(format!("  Comment (L{}):", self.line_number()));
                if text.is_empty() {
                    lines.push(dim("  Type your comment (Shift+Enter for newline)..."));
                }
                lines.extend(
                    text.split('\n')
                        .filter(|_| !text.is_empty())
                        .map(|row| format!("  {row}")),
                );
                lines.push(dim(
                    "  enter save · shift/alt/\\+enter newline · esc cancel",
                ));
            }
            Mode::Searching(text) => {
                lines.push(format!("  Search: /{text}"));
                lines.push(dim("  enter confirm · esc cancel"));
            }
            Mode::Closing => {
                lines.push(format!(
                    "  You have {} unsent comment(s). Send to agent?",
                    self.comments.len()
                ));
                lines.push(dim("  y send + close · n discard + close · esc cancel"));
            }
            Mode::Reading | Mode::Outline(_) => {
                let mut keys = vec!["c comment".to_owned()];
                if self.comments.contains_key(&self.line_number()) {
                    keys.push("d delete".into());
                }
                keys.extend(["ctrl+g editor", "t outline"].map(str::to_owned));
                keys.push(
                    if self.bare {
                        "l show lines"
                    } else {
                        "l hide lines"
                    }
                    .into(),
                );
                keys.extend(
                    ["/ search", "g/G top/bottom", "ctrl+u/ctrl+d half page"].map(str::to_owned),
                );
                match &self.found {
                    Some(text) => {
                        keys.push(format!("n/N next/prev (\"{text}\")"));
                        keys.push("esc clear search".into());
                    }
                    None => keys.push("esc close".into()),
                }
                // Keys that do not fit go on to the next line whole.
                let mut row = String::from(" ");
                for key in keys {
                    let part = if row.trim().is_empty() {
                        format!(" {key}")
                    } else {
                        format!(" · {key}")
                    };
                    if visible_width(&row) + visible_width(&part) > width {
                        lines.push(dim(&row));
                        row = format!("  {key}");
                    } else {
                        row.push_str(&part);
                    }
                }
                lines.push(dim(&row));
            }
        }
        lines
    }
}

fn type_into(text: &mut String, data: &str) {
    if matches_key(data, "backspace") {
        text.pop();
        return;
    }
    let pasted = data
        .strip_prefix("\x1b[200~")
        .map(|rest| rest.trim_end_matches("\x1b[201~"));
    let typed = pasted.unwrap_or(data);
    if pasted.is_some() || !typed.chars().any(char::is_control) {
        text.push_str(typed);
    }
}

/// Stands for a table's rule, drawn as wide as the screen.
const RULE: &str = "\u{0}rule";

static INLINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\*\*(?P<bold>[^*]+)\*\*|`(?P<code>[^`]+)`|!?\[(?P<link>[^\]]*)\]\([^)]*\)")
        .expect("literal pattern")
});
static STYLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").expect("literal pattern"));

fn strip_marks(text: &str) -> String {
    STYLE.replace_all(text, "").into_owned()
}

fn inline(text: &str) -> String {
    INLINE
        .replace_all(text, |found: &Captures<'_>| {
            if let Some(bold) = found.name("bold") {
                format!("\x1b[1m{}\x1b[22m", bold.as_str())
            } else if let Some(code) = found.name("code") {
                format!("\x1b[36m{}\x1b[39m", code.as_str())
            } else {
                format!("\x1b[4m{}\x1b[24m", &found["link"])
            }
        })
        .into_owned()
}

fn cells(row: &str) -> Vec<String> {
    row.trim()
        .trim_matches('|')
        .split('|')
        .map(|cell| inline(cell.trim()))
        .collect()
}

/// A file as the viewer shows it: Markdown without its marks, each line with its number.
fn shown_lines(text: &str, markdown: bool) -> Vec<Line> {
    let source: Vec<&str> = text.lines().collect();
    let mut lines = Vec::new();
    let mut fenced = false;
    for (index, raw) in source.iter().enumerate() {
        let trimmed = raw.trim_start();
        let indent = &raw[..raw.len() - trimmed.len()];
        let (mut number, mut heading) = (Some(index + 1), None);
        let shown = if !markdown {
            (*raw).to_owned()
        } else if trimmed.starts_with("```") {
            fenced = !fenced;
            continue;
        } else if fenced {
            format!("  {raw}")
        } else if trimmed.starts_with('|') {
            if trimmed.chars().all(|c| "|-: ".contains(c)) {
                number = None;
                RULE.to_owned()
            } else {
                let table = |row: &&str| row.trim_start().starts_with('|');
                let from = source[..index]
                    .iter()
                    .rposition(|row| !table(row))
                    .map_or(0, |at| at + 1);
                let rows: Vec<Vec<String>> = source[from..]
                    .iter()
                    .take_while(|row| table(row))
                    .map(|row| cells(row))
                    .collect();
                let own = cells(raw);
                let padded: Vec<String> = own
                    .iter()
                    .enumerate()
                    .map(|(column, cell)| {
                        let width = rows
                            .iter()
                            .filter(|row| !row.iter().all(|c| c.chars().all(|c| "-: ".contains(c))))
                            .filter_map(|row| row.get(column))
                            .map(|cell| visible_width(cell))
                            .max()
                            .unwrap_or(0);
                        format!(
                            " {cell}{} ",
                            " ".repeat(width.saturating_sub(visible_width(cell)))
                        )
                    })
                    .collect();
                padded.join("│")
            }
        } else if let Some((marks, title)) = trimmed
            .split_once(' ')
            .filter(|(marks, _)| marks.len() <= 6 && marks.bytes().all(|b| b == b'#'))
        {
            heading = Some(marks.len());
            format!("\x1b[1m{}\x1b[22m", inline(title.trim()))
        } else if let Some(item) = trimmed.strip_prefix("- ").or(trimmed.strip_prefix("* ")) {
            format!("{indent}• {}", inline(item))
        } else {
            inline(raw)
        };
        lines.push(Line {
            number,
            text: shown,
            heading,
        });
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(text: &str) -> Viewer {
        Viewer {
            name: "plan.md".into(),
            lines: shown_lines(text, true),
            cursor: 0,
            comments: BTreeMap::new(),
            bare: false,
            found: None,
            mode: Mode::Reading,
        }
    }

    #[test]
    fn markdown_is_shown_without_its_marks_and_keeps_the_files_line_numbers() {
        let lines = shown_lines(
            "# A **b**\n\n| x | y |\n|---|---|\n| 10 | 2 |\n- [i](u)\n```sh\nls\n```",
            true,
        );
        let shown: Vec<(Option<usize>, String)> = lines
            .iter()
            .map(|line| (line.number, strip_marks(&line.text)))
            .collect();
        assert_eq!(
            shown,
            [
                (Some(1), "A b".into()),
                (Some(2), String::new()),
                (Some(3), " x  │ y ".into()),
                (None, RULE.into()),
                (Some(5), " 10 │ 2 ".into()),
                (Some(6), "• i".into()),
                (Some(8), "  ls".into()),
            ]
        );
    }

    #[test]
    fn a_comment_stays_with_its_line_until_it_is_sent() {
        let mut viewer = viewer("one\ntwo\nthree");
        for key in ["\x1b[B", "c", "more", "\r"] {
            assert!(matches!(viewer.input(key, 10), Step::Stay), "{key:?}");
        }
        assert_eq!(viewer.comments, BTreeMap::from([(2, "more".to_owned())]));
        assert!(matches!(viewer.input("\x1b", 10), Step::Stay));
        assert!(matches!(viewer.input("y", 10), Step::Send));
    }

    #[test]
    fn a_search_goes_round_the_file_both_ways() {
        let mut viewer = viewer("foo\nbar\nfoo two");
        for key in ["/", "FOO", "\r"] {
            viewer.input(key, 10);
        }
        let mut seen = vec![viewer.cursor];
        for key in ["n", "n", "N"] {
            viewer.input(key, 10);
            seen.push(viewer.cursor);
        }
        assert_eq!(seen, [0, 2, 0, 2]);
    }
}
