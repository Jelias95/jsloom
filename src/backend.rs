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
    fn select(home: &Path, node: &Node, project: &Project, allow_install: bool) -> Result<Self> {
        let native = project.manager == native::NAME;
        ensure!(
            native == project.root.join(native::LOCK).try_exists()?,
            "backend changed during preparation; retry"
        );
        if native {
            Ok(Self::Native)
        } else {
            Ok(Self::Compatibility(Manager::for_project(
                home,
                node,
                &project.manager,
                allow_install,
            )?))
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
                ..
            } => match self {
                Self::Native => native::run(home, node, project, script, args),
                Self::Compatibility(pm) => pm.run(home, node, &project.package, script, args),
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
    let guard = ProjectGuard::acquire(home, root, launch)?;
    if matches!(action, Action::Sync { .. }) {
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
    );
    let node = node::for_project(home, &project.node, allow_install)?;
    let backend = Backend::select(home, &node, project, allow_install)?;
    let warm = launch && db.current(root, &project.stamp(&node.version, backend.id())?)?;
    if !warm {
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
