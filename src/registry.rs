use std::collections::{BTreeSet, HashSet};
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use walkdir::WalkDir;

const DB_NAME: &str = "registry.db";

const PNP_MARKER: &str = ".pnp.cjs";

#[derive(serde::Serialize)]
pub struct Item {
    pub root: PathBuf,
    pub node: String,
    pub manager: String,
    pub installed_node: Option<String>,
    pub installed_manager: Option<String>,
    pub status: String,
    pub last_used: String,
    pub last_used_unix: Option<i64>,
    pub detail: String,
    pub checkout: Option<crate::discovery::Checkout>,
}

pub struct Registry {
    home: PathBuf,
    conn: Connection,
}

struct Entry {
    root: String,
    node: String,
    manager: String,
    stamp: Option<String>,
    last_used: i64,
    synced: bool,
    root_identity: (u64, u64),
    nm_identity: Option<(u64, u64)>,
}

fn refresh(item: &mut Item, entry: Option<Entry>, common: Option<&Path>, interrupted: bool) {
    let path = &item.root;
    let canonical = crate::platform::canonicalize(path).ok();
    item.checkout = canonical
        .as_deref()
        .and_then(crate::discovery::checkout_canonical);
    if let Some(common) = common
        && !item.checkout.as_ref().is_some_and(|c| c.common == common)
    {
        return;
    }
    if canonical.is_none() && missing(path) {
        item.status = "missing".into();
        item.detail = "Checkout absent; jsl gc can forget this entry".into();
    } else if canonical.as_ref() != Some(path) || !path.join("package.json").is_file() {
        item.status = "changed".into();
        item.detail = "Project root moved or package.json missing".into();
    } else {
        match crate::project::Project::find(path, None) {
            Ok(project) => {
                let state = match entry.as_ref() {
                    _ if interrupted => "interrupted",
                    Some(e) => match status(e) {
                        state @ ("active" | "ready (pnp)" | "ready (empty)") => {
                            match project.stamp(&e.node, &e.manager) {
                                Ok(stamp) if e.stamp.as_ref() == Some(&stamp) => state,
                                Ok(_) => "stale",
                                Err(_) => "unreadable",
                            }
                        }
                        state => state,
                    },
                    None if crate::has_install(path) => "unmanaged",
                    None => "discovered",
                };
                item.detail = match &entry {
                    _ if state == "interrupted" => {
                        "Run jsl sync to recover the interrupted install".into()
                    }
                    Some(e) => format!(
                        "Last sync: node@{}  {}  ({})",
                        e.node,
                        e.manager,
                        civil_date(e.last_used)
                    ),
                    None => "Not managed; run jsl sync or jsl run in this project".into(),
                };
                if item.checkout.as_ref().is_some_and(|c| c.linked) {
                    item.detail.push_str("  |  linked checkout");
                }
                item.status = state.into();
                item.manager = project.manager;
                item.node = project.node;
            }
            Err(err) => {
                item.status = "invalid".into();
                item.detail = format!("{err:#}");
            }
        }
    }
    if let Some(e) = entry {
        item.installed_node = Some(e.node);
        item.installed_manager = Some(e.manager);
    }
}

