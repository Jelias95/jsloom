//! Read-only terminal project browser.
//!
//! `run` borrows the terminal (raw mode plus the alternate screen) for as long
//! as it is open and restores it on every exit path. All data comes from the
//! registry inventory; the only extra work is an explicit, on-demand walk of
//! the selected project's `node_modules`.

use std::{
    collections::HashMap,
    fs,
    io::{self, Stdout, Write as _},
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    queue,
    style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::registry::{self, Item, Registry};

const MIN_WIDTH: u16 = 24;
const MIN_HEIGHT: u16 = 7;
const POLL: Duration = Duration::from_millis(120);
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Terminal handle that restores the user's screen even when drawing fails.
struct Screen {
    out: Stdout,
    active: bool,
}

impl Screen {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("enabling terminal raw mode")?;
        let mut out = io::stdout();
        let ready = queue!(out, EnterAlternateScreen, cursor::Hide).and_then(|()| out.flush());
        if let Err(err) = ready {
            let _ = terminal::disable_raw_mode();
            return Err(err).context("opening the alternate screen");
        }
        Ok(Self { out, active: true })
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let _ = queue!(self.out, cursor::Show, LeaveAlternateScreen);
        let _ = self.out.flush();
        let _ = terminal::disable_raw_mode();
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.restore();
    }
}

#[derive(Default)]
enum Storage {
    #[default]
    Unknown,
    Measuring,
    Done(String),
}

struct App {
    items: Vec<Item>,
    view: Vec<usize>,
    selected: usize,
    offset: usize,
    page: usize,
    filter: String,
    editing: bool,
    storage: HashMap<PathBuf, Storage>,
    pending: Option<(PathBuf, Receiver<String>)>,
    message: Option<String>,
    tick: usize,
    quit: bool,
}

impl App {
    fn new(items: Vec<Item>) -> Self {
        let mut app = Self {
            items,
            view: Vec::new(),
            selected: 0,
            offset: 0,
            page: 1,
            filter: String::new(),
            editing: false,
            storage: HashMap::new(),
            pending: None,
            message: None,
            tick: 0,
            quit: false,
        };
        app.rebuild(None);
        app
    }

    fn rebuild(&mut self, keep: Option<&PathBuf>) {
        let needle = self.filter.to_lowercase();
        self.view = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                needle.is_empty()
                    || format!(
                        "{}\n{}\n{}\n{}\n{}",
                        item.root.display(),
                        item.node,
                        item.manager,
                        item.status,
                        item.detail
                    )
                    .to_lowercase()
                    .contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();
        self.selected = keep
            .and_then(|root| self.view.iter().position(|&i| &self.items[i].root == root))
            .unwrap_or(0)
            .min(self.view.len().saturating_sub(1));
        self.offset = 0;
    }

    fn selected(&self) -> Option<&Item> {
        self.view.get(self.selected).map(|&i| &self.items[i])
    }

    fn selection_root(&self) -> Option<PathBuf> {
        self.selected().map(|item| item.root.clone())
    }

    fn refresh(&mut self, db: &Registry) {
        let keep = self.selection_root();
        match db.inventory() {
            Ok(items) => {
                self.items = items;
                self.rebuild(keep.as_ref());
                self.storage.clear();
                self.pending = None;
                self.message = Some(format!("refreshed · {} projects", self.items.len()));
            }
            Err(err) => self.message = Some(format!("refresh failed: {err:#}")),
        }
    }

    fn measure(&mut self) {
        if self.pending.is_some() {
            self.message = Some("still measuring storage…".into());
            return;
        }
        let Some(item) = self.selected() else {
            return;
        };
        let root = item.root.clone();
        if self.storage.contains_key(&root) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let path = root.join("node_modules");
        let present = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
        if !present {
            self.storage
                .insert(root, Storage::Done("no node_modules".into()));
            return;
        }
        thread::spawn(move || {
            let _ = tx.send(registry::tree_size(&path));
        });
        self.storage.insert(root.clone(), Storage::Measuring);
        self.pending = Some((root, rx));
    }

    fn poll_storage(&mut self) {
        let Some((root, rx)) = self.pending.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(size) => {
                self.storage.insert(root, Storage::Done(size));
            }
            Err(TryRecvError::Disconnected) => {
                self.storage
                    .insert(root, Storage::Done("unavailable".into()));
            }
            Err(TryRecvError::Empty) => self.pending = Some((root, rx)),
        }
    }

    fn handle_key(&mut self, key: KeyEvent, db: &Registry) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        self.message = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
            self.quit = true;
            return;
        }
        if self.editing {
            match key.code {
                KeyCode::Esc => {
                    self.editing = false;
                    self.filter.clear();
                    self.rebuild(None);
                }
                KeyCode::Enter => self.editing = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.rebuild(None);
                }
                KeyCode::Char(c) if !ctrl && !c.is_control() => {
                    self.filter.push(c);
                    self.rebuild(None);
                }
                _ => (),
            }
            return;
        }
        let len = self.view.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('j') | KeyCode::Down if len > 0 => {
                self.selected = (self.selected + 1).min(len - 1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::PageDown if len > 0 => {
                self.selected = (self.selected + self.page.max(1)).min(len - 1);
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(self.page.max(1));
            }
            KeyCode::Home => self.selected = 0,
            KeyCode::End if len > 0 => self.selected = len - 1,
            KeyCode::Char('/') | KeyCode::Char('f') => self.editing = true,
            KeyCode::Enter => self.measure(),
            KeyCode::Char('r') => self.refresh(db),
            _ => (),
        }
    }
}

