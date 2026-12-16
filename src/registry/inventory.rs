use super::{
    DB_NAME, Entry, Item, Registry, age, civil_date, missing, now_unix, status, utf8_path,
};
use crate::project::Project;
use anyhow::Result;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

pub struct Inspection {
    pub installed: Option<(String, String)>,
    pub status: &'static str,
}

pub(super) fn ready(state: &str) -> bool {
    matches!(state, "active" | "ready (pnp)" | "ready (empty)")
}

impl Item {
    pub fn ready(&self) -> bool {
        ready(&self.status)
    }
}

fn project_state(
    project: &Project,
    entry: Option<&Entry>,
    interrupted: bool,
) -> Result<&'static str> {
    if interrupted {
        return Ok("interrupted");
    }
    let Some(entry) = entry else {
        return Ok(if crate::has_install(&project.root) {
            "unmanaged"
        } else {
            "discovered"
        });
    };
    if project.root != Path::new(&entry.root) {
        return Ok("changed");
    }
    let state = status(entry);
    if ready(state) && entry.stamp.as_deref() != Some(&project.stamp(&entry.node, &entry.manager)?)
    {
        return Ok("stale");
    }
    Ok(state)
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
        match Project::find(path, None) {
            Ok(project) => {
                let state =
                    project_state(&project, entry.as_ref(), interrupted).unwrap_or("unreadable");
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

    pub fn inspect(&self, project: &Project) -> Result<Inspection> {
        let entry = self.load_entry(utf8_path(&project.root)?)?;
        let state = project_state(
            project,
            entry.as_ref(),
            self.pending(&project.root)?.is_some(),
        )?;
        let installed = entry
            .filter(|e| e.stamp.is_some() && state != "changed")
            .map(|e| (e.node, e.manager));
        let status = match state {
            state if ready(state) => "ready",
            "interrupted" => "interrupted",
            "stale" => "inputs changed",
            "sleeping" if installed.is_some() => "missing dependencies",
            _ => "not synced",
        };
        Ok(Inspection { installed, status })
    }
}

fn table_row(fields: &[String], widths: &[usize]) -> String {
    fields
        .iter()
        .enumerate()
        .map(|(i, f)| format!("{:<width$}", f, width = widths[i]))
        .collect::<Vec<_>>()
        .join("  ")
}