impl Registry {
    pub fn open(home: &Path) -> Result<Self> {
        fs::create_dir_all(home)
            .with_context(|| format!("creating JSLoom home {}", home.display()))?;
        let home = crate::platform::canonicalize(home)
            .with_context(|| format!("resolving JSLoom home {}", home.display()))?;
        let conn = Connection::open(home.join(DB_NAME))
            .with_context(|| format!("opening registry in {}", home.display()))?;
        conn.busy_timeout(Duration::from_secs(10))?;
        // Keep the WAL across short-lived clients. SQLite still syncs commits
        // and checkpoints automatically at its page limit.
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        let schema = || conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0));
        if schema()? >= 3 {
            return Ok(Self { home, conn });
        }
        // Serialise first use across multiple agents. SQLite's initial WAL
        // transition can otherwise fail with BUSY before the schema exists.
        let init = init_lock(&home)?;
        init.lock()?;
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        if schema()? >= 3 {
            return Ok(Self { home, conn });
        }
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS projects (
                root        TEXT PRIMARY KEY NOT NULL,
                node        TEXT NOT NULL,
                manager     TEXT NOT NULL,
                stamp       TEXT,
                last_used   INTEGER NOT NULL,
                synced      INTEGER NOT NULL,
                root_dev    INTEGER NOT NULL,
                root_ino    INTEGER NOT NULL,
                nm_dev      INTEGER,
                nm_ino      INTEGER
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS projects_last_used ON projects(last_used);
             CREATE TABLE IF NOT EXISTS discovered (root TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS kept_runtimes (path TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS publications (
                 root TEXT PRIMARY KEY, journal BLOB NOT NULL
             ) WITHOUT ROWID;
             ALTER TABLE projects ADD COLUMN prepared TEXT;
             PRAGMA user_version = 3;
             COMMIT;",
        )?;
        Ok(Self { home, conn })
    }

    pub fn begin_publication(&self, root: &Path, journal: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO publications VALUES (?1, ?2)",
            params![utf8_path(root)?, journal],
        )?;
        Ok(())
    }

    pub fn pending(&self, root: &Path) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT journal FROM publications WHERE root = ?1",
                [utf8_path(root)?],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn require_idle(&self, root: &Path) -> Result<()> {
        if self.pending(root)?.is_some() {
            bail!(
                "interrupted native install in {}; run jsl sync to recover",
                root.display()
            );
        }
        Ok(())
    }

    pub fn finish_publication(
        &self,
        root: &Path,
        record: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let count = tx.execute(
            "DELETE FROM publications WHERE root = ?1",
            [utf8_path(root)?],
        )?;
        if count != 1 {
            bail!("missing native install journal");
        }
        record()?;
        tx.commit()?;
        Ok(())
    }

    pub fn record(&self, root: &Path, node: &str, manager: &str, stamp: &str) -> Result<()> {
        self.record_prepared(root, node, manager, stamp, None)
    }

    pub fn prepared(&self, root: &Path) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT prepared FROM projects WHERE root = ?1 AND stamp IS NOT NULL",
                [utf8_path(root)?],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn record_prepared(
        &self,
        root: &Path,
        node: &str,
        manager: &str,
        stamp: &str,
        key: Option<&str>,
    ) -> Result<()> {
        let root = crate::platform::canonicalize(root)
            .with_context(|| format!("resolving project root {}", root.display()))?;
        let meta = real_dir_metadata(&root)
            .with_context(|| format!("project root is not a directory: {}", root.display()))?;
        let nm_meta = real_dir_metadata(&root.join("node_modules"));
        // A filesystem may immediately reuse the inode of a deleted directory.
        // Require an in-tree marker too, so a replacement isn't ours to delete.
        if nm_meta.is_some() && !marked(&root) {
            fs::File::create_new(root.join("node_modules/.jsloom-installed"))
                .context("marking managed node_modules")?;
        }
        let root_identity = identity(&root, &meta).context("identifying the project root")?;
        let (nm_dev, nm_ino) = match &nm_meta {
            Some(m) => {
                let (dev, ino) =
                    identity(&root.join("node_modules"), m).context("identifying node_modules")?;
                (Some(dev as i64), Some(ino as i64))
            }
            None => (None, None),
        };
        let synced = nm_meta.is_some() || pnp_marker(&root);
        let root = utf8_path(&root)?;
        self.conn
            .execute(
                "INSERT INTO projects
                 (root, node, manager, stamp, last_used, synced,
                  root_dev, root_ino, nm_dev, nm_ino, prepared)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(root) DO UPDATE SET
                 node = excluded.node,
                 manager = excluded.manager,
                 stamp = excluded.stamp,
                 prepared = excluded.prepared,
                 last_used = excluded.last_used,
                 synced = excluded.synced,
                 root_dev = excluded.root_dev,
                 root_ino = excluded.root_ino,
                 nm_dev = excluded.nm_dev,
                 nm_ino = excluded.nm_ino",
                params![
                    root,
                    node,
                    manager,
                    stamp,
                    now_unix(),
                    synced,
                    root_identity.0 as i64,
                    root_identity.1 as i64,
                    nm_dev,
                    nm_ino,
                    key,
                ],
            )
            .context("recording project in registry")?;
        Ok(())
    }

    pub fn stamp(&self, root: &Path) -> Result<Option<String>> {
        let Ok(canonical) = crate::platform::canonicalize(root) else {
            return Ok(None);
        };
        let Some(entry) = self.load_entry(utf8_path(&canonical)?)? else {
            return Ok(None);
        };
        if status(&entry) == "changed" {
            return Ok(None);
        }
        Ok(entry.stamp)
    }

    pub fn empty_install(&self, root: &Path) -> Result<bool> {
        Ok(self
            .load_entry(utf8_path(root)?)?
            .is_some_and(|e| status(&e) == "ready (empty)"))
    }

    /// A warm launch should not issue a durable commit on each invocation.
    /// Coalescing is conservative: inactive cleanup grants the same grace.
    pub fn current(&self, root: &Path, stamp: &str) -> Result<bool> {
        let Some(entry) = self.load_entry(utf8_path(root)?)? else {
            return Ok(false);
        };
        if entry.stamp.as_deref() != Some(stamp)
            || !matches!(status(&entry), "active" | "ready (pnp)" | "ready (empty)")
        {
            return Ok(false);
        }
        let now = now_unix();
        if entry.last_used > now - ACTIVITY_WINDOW {
            return Ok(true);
        }
        self.conn.execute(
            "UPDATE projects SET last_used = ?2 WHERE root = ?1 AND last_used <= ?3",
            params![utf8_path(root)?, now, now - ACTIVITY_WINDOW],
        )?;
        Ok(true)
    }

    pub fn invalidate(&self, root: &Path) -> Result<()> {
        let Ok(canonical) = crate::platform::canonicalize(root) else {
            return Ok(());
        };
        let key = utf8_path(&canonical)?;
        self.conn
            .execute(
                "UPDATE projects SET stamp = NULL WHERE root = ?1",
                params![key],
            )
            .context("invalidating project stamp")?;
        Ok(())
    }

    pub fn keep_runtime(&self, path: &Path) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO kept_runtimes VALUES (?1)",
            [utf8_path(path)?],
        )?;
        Ok(())
    }

    pub fn kept_runtimes(&self) -> Result<HashSet<PathBuf>> {
        let mut stmt = self.conn.prepare("SELECT path FROM kept_runtimes")?;
        let paths = stmt.query_map([], |r| r.get::<_, String>(0).map(PathBuf::from))?;
        Ok(paths.collect::<rusqlite::Result<_>>()?)
    }

    pub fn discover(&self, base: &Path, depth: usize) -> Result<BTreeSet<PathBuf>> {
        let roots = crate::discovery::scan(base, &self.home, depth)?;
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut insert = tx.prepare("INSERT OR IGNORE INTO discovered VALUES (?1)")?;
            for root in &roots {
                insert.execute([utf8_path(root)?])?;
            }
        }
        tx.commit()?;
        Ok(roots)
    }

    pub fn inventory_roots(&self) -> Result<Vec<PathBuf>> {
        let mut stmt = self
            .conn
            .prepare("SELECT root FROM projects UNION SELECT root FROM discovered ORDER BY root")?;
        let paths = stmt.query_map([], |r| r.get::<_, String>(0).map(PathBuf::from))?;
        Ok(paths.collect::<rusqlite::Result<_>>()?)
    }

    pub fn snapshot(home: &Path) -> Result<Vec<Item>> {
        if !home.join(DB_NAME).try_exists()? {
            return Ok(Vec::new());
        }
        Self::open(home)?.cached_inventory()
    }

    pub fn cached_inventory(&self) -> Result<Vec<Item>> {
        let now = now_unix();
        let mut query = self.conn.prepare(
            "SELECT roots.root,p.node,p.manager,p.last_used
             FROM (SELECT root FROM projects UNION SELECT root FROM discovered) AS roots
             LEFT JOIN projects p ON p.root=roots.root ORDER BY roots.root",
        )?;
        let rows = query.query_map([], |row| {
            let last: Option<i64> = row.get(3)?;
            Ok(Item {
                root: PathBuf::from(row.get::<_, String>(0)?),
                node: String::new(),
                manager: String::new(),
                installed_node: row.get(1)?,
                installed_manager: row.get(2)?,
                last_used: last
                    .map(|time| age(time, now))
                    .unwrap_or_else(|| "never".into()),
                last_used_unix: last,
                detail: String::new(),
                status: "cached".into(),
                checkout: None,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn inventory(&self) -> Result<Vec<Item>> {
        self.live_inventory(self.inventory_roots()?, None)
    }

    pub fn live_inventory(
        &self,
        roots: impl IntoIterator<Item = PathBuf>,
        common: Option<&Path>,
    ) -> Result<Vec<Item>> {
        let now = now_unix();
        let roots = roots.into_iter();
        let mut items = Vec::with_capacity(roots.size_hint().0);
        let mut entries = Vec::with_capacity(items.capacity());
        let snapshot = self.conn.unchecked_transaction()?;
        let interrupted = self
            .conn
            .prepare("SELECT root FROM publications")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        for root in roots {
            let entry = self.load_entry(utf8_path(&root)?)?;
            items.push(Item {
                node: String::new(),
                manager: String::new(),
                installed_node: None,
                installed_manager: None,
                status: String::new(),
                last_used: entry
                    .as_ref()
                    .map(|e| age(e.last_used, now))
                    .unwrap_or_else(|| "never".into()),
                last_used_unix: entry.as_ref().map(|e| e.last_used),
                detail: String::new(),
                checkout: None,
                root,
            });
            entries.push(entry);
        }
        snapshot.commit()?;

        let inspect = |(item, entry): (&mut Item, Option<Entry>)| -> Result<()> {
            let pending = interrupted.contains(utf8_path(&item.root)?);
            refresh(item, entry, common, pending);
            Ok(())
        };
        let mut rows = items.iter_mut().zip(entries);
        if rows.len() >= 32 {
            crate::parallel::for_each(rows, 4, inspect)?;
        } else {
            rows.try_for_each(inspect)?;
        }
        if let Some(common) = common {
            items.retain(|item| item.checkout.as_ref().is_some_and(|c| c.common == common));
        }
        Ok(items)
    }

    pub fn list(entries: &[Item], json: bool) -> Result<()> {
        if json {
            return crate::json(entries);
        }
        if entries.is_empty() {
            println!("no projects recorded");
            return Ok(());
        }
        let safe = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
        let rows: Vec<[String; 6]> = entries
            .iter()
            .map(|e| {
                [
                    safe(&e.root.to_string_lossy()),
                    safe(e.installed_node.as_deref().unwrap_or(&e.node)),
                    safe(e.installed_manager.as_deref().unwrap_or(&e.manager)),
                    e.last_used.clone(),
                    e.checkout
                        .as_ref()
                        .map(|c| safe(c.branch.as_deref().unwrap_or("detached")))
                        .unwrap_or_default(),
                    e.status.clone(),
                ]
            })
            .collect();
        let headers = ["ROOT", "NODE", "MANAGER", "LAST USED", "BRANCH", "STATUS"];
        let mut widths = headers.map(str::len);
        for row in &rows {
            for (i, field) in row.iter().enumerate() {
                widths[i] = widths[i].max(field.chars().count());
            }
        }
        println!("{}", table_row(&headers.map(String::from), &widths));
        println!(
            "{}",
            widths
                .iter()
                .map(|w| "-".repeat(*w))
                .collect::<Vec<_>>()
                .join("  ")
        );
        for row in &rows {
            println!("{}", table_row(row, &widths));
        }
        Ok(())
    }

    pub fn storage(&self) -> Result<()> {
        let mut seen = HashSet::new();
        let mut report: Vec<(String, u64)> = Vec::new();
        let mut errors = 0usize;
        for (label, path) in [
            ("home/runtimes", self.home.join("runtimes")),
            ("home/managers", self.home.join("managers")),
            ("home/tools", self.home.join("tools")),
            ("home/cache", self.home.join("cache")),
            ("home/store", self.home.join("store")),
        ] {
            let (bytes, errs) = dir_alloc(&path, &mut seen);
            errors += errs;
            report.push((label.to_string(), bytes));
        }
        for root in self.inventory_roots()? {
            let nm = root.join("node_modules");
            let (bytes, errs) = dir_alloc(&nm, &mut seen);
            errors += errs;
            report.push((format!("node_modules {}", root.display()), bytes));
        }
        let total: u64 = report.iter().map(|(_, b)| *b).sum();
        for (label, bytes) in &report {
            println!("{:<40} {:>12}", label, human_bytes(*bytes));
        }
        println!("{:<40} {:>12}", "total", human_bytes(total));
        if errors > 0 {
            eprintln!("warning: {errors} entries could not be inspected and were skipped");
        }
        Ok(())
    }

    pub fn sleep(&self, root: &Path, apply: bool) -> Result<()> {
        let root = crate::platform::canonicalize(root)
            .with_context(|| format!("resolving project root {}", root.display()))?;
        let key = utf8_path(&root)?;
        let _lock = crate::project_lock(&self.home, &root)?;
        self.sleep_locked(key, None, apply)
    }

    pub fn clean(&self, unused: bool, inactive_days: Option<u64>, apply: bool) -> Result<()> {
        if unused {
            let mut forgotten = 0usize;
            for path in self.inventory_roots()? {
                let path = path.as_path();
                if !missing(path) {
                    continue;
                }
                if apply {
                    let key = utf8_path(path)?;
                    let tx = self.conn.unchecked_transaction()?;
                    tx.execute("DELETE FROM projects WHERE root = ?1", [key])?;
                    tx.execute("DELETE FROM discovered WHERE root = ?1", [key])?;
                    tx.commit()?;
                    println!("forgot missing project {}", path.display());
                } else {
                    println!("would forget missing project {}", path.display());
                }
                forgotten += 1;
            }
            println!("{forgotten} missing project(s)");
        }

        if let Some(days) = inactive_days {
            let cutoff = inactive_cutoff(days);
            let mut slept = 0usize;
            for entry in self.load_all()? {
                if !entry.synced || entry.stamp.is_none() || entry.nm_identity.is_none() {
                    continue;
                }
                if entry.last_used > cutoff || missing(Path::new(&entry.root)) {
                    continue;
                }
                let root = PathBuf::from(&entry.root);
                let lock = match crate::project_lock(&self.home, &root) {
                    Ok(lock) => lock,
                    Err(err) => {
                        eprintln!("skipped {}: {err:#}", entry.root);
                        continue;
                    }
                };
                // Re-check age and every eligibility rule under the lock.
                let outcome = self.sleep_locked(&entry.root, Some(days), apply);
                drop(lock);
                match outcome {
                    Ok(()) => slept += 1,
                    Err(err) => eprintln!("skipped {}: {err:#}", entry.root),
                }
            }
            println!("{slept} inactive install(s) handled");
        }
        Ok(())
    }

    pub fn roots(&self) -> Result<Vec<PathBuf>> {
        Ok(self
            .load_all()?
            .into_iter()
            .map(|e| PathBuf::from(e.root))
            .collect())
    }

    fn sleep_locked(&self, root: &str, min_inactive_days: Option<u64>, apply: bool) -> Result<()> {
        let path = Path::new(root);
        self.require_idle(path)?;
        let entry = self
            .load_entry(root)?
            .with_context(|| format!("{} is not recorded", path.display()))?;
        if !entry.synced || entry.stamp.is_none() {
            bail!("{} is not in a synced state", path.display());
        }
        if let Some(days) = min_inactive_days {
            let cutoff = inactive_cutoff(days);
            if entry.last_used > cutoff {
                bail!("{} was used since it was selected", path.display());
            }
        }
        let root_meta = real_dir_metadata(path)
            .with_context(|| format!("{} is not a real directory", path.display()))?;
        if identity(path, &root_meta) != Some(entry.root_identity) {
            bail!("{} changed since it was recorded", path.display());
        }
        if pnp_marker(path) {
            bail!(
                "{} uses Yarn PnP and has no install tree to sleep",
                path.display()
            );
        }
        let nm = path.join("node_modules");
        let nm_meta = real_dir_metadata(&nm)
            .with_context(|| format!("{} is not a real directory", nm.display()))?;
        if entry.nm_identity != identity(&nm, &nm_meta) || !marked(path) {
            bail!("{} changed since it was recorded", nm.display());
        }
        if !has_lockfile(path) {
            bail!("{} has no reconstructible lockfile", path.display());
        }
        let allocation = dir_alloc(&nm, &mut HashSet::new()).0;
        if !apply {
            println!(
                "would sleep {} (node_modules tree allocation {})",
                path.display(),
                human_bytes(allocation)
            );
            return Ok(());
        }
        fs::remove_dir_all(&nm).with_context(|| format!("removing {}", nm.display()))?;
        self.conn
            .execute(
                "UPDATE projects
                 SET stamp = NULL, synced = 0, nm_dev = NULL, nm_ino = NULL
                 WHERE root = ?1",
                params![entry.root],
            )
            .context("updating registry after sleep")?;
        println!(
            "slept {} (removed node_modules, tree allocation {})",
            path.display(),
            human_bytes(allocation)
        );
        Ok(())
    }

    fn load_entry(&self, root: &str) -> Result<Option<Entry>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT root, node, manager, stamp, last_used, synced,
                        root_dev, root_ino, nm_dev, nm_ino
                 FROM projects WHERE root = ?1",
            )?
            .query_row(params![root], entry_from_row)
            .optional()?)
    }

    fn load_all(&self) -> Result<Vec<Entry>> {
        let mut stmt = self.conn.prepare(
            "SELECT root, node, manager, stamp, last_used, synced,
                    root_dev, root_ino, nm_dev, nm_ino
             FROM projects ORDER BY root",
        )?;
        let rows = stmt.query_map([], entry_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    let nm_dev: Option<i64> = row.get(8)?;
    let nm_ino: Option<i64> = row.get(9)?;
    Ok(Entry {
        root: row.get(0)?,
        node: row.get(1)?,
        manager: row.get(2)?,
        stamp: row.get(3)?,
        last_used: row.get(4)?,
        synced: row.get::<_, i64>(5)? != 0,
        root_identity: (row.get::<_, i64>(6)? as u64, row.get::<_, i64>(7)? as u64),
        nm_identity: match (nm_dev, nm_ino) {
            (Some(dev), Some(ino)) => Some((dev as u64, ino as u64)),
            _ => None,
        },
    })
}

#[cfg(windows)]
fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use file_id::FileId;
    Ok(match file_id::get_file_id(path)? {
        FileId::LowRes {
            volume_serial_number,
            file_index,
        } => (u64::from(volume_serial_number), file_index),
        FileId::HighRes {
            volume_serial_number,
            file_id,
        } => (volume_serial_number, fold_u128(file_id)),
        FileId::Inode {
            device_id,
            inode_number,
        } => (device_id, inode_number),
    })
}

/// A `FileId` may be 128 bits; the journal stores numbers, so fold it.
#[cfg(windows)]
fn fold_u128(value: u128) -> u64 {
    let low = value as u64;
    let high = (value >> 64) as u64;
    low ^ high.rotate_left(17)
}

pub(crate) fn identity(path: &Path, meta: &Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        file_identity(path).ok()
    }
}

/// Disk space charged to a file. Windows has no block count, so the apparent
/// length is the closest available measure.
fn allocated(meta: &Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    }
    #[cfg(windows)]
    {
        meta.len()
    }
}

