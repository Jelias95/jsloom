//! Read-only terminal project browser.
//!
//! `run` draws the cached registry snapshot immediately, then merges a
//! background discovery + inventory pass. The terminal (raw mode plus the
//! alternate screen) is restored on every exit path. Nothing here deletes
//! files or executes programs; `c` prints a `cd` command after exit.

use std::{
    collections::HashMap,
    fs,
    io::{self, Stdout, Write as _},
    path::{Path, PathBuf},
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

const MIN_WIDTH: u16 = 30;
const MIN_HEIGHT: u16 = 8;
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const SCAN_DEPTH: usize = 4;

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

enum Storage {
    Measuring,
    Done(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Name,
    Status,
    Used,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Sort::Name => Sort::Status,
            Sort::Status => Sort::Used,
            Sort::Used => Sort::Name,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Sort::Name => "name",
            Sort::Status => "status",
            Sort::Used => "last used",
        }
    }
}

/// Structured narrowing on top of the free-text filter.
#[derive(PartialEq)]
enum Scope {
    Branch(Option<String>),
    Node(String),
    Repo(PathBuf),
}

impl Scope {
    fn matches(&self, item: &Item) -> bool {
        match self {
            Scope::Branch(b) => item.checkout.as_ref().is_some_and(|c| &c.branch == b),
            Scope::Node(v) => node_of(item) == v,
            Scope::Repo(common) => item.checkout.as_ref().is_some_and(|c| &c.common == common),
        }
    }

    fn label(&self) -> String {
        match self {
            Scope::Branch(b) => format!("branch {}", b.as_deref().unwrap_or("(detached)")),
            Scope::Node(v) => format!("node {v}"),
            Scope::Repo(common) => format!("repo {}", repo_name(common)),
        }
    }
}

type Scan = Receiver<Result<Vec<Item>, String>>;

struct App {
    home: PathBuf,
    cwd: PathBuf,
    items: Vec<Item>,
    view: Vec<usize>,
    selected: usize,
    offset: usize,
    page: usize,
    filter: String,
    editing: bool,
    scope: Option<Scope>,
    sort: Sort,
    storage: HashMap<PathBuf, Storage>,
    measuring: Option<(PathBuf, Receiver<String>)>,
    scan: Option<Scan>,
    scanned: bool,
    message: Option<String>,
    copy: Option<String>,
    tick: usize,
    quit: bool,
}

/// Version shown for an item: the pin read from the project once the full
/// inventory arrives, otherwise the last recorded install.
fn node_of(item: &Item) -> &str {
    if item.node.is_empty() {
        item.installed_node.as_deref().unwrap_or("")
    } else {
        &item.node
    }
}

fn manager_of(item: &Item) -> &str {
    if item.manager.is_empty() {
        item.installed_manager.as_deref().unwrap_or("")
    } else {
        &item.manager
    }
}

fn repo_name(common: &Path) -> String {
    // `common` is the shared `.git` directory; name the repo by its parent.
    let dir = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().unwrap_or(common)
    } else {
        common
    };
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string())
}

fn status_rank(status: &str) -> u8 {
    match status {
        "missing" | "invalid" | "changed" | "unreadable" => 0,
        "stale" | "incomplete" => 1,
        "active" | "ready (pnp)" | "ready (empty)" => 2,
        "sleeping" => 3,
        "unmanaged" | "discovered" => 4,
        _ => 5,
    }
}

/// Start discovery plus a full inventory on a separate registry connection so
/// the UI thread never waits on the directory walk or hashing.
fn spawn_scan(home: &Path, cwd: &Path) -> Scan {
    let (tx, rx) = mpsc::channel();
    let (home, cwd) = (home.to_path_buf(), cwd.to_path_buf());
    thread::spawn(move || {
        let result = (|| {
            let db = Registry::open(&home)?;
            db.discover(&cwd, SCAN_DEPTH)?;
            db.inventory()
        })();
        let _ = tx.send(result.map_err(|err| format!("{err:#}")));
    });
    rx
}

impl App {
    fn new(home: &Path, cwd: &Path, items: Vec<Item>) -> Self {
        let mut app = Self {
            home: home.to_path_buf(),
            cwd: cwd.to_path_buf(),
            items,
            view: Vec::new(),
            selected: 0,
            offset: 0,
            page: 1,
            filter: String::new(),
            editing: false,
            scope: None,
            sort: Sort::Name,
            storage: HashMap::new(),
            measuring: None,
            scan: None,
            scanned: false,
            message: None,
            copy: None,
            tick: 0,
            quit: false,
        };
        app.rebuild(None);
        app.rescan();
        app
    }