fn status_color(status: &str) -> Color {
    match status {
        "active" | "ready (pnp)" => Color::Green,
        "sleeping" | "stale" => Color::Yellow,
        "missing" => Color::Red,
        "incomplete" | "changed" => Color::Magenta,
        _ => Color::DarkGrey,
    }
}

/// Replace terminal control characters so registry or filesystem data can
/// never move the cursor, clear the screen, or inject escapes of its own.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn fit(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let step = c.width().unwrap_or(0);
        if used + step + 1 > max {
            break;
        }
        out.push(c);
        used += step;
    }
    out.push('…');
    out
}

/// Keep the tail of a long path, where the project name lives.
fn fit_end(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    if max <= 1 {
        return "…".into();
    }
    let mut tail = Vec::new();
    let mut used = 0;
    for c in text.chars().rev() {
        let step = c.width().unwrap_or(0);
        if used + step + 1 > max {
            break;
        }
        used += step;
        tail.push(c);
    }
    let mut out = String::from("…");
    out.extend(tail.into_iter().rev());
    out
}

fn padded(text: &str, max: usize) -> String {
    let mut out = fit(text, max);
    out.push_str(&" ".repeat(max.saturating_sub(width(&out))));
    out
}

struct Columns {
    status: usize,
    when: usize,
    node: usize,
    manager: usize,
    path: usize,
}

fn columns(width: usize) -> Option<Columns> {
    if width < 60 {
        return None;
    }
    let (status, when, node, manager) = (12, 20, 9, 9);
    Some(Columns {
        status,
        when,
        node,
        manager,
        path: width.saturating_sub(2 + status + when + node + manager),
    })
}

fn draw(storage: &Storage) -> String {
    match storage {
        Storage::Unknown => "not measured".into(),
        Storage::Measuring => "measuring…".into(),
        Storage::Done(size) => size.clone(),
    }
}

fn render(app: &mut App, width: u16, height: u16) -> io::Result<()> {
    let mut out = io::stdout();
    queue!(out, Clear(ClearType::All), cursor::MoveTo(0, 0))?;
    let (w, h) = (width as usize, height as usize);
    if w < MIN_WIDTH as usize || h < MIN_HEIGHT as usize {
        queue!(out, Print(padded("terminal too small", w)))?;
        return out.flush();
    }
    render_full(&mut out, app, w, h)
}

