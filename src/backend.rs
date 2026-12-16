use crate::{
    cli::Action,
    manager::Manager,
    native,
    node::{self, Node},
    project::Project,
    registry::Registry,
    session::{ProjectGuard, handoff},
};
use anyhow::{Result, ensure};
use std::{
    fs::File,
    path::Path,
    process::{Command, ExitCode},
};

enum Backend {
    Native,
    Compatibility(Manager),
}

impl Backend {
    fn select(home: &Path, project: &Project, allow_install: bool) -> Result<(Node, Self)> {
        let native = project.manager == native::NAME;
        ensure!(
            native == project.root.join(native::LOCK).try_exists()?,
            "backend changed during preparation; retry"
        );
        if let Some(bun) = Manager::installed_bun(home, &project.manager) {
            let runtime = if project.node_declared {
                node::for_project(home, &project.node, allow_install)?
            } else {
                Node {
                    bin: bun.bin.clone(),
                    version: "none".into(),
                }
            };
            return Ok((runtime, Self::Compatibility(bun)));
        }
        let node = node::for_project(home, &project.node, allow_install)?;
        if native {
            Ok((node, Self::Native))
        } else {
            let pm = Manager::for_project(home, &node, &project.manager, allow_install)?;
            Ok((node, Self::Compatibility(pm)))
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Native => "jsloom@1",
            Self::Compatibility(pm) => &pm.id,
        }
    }

    fn launch(
        &self,
        home: &Path,
        node: &Node,
        project: &Project,
        action: &Action,
    ) -> Result<Command> {
        match action {
            Action::Run {
                script: Some(script),
                args,
                direct,
                ..
            }
            | Action::Isolate {
                script,
                args,
                direct,
                ..
            } => match self {
                Self::Compatibility(pm) if !direct => {
                    pm.run(home, node, &project.package, script, args)
                }
                Self::Compatibility(pm) => {
                    crate::script::run(home, node, project, Some(pm), script, args)
                }
                Self::Native => crate::script::run(home, node, project, None, script, args),
            },
            Action::Exec { binary, args, .. } => {
                let pm = match self {
                    Self::Compatibility(pm) => Some(pm),
                    Self::Native => None,
                };
                Manager::local(pm, home, node, project, binary, args)
            }
            _ => unreachable!(),
        }
    }
}

pub fn isolated(home: &Path, project: &Project, action: &Action) -> Result<Command> {
    let Action::Isolate {
        offline, script, ..
    } = action
    else {
        unreachable!()
    };
    project.script(script)?;
    let (node, backend) = Backend::select(home, project, !offline)?;
    native::prepare::Preparation {
        home,
        project,
        runtime: &node.version,
        manager: backend.id(),
        offline: *offline,
        hardlink: false,
    }
    .snapshot()?;
    backend.launch(home, &node, project, action)
}

pub fn execute(
    home: &Path,
    db: Registry,
    project: &Project,
    action: &Action,
    usage: &File,
) -> Result<ExitCode> {
    if let Action::Run {
        script: Some(script),
        ..
    } = action
    {
        project.script(script)?;
    }
    let root = &project.root;
    let launch = matches!(action, Action::Run { .. } | Action::Exec { .. });
    let preparing = matches!(
        action,
        Action::Prepare { .. }
            | Action::Run { prepare: true, .. }
            | Action::Exec { prepare: true, .. }
    );
    let guard = ProjectGuard::acquire(home, root, launch || preparing)?;
    if let Action::Prepare {
        dry_run: true,
        json,
        ..
    } = action
    {
        return native::prepare::preview(project, &db, *json);
    }
    if preparing || matches!(action, Action::Sync { .. }) {
        if let Some(journal) = db.pending(root)? {
            guard.exclusive(root)?;
            native::recover(root, &db, &journal)?;
            eprintln!(
                "jsl: restored interrupted native install in {}",
                root.display()
            );
        }
    } else {
        db.require_idle(root)?;
    }
    ensure!(
        action.builds().is_empty() || project.manager == native::NAME,
        "--allow-build requires native mode"
    );
    if let Action::Sync {
        locked,
        offline,
        hardlink,
        ..
    } = action
    {
        ensure!(
            project.manager == native::NAME || !(*locked || *offline || *hardlink),
            "sync flags require jsloom.lock; use jsl migrate --dry-run first"
        );
    }
    let allow_install = !matches!(
        action,
        Action::Run { no_sync: true, .. }
            | Action::Exec { no_sync: true, .. }
            | Action::Sync { offline: true, .. }
            | Action::Prepare { offline: true, .. }
    );
    let (node, backend) = Backend::select(home, project, allow_install)?;
    if preparing {
        let offline = matches!(action, Action::Prepare { offline: true, .. });
        let hardlink = matches!(action, Action::Prepare { hardlink: true, .. });
        let (receipt, state) = native::prepare::Preparation {
            home,
            project,
            runtime: &node.version,
            manager: backend.id(),
            offline,
            hardlink,
        }
        .checkout(&db, &guard)?;
        if let Action::Prepare { json, .. } = action {
            receipt.report(root, state, *json)?;
            return Ok(ExitCode::SUCCESS);
        }
    } else if !launch || !db.current(root, &project.stamp(&node.version, backend.id())?)? {
        ensure!(
            allow_install || matches!(action, Action::Sync { .. }),
            "dependencies not current in {}; run jsl sync",
            root.display()
        );
        guard.exclusive(root)?;
        let record = || {
            let updated;
            let project = if project.manager == native::NAME
                && matches!(action, Action::Add { .. } | Action::Remove { .. })
            {
                updated = Project::find(&project.package, None)?;
                &updated
            } else {
                project
            };
            db.record(
                root,
                &node.version,
                backend.id(),
                &project.stamp(&node.version, backend.id())?,
            )
        };
        match &backend {
            Backend::Native => native::sync(home, &node, project, action, &db, record)?,
            Backend::Compatibility(manager) => {
                let previous = db.stamp(root)?;
                db.invalidate(root)?;
                if matches!(action, Action::Add { .. } | Action::Remove { .. }) {
                    manager.edit(home, &node, project, action)?;
                } else {
                    let rebuild = previous
                        .as_deref()
                        .and_then(|s| s.split_once(':'))
                        .is_some_and(|(old, _)| old != node.version);
                    manager.install(home, &node, project, rebuild)?;
                }
                record()?;
            }
        }
    }
    if !launch {
        return Ok(ExitCode::SUCCESS);
    }
    let command = backend.launch(home, &node, project, action)?;
    drop(db);
    let active = guard.running()?;
    handoff(command, &[usage, &active])
}