    fn busy(&self) -> bool {
        self.scan.is_some() || self.measuring.is_some()
    }

    fn rebuild(&mut self, keep: Option<&Path>) {
        let needle = self.filter.to_lowercase();
        let items = &self.items;
        self.view = (0..items.len())
            .filter(|&i| {
                let item = &items[i];
                self.scope.as_ref().is_none_or(|s| s.matches(item))
                    && (needle.is_empty() || haystack(item).contains(&needle))
            })
            .collect();
        match self.sort {
            Sort::Name => (), // inventory is already ordered by root
            Sort::Status => self
                .view
                .sort_by_key(|&i| (status_rank(&items[i].status), &items[i].root)),
            Sort::Used => self
                .view
                .sort_by_key(|&i| (std::cmp::Reverse(items[i].last_used_unix), &items[i].root)),
        }
        self.selected = keep
            .and_then(|root| self.view.iter().position(|&i| items[i].root == root))
            .unwrap_or(0)
            .min(self.view.len().saturating_sub(1));
    }

    fn selected(&self) -> Option<&Item> {
        self.view.get(self.selected).map(|&i| &self.items[i])
    }

    fn keep(&self) -> Option<PathBuf> {
        self.selected().map(|item| item.root.clone())
    }

    fn rescan(&mut self) {
        if self.scan.is_some() {
            self.message = Some("scan already running…".into());
            return;
        }
        self.scan = Some(spawn_scan(&self.home, &self.cwd));
    }

    fn poll_scan(&mut self) {
        let Some(rx) = &self.scan else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("scan thread stopped".into()),
        };
        self.scan = None;
        match result {
            Ok(items) => {
                let keep = self.keep();
                self.items = items;
                self.scanned = true;
                self.storage.clear();
                self.measuring = None;
                self.rebuild(keep.as_deref());
            }
            Err(err) => self.message = Some(format!("scan failed: {err}")),
        }
    }

    fn measure(&mut self) {
        if self.measuring.is_some() {
            self.message = Some("still measuring storage…".into());
            return;
        }
        let Some(root) = self.keep() else {
            return;
        };
        if self.storage.contains_key(&root) {
            return;
        }
        let path = root.join("node_modules");
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            self.storage
                .insert(root, Storage::Done("no node_modules".into()));
            return;
        }
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(registry::tree_size(&path));
        });
        self.storage.insert(root.clone(), Storage::Measuring);
        self.measuring = Some((root, rx));
    }

    fn poll_storage(&mut self) {
        let Some((root, rx)) = self.measuring.take() else {
            return;
        };
        let done = match rx.try_recv() {
            Ok(size) => size,
            Err(TryRecvError::Disconnected) => "unavailable".into(),
            Err(TryRecvError::Empty) => {
                self.measuring = Some((root, rx));
                return;
            }
        };
        self.storage.insert(root, Storage::Done(done));
    }

    fn set_scope(&mut self, scope: Option<Scope>) {
        let keep = self.keep();
        let same = self.scope == scope;
        self.scope = if same { None } else { scope };
        self.rebuild(keep.as_deref());
    }

    fn scope_from_selected(&mut self, key: char) {
        let Some(item) = self.selected() else {
            return;
        };
        let scope = match key {
            'b' => match &item.checkout {
                Some(c) => Some(Scope::Branch(c.branch.clone())),
                None => return self.message = Some("not a git checkout".into()),
            },
            'w' => match &item.checkout {
                Some(c) => Some(Scope::Repo(c.common.clone())),
                None => return self.message = Some("not a git checkout".into()),
            },
            _ => match node_of(item) {
                "" => return self.message = Some("no node version known yet".into()),
                v => Some(Scope::Node(v.to_string())),
            },
        };
        self.set_scope(scope);
    }

    fn handle_key(&mut self, key: KeyEvent) {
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
            let keep = self.keep();
            match key.code {
                KeyCode::Esc => {
                    self.editing = false;
                    self.filter.clear();
                }
                KeyCode::Enter | KeyCode::Down | KeyCode::Up => self.editing = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Char('u') if ctrl => self.filter.clear(),
                KeyCode::Char(c) if !ctrl && !c.is_control() => self.filter.push(c),
                _ => return,
            }
            self.rebuild(keep.as_deref());
            return;
        }
        let len = self.view.len();
        let last = len.saturating_sub(1);
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc if self.scope.is_some() || !self.filter.is_empty() => {
                let keep = self.keep();
                self.scope = None;
                self.filter.clear();
                self.rebuild(keep.as_deref());
            }
            KeyCode::Esc => self.quit = true,
            KeyCode::Char('j') | KeyCode::Down => self.selected = (self.selected + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::PageDown => self.selected = (self.selected + self.page).min(last),
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(self.page),
            KeyCode::Home | KeyCode::Char('g') => self.selected = 0,
            KeyCode::End | KeyCode::Char('G') => self.selected = last,
            KeyCode::Char('/' | 'f') => self.editing = true,
            KeyCode::Enter | KeyCode::Char('i') => self.measure(),
            KeyCode::Char('r') => self.rescan(),
            KeyCode::Char('s') => {
                let keep = self.keep();
                self.sort = self.sort.next();
                self.rebuild(keep.as_deref());
                self.message = Some(format!("sorted by {}", self.sort.label()));
            }
            KeyCode::Char(c @ ('b' | 'v' | 'w')) => self.scope_from_selected(c),
            KeyCode::Char('c') => {
                if let Some(root) = self.keep() {
                    let path = root.to_string_lossy();
                    if path.chars().any(char::is_control) {
                        self.message = Some(
                            "Cannot print a path containing terminal control characters".into(),
                        );
                    } else {
                        self.copy = Some(format!("cd {}", quote(&path)));
                        self.quit = true;
                    }
                }
            }
            _ => (),
        }
    }
}