fn real_dir_metadata(path: &Path) -> Option<Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    crate::platform::directory(&meta).then_some(meta)
}

/// Serialise first-use schema creation. Unix locks the home directory itself;
/// Windows cannot open a directory for locking, so it locks a sibling file.
fn init_lock(home: &Path) -> Result<fs::File> {
    #[cfg(unix)]
    {
        Ok(fs::File::open(home)?)
    }
    #[cfg(windows)]
    {
        Ok(fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(home.join(".registry-init"))?)
    }
}

fn has_lockfile(root: &Path) -> bool {
    crate::project::LOCKS
        .iter()
        .any(|(name, _)| fs::symlink_metadata(root.join(name)).is_ok_and(|m| m.is_file()))
}

fn marked(root: &Path) -> bool {
    fs::symlink_metadata(root.join("node_modules/.jsloom-installed"))
        .is_ok_and(|m| m.is_file() && m.len() == 0)
}

fn pnp_marker(root: &Path) -> bool {
    fs::symlink_metadata(root.join(PNP_MARKER)).is_ok_and(|m| m.is_file())
}

fn utf8_path(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("project path is not valid UTF-8: {}", path.display()))
}

fn missing(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == ErrorKind::NotFound)
}

const ACTIVITY_WINDOW: i64 = 300;

