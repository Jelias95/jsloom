use crate::{exit, json, native, project::Project, project_lock, registry::Registry};
use anyhow::{Context, Result, bail, ensure};
use std::{path::Path, process::ExitCode};

pub fn inspect(db: &Registry, project: &Project, machine: bool) -> Result<bool> {
    let inspection = db.inspect(project)?;
    let state = inspection.status;
    let runtime = project.runtime();
    let installed = inspection.installed.as_ref();
    let selected = inspection.selected.as_ref();
    if machine {
        json(&serde_json::json!({
            "root": project.root, "package": project.package,
            "scripts": project.script_names().collect::<Vec<_>>(),
            "node": project.node, "manager": project.manager, "runtime": runtime,
            "status": state,
            "detail": inspection.detail.as_str(),
            "selected_node": selected,
            "selected_manager": inspection.selected_tool,
            "installed_node": installed.map(|(node, _)| node),
            "installed_manager": installed.map(|(_, pm)| pm),
            "checkout": crate::discovery::checkout(&project.root)
        }))?;
    } else {
        println!("{}  [{}]", project.root.display(), state);
        if !inspection.detail.is_empty() {
            println!("  {}", inspection.detail);
        }
        if project.package != project.root {
            println!("  package: {}", project.package.display());
        }
        if runtime == "node" {
            println!("  selected: node {}  {}", project.node, project.manager);
        } else {
            println!("  selected: {} (no Node pin)", project.manager);
        }
        if let Some(node) = selected {
            println!(
                "  node now: {} ({}, {})",
                node.version,
                node.source,
                node.path.display()
            );
        }
        let selected_tool = inspection.selected_tool.as_ref();
        if let Some(tool) = selected_tool {
            println!(
                "  runtime now: {} ({}, {})",
                tool.id,
                tool.source,
                tool.path.display()
            );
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
        match state {
            "interrupted" => println!("  next: jsl sync to recover the interrupted install"),
            state if state != "ready" && !scripts.is_empty() => println!(
                "  next: jsl run --dry-run <script> to preview automatic setup before running code"
            ),
            _ if !scripts.is_empty() => println!("  next: jsl run <script>"),
            "ready" => (),
            _ => println!("  next: jsl sync to install dependencies"),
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
    let env = crate::backend::Environment::select(home, project, true)?;
    let manager = env.manager().context("missing project manager")?;
    if manager.name == "yarn" && !manager.id.starts_with("yarn@1.") {
        bail!("modern Yarn has no native outdated command");
    }
    Ok(exit(
        manager
            .cmd(home, env.node(), &project.package)?
            .arg("outdated")
            .status()?,
    ))
}