fn haystack(item: &Item) -> String {
    let mut text = format!(
        "{}\n{}\n{}\n{}\n{}",
        item.root.display(),
        node_of(item),
        manager_of(item),
        item.status,
        item.detail
    );
    if let Some(branch) = item.checkout.as_ref().and_then(|c| c.branch.as_deref()) {
        text.push('\n');
        text.push_str(branch);
    }
    text.to_lowercase()
}

/// POSIX single-quote unless the path is plainly safe.
fn quote(text: &str) -> String {
    let safe = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+,:@%~".contains(c));
    if safe {
        text.into()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

fn status_color(status: &str) -> Color {
    match status {
        "active" | "ready (pnp)" | "ready (empty)" => Color::Green,
        "sleeping" | "stale" => Color::Yellow,
        "missing" | "invalid" | "unreadable" => Color::Red,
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
    if max == 0 {
        return String::new();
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

/// Path relative to the scan directory (or `~`) so the project name, not the
/// shared prefix, uses the column.
fn short_path(root: &Path, cwd: &Path, home: Option<&Path>) -> String {
    if let Ok(rel) = root.strip_prefix(cwd) {
        let rel = rel.display().to_string();
        return if rel.is_empty() { ".".into() } else { rel };
    }
    if let Some(rel) = home.and_then(|h| root.strip_prefix(h).ok()) {
        return format!("~/{}", rel.display());
    }
    root.display().to_string()
}

fn branch_label(item: &Item) -> String {
    match &item.checkout {
        Some(c) => {
            let name = c.branch.as_deref().unwrap_or("(detached)");
            if c.linked {
                format!("{name} ⎇")
            } else {
                name.into()
            }
        }
        None => String::new(),
    }
}

/// Fixed column widths per terminal width; the project column takes the rest.
/// Columns are dropped (least useful first) rather than overlapping.
struct Columns {
    status: usize,
    branch: usize,
    node: usize,
    manager: usize,
    when: usize,
}

fn columns(w: usize) -> Columns {
    let mut c = Columns {
        status: 12,
        branch: 18,
        node: 10,
        manager: 12,
        when: 10,
    };
    // Keep at least 20 cells for the project.
    let need = |c: &Columns| 2 + c.status + c.branch + c.node + c.manager + c.when + 20;
    for drop in [3, 4, 2, 1] {
        if need(&c) <= w {
            break;
        }
        match drop {
            3 => c.manager = 0,
            4 => c.when = 0,
            2 => c.node = 0,
            _ => c.branch = 0,
        }
    }
    c
}

fn draw(storage: Option<&Storage>) -> &str {
    match storage {
        None => "Enter measures node_modules",
        Some(Storage::Measuring) => "measuring…",
        Some(Storage::Done(size)) => size,
    }
}

fn render(app: &mut App, width: u16, height: u16) -> io::Result<()> {
    let mut out = io::stdout();
    queue!(out, Clear(ClearType::All), cursor::MoveTo(0, 0))?;
    let (w, h) = (width as usize, height as usize);
    if width < MIN_WIDTH || height < MIN_HEIGHT {
        queue!(
            out,
            cursor::Hide,
            Print(fit("terminal too small · q quits", w))
        )?;
        return out.flush();
    }
    render_full(&mut out, app, w, h)
}

fn line(out: &mut impl io::Write, text: &str, w: usize, color: Option<Color>) -> io::Result<()> {
    if let Some(color) = color {
        queue!(out, SetForegroundColor(color))?;
    }
    queue!(
        out,
        Print(padded(text, w)),
        ResetColor,
        cursor::MoveToNextLine(1)
    )
}

fn render_full(out: &mut impl io::Write, app: &mut App, w: usize, h: usize) -> io::Result<()> {
    let total = app.items.len();
    let shown = app.view.len();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cwd = match home.as_deref().and_then(|h| app.cwd.strip_prefix(h).ok()) {
        Some(rel) => clean(&format!("~/{}", rel.display())),
        None => clean(&app.cwd.display().to_string()),
    };

    // Title: scope of the dashboard plus background state.
    let state = if app.scan.is_some() {
        format!("{} scanning", SPINNER[app.tick % SPINNER.len()])
    } else if app.scanned {
        "up to date".into()
    } else {
        "cached".into()
    };
    let title = format!(" nv · {cwd}");
    let room = w.saturating_sub(width(&state) + 1);
    queue!(
        out,
        SetAttribute(Attribute::Bold),
        SetForegroundColor(Color::Cyan),
        Print(padded(&fit_end(&title, room), room)),
        SetAttribute(Attribute::Reset),
        SetForegroundColor(if app.scan.is_some() {
            Color::Yellow
        } else {
            Color::DarkGrey
        }),
        Print(state),
        Print(" "),
        ResetColor,
        cursor::MoveToNextLine(1)
    )?;

    // Status line: filter editor, message, or counts.
    if app.editing {
        let text = format!(" filter › {}", clean(&app.filter));
        line(out, &text, w, Some(Color::Yellow))?;
    } else if let Some(message) = &app.message {
        line(out, &format!(" {}", clean(message)), w, Some(Color::Yellow))?;
    } else {
        let mut text = format!(" {shown} of {total} projects · sort {}", app.sort.label());
        if let Some(scope) = &app.scope {
            text.push_str(&format!(" · {}", clean(&scope.label())));
        }
        if !app.filter.is_empty() {
            text.push_str(&format!(" · \"{}\"", clean(&app.filter)));
        }
        line(out, &text, w, None)?;
    }

    let c = columns(w);
    let project = w.saturating_sub(2 + c.status + c.branch + c.node + c.manager + c.when);
    let mut header = format!("  {}", padded("PROJECT", project));
    for (label, cw) in [
        ("STATUS", c.status),
        ("BRANCH", c.branch),
        ("NODE", c.node),
        ("MANAGER", c.manager),
        ("USED", c.when),
    ] {
        header.push_str(&padded(label, cw));
    }
    queue!(out, SetAttribute(Attribute::Bold))?;
    line(out, &header, w, None)?;
    queue!(out, SetAttribute(Attribute::Reset))?;

    let rows = h.saturating_sub(6).max(1);
    app.page = rows;
    if app.selected < app.offset {
        app.offset = app.selected;
    } else if app.selected >= app.offset + rows {
        app.offset = app.selected + 1 - rows;
    }
    app.offset = app.offset.min(shown.saturating_sub(rows));

    if shown == 0 {
        let (head, hint) = if total == 0 && app.scan.is_some() {
            (
                "Looking for package.json projects…",
                "This is the first scan; results appear when it finishes.".to_string(),
            )
        } else if total == 0 {
            (
                "No projects found here yet.",
                format!(
                    "Run nv in a directory of checkouts, or nv scan <dir> (depth {SCAN_DEPTH} from {cwd})."
                ),
            )
        } else {
            (
                "No projects match.",
                "Esc clears the filter and scope.".to_string(),
            )
        };
        queue!(out, cursor::MoveToNextLine(1))?;
        line(out, &format!("   {head}"), w, None)?;
        line(out, &format!("   {hint}"), w, Some(Color::DarkGrey))?;
    } else {
        for index in app.offset..(app.offset + rows).min(shown) {
            let item = &app.items[app.view[index]];
            let active = index == app.selected;
            if active {
                queue!(out, SetAttribute(Attribute::Reverse))?;
            }
            let path = short_path(&item.root, &app.cwd, home.as_deref());
            let path = fit_end(&clean(&path), project.saturating_sub(1));
            queue!(
                out,
                Print(if active { "› " } else { "  " }),
                Print(padded(&path, project)),
                SetForegroundColor(status_color(&item.status)),
                Print(padded(&clean(&item.status), c.status)),
                ResetColor
            )?;
            let mut cells = String::new();
            for (text, cw) in [
                (branch_label(item), c.branch),
                (node_of(item).to_string(), c.node),
                (manager_of(item).to_string(), c.manager),
                (item.last_used.clone(), c.when),
            ] {
                if cw > 0 {
                    cells.push_str(&padded(&clean(&text), cw.saturating_sub(1)));
                    cells.push(' ');
                }
            }
            queue!(
                out,
                Print(cells),
                SetAttribute(Attribute::Reset),
                cursor::MoveToNextLine(1)
            )?;
        }
    }

    // Details: full path, checkout context, detail and storage, then keys.
    queue!(out, cursor::MoveTo(0, h.saturating_sub(3) as u16))?;
    if let Some(item) = app.selected() {
        let mut context = clean(&item.root.display().to_string());
        if let Some(co) = &item.checkout {
            let kind = if co.linked { "worktree of" } else { "repo" };
            context = format!("{context}  ·  {kind} {}", clean(&repo_name(&co.common)));
        }
        queue!(out, SetAttribute(Attribute::Bold))?;
        line(out, &fit_end(&context, w), w, None)?;
        queue!(out, SetAttribute(Attribute::Reset))?;
        let mut detail = draw(app.storage.get(&item.root)).to_string();
        if !item.detail.is_empty() {
            detail = format!("{detail}  ·  {}", clean(&item.detail));
        }
        line(out, &detail, w, Some(Color::DarkGrey))?;
    } else {
        queue!(out, cursor::MoveToNextLine(2))?;
    }
    const FULL: &str =
        " jk move  / filter  s sort  b branch  v node  w worktrees  ⏎ size  r rescan  c cd  q quit";
    const SHORT: &str = " / filter  s sort  w worktrees  ⏎ size  r rescan  c cd  q quit";
    let hint = if app.editing {
        " type to filter · Enter done · Esc clear · ^U erase"
    } else if width(FULL) <= w {
        FULL
    } else if width(SHORT) <= w {
        SHORT
    } else {
        " / filter  w repo  q quit"
    };
    queue!(
        out,
        SetForegroundColor(Color::DarkGrey),
        Print(padded(hint, w)),
        ResetColor
    )?;
    if app.editing {
        let x = width(&format!(" filter › {}", clean(&app.filter))).min(w.saturating_sub(1));
        queue!(out, cursor::MoveTo(x as u16, 1), cursor::Show)?;
    } else {
        queue!(out, cursor::Hide)?;
    }
    out.flush()
}

pub fn run(home: &Path, cwd: &Path) -> Result<()> {
    let items = Registry::snapshot(home).context("reading cached project inventory")?;
    let mut app = App::new(home, cwd, items);
    let mut screen = Screen::enter()?;
    let result = event_loop(&mut app);
    screen.restore();
    if let Some(command) = app.copy.filter(|_| result.is_ok()) {
        println!("{command}");
    }
    result
}

fn event_loop(app: &mut App) -> Result<()> {
    loop {
        app.poll_scan();
        app.poll_storage();
        let (width, height) = terminal::size().unwrap_or((80, 24));
        render(app, width, height).context("drawing dashboard")?;
        // Block on input when idle; wake for spinner and results while busy.
        // Avoid a full spinner interval of input latency on a small scan.
        let interval = Duration::from_millis(12 << app.tick.min(3));
        let ready = !app.busy() || event::poll(interval).context("polling terminal")?;
        if ready && let Event::Key(key) = event::read().context("reading terminal event")? {
            app.handle_key(key);
        }
        app.tick = app.tick.wrapping_add(1);
        if app.quit {
            return Ok(());
        }
    }
}