fn inactive_cutoff(days: u64) -> i64 {
    if days == 0 {
        return now_unix();
    }
    now_unix()
        .saturating_sub((days as i64).saturating_mul(86_400))
        .saturating_sub(ACTIVITY_WINDOW)
}

fn status(entry: &Entry) -> &'static str {
    let root = Path::new(&entry.root);
    let root_meta = match real_dir_metadata(root) {
        Some(meta) => meta,
        None if missing(root) => return "missing",
        None => return "changed",
    };
    if identity(root, &root_meta) != Some(entry.root_identity) {
        return "changed";
    }
    let nm = root.join("node_modules");
    match real_dir_metadata(&nm) {
        Some(meta)
            if entry.nm_identity.is_some()
                && entry.nm_identity == identity(&nm, &meta)
                && marked(root) =>
        {
            if entry.stamp.is_some() {
                "active"
            } else {
                "incomplete"
            }
        }
        None if pnp_marker(root) && entry.nm_identity.is_none() => "ready (pnp)",
        None if missing(&nm) && !entry.synced && entry.stamp.is_some() => "ready (empty)",
        None if missing(&nm) => "sleeping",
        _ => "changed",
    }
}

pub fn tree_size(path: &Path) -> String {
    let (bytes, errors) = dir_alloc(path, &mut HashSet::new());
    let size = human_bytes(bytes);
    if errors == 0 {
        size
    } else {
        format!("{size} (partial)")
    }
}

