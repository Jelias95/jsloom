use super::{
    DB_NAME, Entry, Item, Registry, SelectedNode, SelectedRuntime, Selection, Selections, age,
    civil_date, missing, now_unix, standalone_spec, status, utf8_path,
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
    pub detail: String,
    pub selected: Option<SelectedNode>,
    pub selected_tool: Option<SelectedRuntime>,
}

pub(super) fn ready(state: &str) -> bool {
    matches!(state, "active" | "ready (pnp)" | "ready (empty)")
}

impl Item {
    pub fn ready(&self) -> bool {
        ready(&self.status)
    }
}

fn availability(
    project: &Project,
    entry: &Entry,
    selected: &Selection,
) -> Option<(&'static str, String)> {
    if project.runtime() == "node" {
        match &selected.node {
            Some(node) if node.version != entry.node => {
                return Some((
                    "runtime changed",
                    format!(
                        "Selected Node {}; last sync used {}",
                        node.version, entry.node
                    ),
                ));
            }
            None => {
                return Some((
                    "runtime missing",
                    format!("Node {} is not installed locally", project.node),
                ));
            }
            _ => {}
        }
    }
    if standalone_spec(&project.manager) {
        match &selected.tool {
            Some(tool) if tool.id != entry.manager => {
                return Some((
                    "runtime changed",
                    format!("Selected {}; last sync used {}", tool.id, entry.manager),
                ));
            }
            None => {
                return Some((
                    "runtime missing",
                    format!("No verified local {} installation", project.manager),
                ));
            }
            _ => {}
        }
    }
    None
}

fn project_state(
    project: &Project,
    entry: Option<&Entry>,
    interrupted: bool,
    selected: &Selection,
) -> Result<(&'static str, String)> {
    if interrupted {
        return Ok(("interrupted", String::new()));
    }
    let Some(entry) = entry else {
        return Ok((
            if crate::has_install(&project.root) {
                "unmanaged"
            } else {
                "discovered"
            },
            String::new(),
        ));
    };
    if project.root != Path::new(&entry.root) {
        return Ok(("changed", String::new()));
    }
    let state = status(entry);
    if ready(state) {
        let source = selected
            .node
            .as_ref()
            .map(|node| node.source)
            .or_else(|| selected.tool.as_ref().map(|tool| tool.source));
        let libc = crate::platform::runtime_libc(source == Some("managed"));
        if entry.stamp.as_deref() != Some(&project.stamp_for(&entry.node, &entry.manager, libc)?) {
            return Ok(("stale", String::new()));
        }
        if let Some((state, detail)) = availability(project, entry, selected) {
            return Ok((state, detail));
        }
    }
    Ok((state, String::new()))
}

fn refresh(
    item: &mut Item,
    entry: Option<Entry>,
    common: Option<&Path>,
    interrupted: bool,
    selections: &Selections<'_>,
) {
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
    } else if canonical.as_ref() != Some(path) || !crate::project::has_manifest(path) {
        item.status = "changed".into();
        item.detail = "Project root moved or manifest missing".into();
    } else {
        match Project::find(path, None).and_then(|project| {
            let selection = selections.for_project(&project)?;
            Ok((project, selection))
        }) {
            Ok((project, selection)) => {
                item.runtime = project.runtime();
                let (state, detail) =
                    project_state(&project, entry.as_ref(), interrupted, &selection)
                        .unwrap_or(("unreadable", String::new()));
                item.selected_node = selection.node;
                item.detail = match &entry {
                    _ if state == "interrupted" => {
                        "Run jsl sync to recover the interrupted install".into()
                    }
                    _ if !detail.is_empty() => detail,
                    Some(e) if e.node == "none" => {
                        format!("Last sync: {} ({})", e.manager, civil_date(e.last_used))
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
                item.status = match state {
                    "runtime changed" | "runtime missing" => "not synced",
                    state => state,
                }
                .into();
                item.manager = project.manager;
                item.node = project.node;
            }
            Err(err) => {
                item.status = "invalid".into();
                item.detail = format!("{err:#}");
            }
        }
    }
}

impl Registry {
    pub fn snapshot(home: &Path) -> Result<Vec<Item>> {
        if !home.join(DB_NAME).try_exists()? {
            return Ok(Vec::new());
        }
        Self::open(home)?.cached_inventory()
    }

    fn base_item(root: PathBuf, node: Option<&str>, manager: Option<&str>) -> Item {
        Item {
            runtime: match (node, manager) {
                (Some("none"), Some(spec)) if spec.starts_with("deno@") => "deno",
                (Some("none"), Some(spec)) if spec.starts_with("bun@") => "bun",
                (Some(_), _) => "node",
                _ => "",
            },
            root,
            node: String::new(),
            manager: String::new(),
            installed_node: node.map(str::to_owned),
            installed_manager: manager.map(str::to_owned),
            selected_node: None,
            status: String::new(),
            last_used: String::new(),
            last_used_unix: None,
            detail: String::new(),
            checkout: None,
        }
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
            let mut item = Self::base_item(
                PathBuf::from(row.get::<_, String>(0)?),
                row.get::<_, Option<String>>(1)?.as_deref(),
                row.get::<_, Option<String>>(2)?.as_deref(),
            );
            item.last_used = last
                .map(|time| age(time, now))
                .unwrap_or_else(|| "never".into());
            item.last_used_unix = last;
            item.status = "cached".into();
            Ok(item)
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
            let mut item = Self::base_item(
                root,
                entry.as_ref().map(|e| e.node.as_str()),
                entry.as_ref().map(|e| e.manager.as_str()),
            );
            item.last_used = entry
                .as_ref()
                .map(|e| age(e.last_used, now))
                .unwrap_or_else(|| "never".into());
            item.last_used_unix = entry.as_ref().map(|e| e.last_used);
            items.push(item);
            entries.push(entry);
        }
        snapshot.commit()?;

        let selections = Selections::new(&self.home);
        let inspect = |(item, entry): (&mut Item, Option<Entry>)| -> Result<()> {
            let pending = interrupted.contains(utf8_path(&item.root)?);
            refresh(item, entry, common, pending, &selections);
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
        let selected = Selection {
            node: if project.runtime() == "node" {
                super::selected_node(&self.home, &project.node)?
            } else {
                None
            },
            tool: standalone_spec(&project.manager)
                .then(|| super::selected_tool(&self.home, &project.manager))
                .flatten(),
        };
        let (state, detail) = project_state(
            project,
            entry.as_ref(),
            self.pending(&project.root)?.is_some(),
            &selected,
        )?;
        let installed = entry
            .filter(|e| e.stamp.is_some() && state != "changed")
            .map(|e| (e.node, e.manager));
        let status = match state {
            state if ready(state) => "ready",
            "interrupted" => "interrupted",
            "stale" | "runtime changed" => "inputs changed",
            "sleeping" if installed.is_some() => "missing dependencies",
            _ => "not synced",
        };
        Ok(Inspection {
            installed,
            status,
            detail,
            selected: selected.node,
            selected_tool: selected.tool,
        })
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