fn render_full(out: &mut impl io::Write, app: &mut App, w: usize, h: usize) -> io::Result<()> {
    let total = app.items.len();
    let shown = app.view.len();

    let title = match app.selected() {
        Some(item) => format!(
            " nv dashboard  ·  {}  ·  node {}  ·  {} ",
            clean(&item.status),
            clean(&item.node),
            clean(&item.manager)
        ),
        None => " nv dashboard ".to_string(),
    };
    queue!(
        out,
        SetAttribute(Attribute::Bold),
        SetForegroundColor(Color::Cyan),
        Print(padded(&title, w)),
        ResetColor,
        SetAttribute(Attribute::Reset),
        cursor::MoveToNextLine(1)
    )?;

    if app.editing {
        let text = format!("filter: {}", clean(&app.filter));
        queue!(
            out,
            SetForegroundColor(Color::Yellow),
            Print(padded(&text, w)),
            ResetColor
        )?;
        let x = (width(&text) as u16).min(w.saturating_sub(1) as u16);
        queue!(out, cursor::MoveTo(x, 1), cursor::Show)?;
    } else {
        queue!(out, cursor::Hide)?;
        if let Some(message) = &app.message {
            queue!(
                out,
                SetForegroundColor(Color::Yellow),
                Print(padded(&clean(message), w)),
                ResetColor
            )?;
        } else {
            let search = if app.filter.is_empty() {
                format!(" {total} projects")
            } else {
                format!(
                    " filter \"{}\" · {shown} of {total} projects",
                    clean(&app.filter)
                )
            };
            queue!(out, Print(padded(&search, w)))?;
        }
    }
    queue!(out, cursor::MoveToNextLine(1))?;

    let rows = h.saturating_sub(6);
    app.page = rows.max(1);
    if app.selected < app.offset {
        app.offset = app.selected;
    } else if app.selected >= app.offset + app.page {
        app.offset = app.selected + 1 - app.page;
    }
    app.offset = app.offset.min(shown.saturating_sub(1));

    let cols = columns(w);
    let header = match &cols {
        Some(c) => format!(
            "  {:<sw$}{:<tw$}{:<nw$}{:<mw$}PATH",
            "STATUS",
            "LAST USED",
            "NODE",
            "MANAGER",
            sw = c.status,
            tw = c.when,
            nw = c.node,
            mw = c.manager
        ),
        None => "  STATUS  PATH".to_string(),
    };
    queue!(
        out,
        SetAttribute(Attribute::Bold),
        Print(padded(&header, w)),
        SetAttribute(Attribute::Reset),
        cursor::MoveToNextLine(1)
    )?;

    if shown == 0 {
        let empty = if total == 0 {
            "no projects recorded".to_string()
        } else {
            format!("no projects match \"{}\"", clean(&app.filter))
        };
        queue!(
            out,
            cursor::MoveToNextLine(1),
            Print(padded(&format!("   {empty}"), w)),
            cursor::MoveToNextLine(1),
            SetForegroundColor(Color::DarkGrey),
            Print(padded("   / changes the filter, r refreshes, q quits", w)),
            ResetColor
        )?;
        for _ in 0..rows.saturating_sub(2) {
            queue!(out, cursor::MoveToNextLine(1))?;
        }
    } else {
        for row in 0..rows {
            let index = app.offset + row;
            if index >= shown {
                queue!(out, cursor::MoveToNextLine(1))?;
                continue;
            }
            let item = &app.items[app.view[index]];
            let active = index == app.selected;
            if active {
                queue!(out, SetAttribute(Attribute::Reverse))?;
            }
            queue!(
                out,
                Print(if active { "› " } else { "  " }),
                SetForegroundColor(status_color(&item.status))
            )?;
            match &cols {
                Some(c) => {
                    let path = fit_end(&clean(&item.root.display().to_string()), c.path);
                    queue!(
                        out,
                        Print(padded(&clean(&item.status), c.status)),
                        ResetColor,
                        Print(padded(&clean(&item.last_used), c.when)),
                        Print(padded(&clean(&item.node), c.node)),
                        Print(padded(&clean(&item.manager), c.manager)),
                        Print(padded(&path, c.path))
                    )?;
                }
                None => {
                    let status_w = 12.min(w.saturating_sub(4));
                    let path = fit_end(
                        &clean(&item.root.display().to_string()),
                        w.saturating_sub(2 + status_w),
                    );
                    queue!(
                        out,
                        Print(padded(&clean(&item.status), status_w)),
                        ResetColor,
                        Print(padded(&path, w.saturating_sub(2 + status_w)))
                    )?;
                }
            }
            queue!(
                out,
                SetAttribute(Attribute::Reset),
                cursor::MoveToNextLine(1)
            )?;
        }
    }

    // Details: project path, detail plus storage, then the key hint.
    queue!(out, cursor::MoveTo(0, h.saturating_sub(3) as u16))?;
    if let Some(item) = app.selected() {
        let root = clean(&item.root.display().to_string());
        let detail = clean(&item.detail);
        let storage = draw(app.storage.get(&item.root).unwrap_or(&Storage::Unknown));
        queue!(
            out,
            SetAttribute(Attribute::Bold),
            Print(padded(&fit_end(&root, w), w)),
            SetAttribute(Attribute::Reset),
            cursor::MoveToNextLine(1),
            SetForegroundColor(Color::DarkGrey),
            Print(padded(&fit(&format!("{storage}  ·  {detail}"), w), w)),
            ResetColor,
            cursor::MoveToNextLine(1)
        )?;
    } else {
        queue!(out, cursor::MoveToNextLine(2))?;
    }
    let spin = if app.pending.is_some() {
        SPINNER[app.tick % SPINNER.len()]
    } else {
        ' '
    };
    let hint = format!(" {spin} ↑↓/jk move  Enter inspect  / filter  r refresh  q quit");
    queue!(
        out,
        SetForegroundColor(Color::DarkGrey),
        Print(padded(&fit(&hint, w), w)),
        ResetColor
    )?;
    out.flush()
}

pub fn run(db: &Registry) -> Result<()> {
    let items = db.inventory().context("reading project inventory")?;
    let mut app = App::new(items);
    let mut screen = Screen::enter()?;
    let result = event_loop(&mut app, db);
    screen.restore();
    result
}

fn event_loop(app: &mut App, db: &Registry) -> Result<()> {
    loop {
        app.poll_storage();
        let (width, height) = terminal::size().unwrap_or((80, 24));
        render(app, width, height).context("drawing dashboard")?;
        if app.quit {
            return Ok(());
        }
        let ready = if app.pending.is_some() {
            event::poll(POLL).context("polling terminal")?
        } else {
            true
        };
        if ready {
            match event::read().context("reading terminal event")? {
                Event::Key(key) => app.handle_key(key, db),
                Event::Resize(..) => (),
                _ => (),
            }
        }
        app.tick = app.tick.wrapping_add(1);
        if app.quit {
            return Ok(());
        }
    }
}