/// `(dev, ino)` pairs are inserted into `seen`, so hardlinked files are only
/// counted once globally.
fn dir_alloc(path: &Path, seen: &mut HashSet<(u64, u64)>) -> (u64, usize) {
    if real_dir_metadata(path).is_none() {
        return (0, 0);
    }
    let mut bytes = 0u64;
    let mut errors = 0usize;
    for entry in WalkDir::new(path).follow_links(false) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let meta = match entry.path().symlink_metadata() {
            Ok(meta) => meta,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        if !meta.file_type().is_file() {
            continue;
        }
        if let Some(id) = identity(entry.path(), &meta)
            && !seen.insert(id)
        {
            continue;
        }
        bytes = bytes.saturating_add(allocated(&meta));
    }
    (bytes, errors)
}

fn table_row(fields: &[String], widths: &[usize]) -> String {
    fields
        .iter()
        .enumerate()
        .map(|(i, f)| format!("{:<width$}", f, width = widths[i]))
        .collect::<Vec<_>>()
        .join("  ")
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn age(then: i64, now: i64) -> String {
    let secs = now.saturating_sub(then).max(0);
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86_399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

/// Civil UTC date `YYYY-MM-DD` from a Unix timestamp.
fn civil_date(unix: i64) -> String {
    let z = unix.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates_are_utc() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(951_782_400), "2000-02-29");
        assert_eq!(civil_date(1_700_000_000), "2023-11-14");
    }

    #[test]
    fn ages_are_human() {
        assert_eq!(age(100, 100), "just now");
        assert_eq!(age(100, 100 + 120), "2m ago");
        assert_eq!(age(100, 100 + 7_200), "2h ago");
        assert_eq!(age(100, 100 + 3 * 86_400), "3d ago");
    }

    #[test]
    fn bytes_are_human() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024), "3.0 MiB");
    }

    #[test]
    fn record_stamp_and_roots_use_canonical_paths() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::create_dir(project.path().join("node_modules")).unwrap();
        fs::write(project.path().join("package-lock.json"), "{}").unwrap();

        let registry = Registry::open(home.path()).unwrap();
        registry
            .record(project.path(), "20.11.0", "pnpm@9.1.0", "stamp-1")
            .unwrap();
        assert_eq!(
            registry.stamp(project.path()).unwrap().as_deref(),
            Some("stamp-1")
        );

        let canonical = crate::platform::canonicalize(project.path()).unwrap();
        assert_eq!(registry.roots().unwrap(), vec![canonical.clone()]);
        assert_eq!(
            registry
                .load_entry(&canonical.to_string_lossy())
                .unwrap()
                .unwrap()
                .node,
            "20.11.0"
        );

        registry
            .record(project.path(), "22.3.0", "pnpm@9.2.0", "stamp-2")
            .unwrap();
        assert_eq!(
            registry.stamp(&canonical).unwrap().as_deref(),
            Some("stamp-2")
        );
        assert_eq!(registry.roots().unwrap().len(), 1);
        assert_eq!(registry.stamp(&home.path().join("absent")).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn allocation_dedupes_hardlinks_and_skips_symlinks() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, vec![7u8; 64 * 1024]).unwrap();
        fs::hard_link(&file, dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(&file, dir.path().join("symlink")).unwrap();

        let expected = fs::metadata(&file).unwrap().blocks() * 512;
        let mut seen = HashSet::new();
        assert_eq!(dir_alloc(dir.path(), &mut seen), (expected, 0));
        // A second pass over the same inode adds nothing.
        assert_eq!(dir_alloc(dir.path(), &mut seen).0, 0);
    }
    #[cfg(unix)]
    #[test]
    fn real_dir_metadata_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(real_dir_metadata(&real).is_some());
        assert!(real_dir_metadata(&link).is_none());
    }

    #[test]
    fn sleep_requires_sync_identity_and_lockfile() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let nm = project.path().join("node_modules");
        fs::create_dir(&nm).unwrap();
        let registry = Registry::open(home.path()).unwrap();
        let root = utf8_path(&crate::platform::canonicalize(project.path()).unwrap())
            .unwrap()
            .to_owned();

        registry
            .record(project.path(), "20.11.0", "pnpm@9.1.0", "stamp-1")
            .unwrap();
        // No lockfile: nothing is reconstructible.
        assert!(registry.sleep_locked(&root, None, true).is_err());
        assert!(nm.is_dir());

        fs::write(project.path().join("package-lock.json"), "{}").unwrap();
        // Preview by default, and the inactive age is rechecked.
        registry.sleep_locked(&root, None, false).unwrap();
        assert!(nm.is_dir());
        assert!(registry.sleep_locked(&root, Some(30), true).is_err());
        assert!(nm.is_dir());

        // Replacing node_modules changes its directory identity.
        fs::remove_dir_all(&nm).unwrap();
        fs::create_dir(&nm).unwrap();
        assert!(registry.sleep_locked(&root, None, true).is_err());
        assert!(nm.is_dir());

        // Re-record, then apply for real. The stamp is cleared.
        registry
            .record(project.path(), "20.11.0", "pnpm@9.1.0", "stamp-2")
            .unwrap();
        registry.sleep_locked(&root, None, true).unwrap();
        assert!(!nm.exists());
        assert_eq!(registry.stamp(project.path()).unwrap(), None);
        assert!(registry.sleep_locked(&root, None, true).is_err());
    }

    #[test]
    fn pnp_projects_are_ready_but_never_slept() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join(".pnp.cjs"), "").unwrap();
        fs::write(project.path().join("yarn.lock"), "").unwrap();
        let registry = Registry::open(home.path()).unwrap();
        registry
            .record(project.path(), "20.11.0", "yarn@4.0.0", "stamp-pnp")
            .unwrap();

        let roots = registry.roots().unwrap();
        let entry = registry
            .load_entry(utf8_path(&roots[0]).unwrap())
            .unwrap()
            .unwrap();
        assert!(entry.synced);
        assert!(entry.stamp.is_some());
        assert_eq!(status(&entry), "ready (pnp)");
        assert!(
            registry
                .sleep_locked(utf8_path(&roots[0]).unwrap(), None, true)
                .is_err()
        );
    }

    #[test]
    fn invalidate_clears_stamp_only_for_known_root() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::create_dir(project.path().join("node_modules")).unwrap();
        let registry = Registry::open(home.path()).unwrap();
        registry
            .record(project.path(), "20.11.0", "npm@10.0.0", "stamp")
            .unwrap();

        registry.invalidate(other.path()).unwrap();
        assert_eq!(
            registry.stamp(project.path()).unwrap().as_deref(),
            Some("stamp")
        );

        registry.invalidate(project.path()).unwrap();
        assert_eq!(registry.stamp(project.path()).unwrap(), None);
        // The row itself survives; only the stamp is cleared.
        assert_eq!(registry.roots().unwrap().len(), 1);
    }

    #[test]
    fn clean_unused_forgets_missing_roots_only() {
        let home = tempfile::tempdir().unwrap();
        let alive = tempfile::tempdir().unwrap();
        let gone = tempfile::tempdir().unwrap();
        let registry = Registry::open(home.path()).unwrap();
        registry
            .record(alive.path(), "20.11.0", "npm@10.0.0", "s1")
            .unwrap();
        registry
            .record(gone.path(), "20.11.0", "npm@10.0.0", "s2")
            .unwrap();
        fs::remove_dir_all(gone.path()).unwrap();
        drop(gone);

        registry.clean(true, None, false).unwrap();
        assert_eq!(registry.roots().unwrap().len(), 2);

        registry.clean(true, None, true).unwrap();
        assert_eq!(
            registry.roots().unwrap(),
            vec![crate::platform::canonicalize(alive.path()).unwrap()]
        );
    }
}
