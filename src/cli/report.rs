use crate::{
    exit, json, manager::Manager, native, node, project::Project, project_lock, registry::Registry,
};
use anyhow::{Result, bail, ensure};
use std::{path::Path, process::ExitCode};

pub fn inspect(db: &Registry, project: &Project, machine: bool) -> Result<bool> {
    let inspection = db.inspect(project)?;
    let state = inspection.status;
    let installed = inspection.installed.as_ref();
    if machine {
        json(&serde_json::json!({
            "root": project.root, "package": project.package,
            "scripts": project.script_names().collect::<Vec<_>>(),
            "node": project.node, "manager": project.manager, "status": state,
            "installed_node": installed.map(|(node, _)| node),
            "installed_manager": installed.map(|(_, pm)| pm),
            "checkout": crate::discovery::checkout(&project.root)
        }))?;
    } else {
        println!("{}  [{}]", project.root.display(), state);
        if project.package != project.root {
            println!("  package: {}", project.package.display());
        }
        if project.manager.starts_with("bun@") && !project.node_declared {
            println!("  selected: {} (no Node pin)", project.manager);
        } else {
            println!("  selected: node {}  {}", project.node, project.manager);
        }
        if let Some((node, pm)) = installed {
            if node == "none" {
                println!("  last sync: {pm} (no Node requested)");
            } else {
                println!("  last sync: node@{node} {pm}");
            }
        }
        let scripts = project.script_summary();
        if !scripts.is_empty() {
            println!("  scripts: {scripts}");
        }
        if state == "interrupted" {
            println!("  next: jsl sync to recover the interrupted install");
        } else if state != "ready" && scripts.is_empty() {
            println!("  next: jsl sync to install dependencies");
        } else if !scripts.is_empty() {
            println!("  next: jsl run <script>");
        }
    }
    Ok(state == "ready")
}

pub fn doctor_all(db: &Registry, machine: bool) -> Result<ExitCode> {
    let items = db.live_inventory(db.roots()?, None)?;
    Registry::list(&items, machine)?;
    Ok(if items.iter().all(crate::registry::Item::ready) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub fn updates(
    home: &Path,
    db: &Registry,
    cwd: &Path,
    preferred: Option<&str>,
    all: bool,
) -> Result<ExitCode> {
    if !all {
        let project = Project::find(cwd, preferred)?;
        println!("{}", project.root.display());
        return Ok(if outdated(home, &project)? == ExitCode::SUCCESS {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    let mut result = ExitCode::SUCCESS;
    for root in db.roots()? {
        let outcome = Project::find(&root, preferred).and_then(|project| {
            ensure!(project.root == root, "registered root is missing or moved");
            println!("{}", root.display());
            outdated(home, &project)
        });
        match outcome {
            Ok(code) if code == ExitCode::SUCCESS => (),
            Ok(_) => result = ExitCode::FAILURE,
            Err(err) => {
                eprintln!("{}: {err:#}", root.display());
                result = ExitCode::FAILURE;
            }
        }
    }
    Ok(result)
}

fn outdated(home: &Path, project: &Project) -> Result<ExitCode> {
    let _lock = project_lock(home, &project.root)?;
    if project.manager == native::NAME {
        return native::outdated(&project.root);
    }
    let node = node::ensure(home, &project.node)?;
    let manager = Manager::ensure(home, &node, &project.manager)?;
    if manager.name == "yarn" && !manager.id.starts_with("yarn@1.") {
        bail!("modern Yarn has no native outdated command");
    }
    Ok(exit(
        manager
            .cmd(home, &node, &project.package)?
            .arg("outdated")
            .status()?,
    ))
}
