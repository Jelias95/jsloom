use crate::{
    manager::Manager,
    native,
    node::{self, Node},
    project::{Install, Project},
    registry::Registry,
    session::{ProjectGuard, handoff},
};
use anyhow::{Result, ensure};
use std::{
    ffi::OsString,
    fs::File,
    path::Path,
    process::{Command, ExitCode},
};

pub enum Target<'a> {
    Script {
        name: &'a str,
        args: &'a [OsString],
        direct: bool,
    },
    Binary {
        name: &'a str,
        args: &'a [OsString],
    },
}

impl Target<'_> {
    fn validate(&self, project: &Project) -> Result<()> {
        match self {
            Self::Script { name, .. } => project.script(name),
            Self::Binary { name, .. } => crate::manager::validate_binary(name),
        }
    }
}

pub enum LaunchMode {
    Auto,
    Current,
    Prepare,
}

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
        target: Target<'_>,
    ) -> Result<Command> {
        let manager = match self {
            Self::Compatibility(pm) => Some(pm),
            Self::Native => None,
        };
        match target {
            Target::Script { name, args, direct } => {
                if !direct && let Some(pm) = manager {
                    return pm.run(home, node, &project.package, name, args);
                }
                crate::script::run(home, node, project, manager, name, args)
            }
            Target::Binary { name, args } => {
                Manager::local(manager, home, node, project, name, args)
            }
        }
    }

    fn preparation<'a>(
        &'a self,
        home: &'a Path,
        project: &'a Project,
        node: &'a Node,
        offline: bool,
        hardlink: bool,
    ) -> native::prepare::Preparation<'a> {
        native::prepare::Preparation {
            home,
            project,
            runtime: &node.version,
            manager: self.id(),
            offline,
            hardlink,
        }
    }
}

pub fn isolated(
    home: &Path,
    project: &Project,
    offline: bool,
    target: Target<'_>,
) -> Result<Command> {
    target.validate(project)?;
    let (node, backend) = Backend::select(home, project, !offline)?;
    backend
        .preparation(home, project, &node, offline, false)
        .snapshot()?;
    backend.launch(home, &node, project, target)
}

pub struct Checkout<'a> {
    pub home: &'a Path,
    pub db: Registry,
    pub project: Project,
}

impl Checkout<'_> {
    fn recover(&self, guard: &ProjectGuard) -> Result<()> {
        let root = &self.project.root;
        if let Some(journal) = self.db.pending(root)? {
            guard.exclusive(root)?;
            native::recover(root, &self.db, &journal)?;
            eprintln!(
                "jsl: restored interrupted native install in {}",
                root.display()
            );
        }
        Ok(())
    }

    pub fn prepare(
        &self,
        dry_run: bool,
        offline: bool,
        hardlink: bool,
        json: bool,
    ) -> Result<ExitCode> {
        let guard = ProjectGuard::acquire(self.home, &self.project.root, true)?;
        if dry_run {
            return native::prepare::preview(&self.project, &self.db, json);
        }
        self.recover(&guard)?;
        let (node, backend) = Backend::select(self.home, &self.project, !offline)?;
        let (receipt, state) = backend
            .preparation(self.home, &self.project, &node, offline, hardlink)
            .checkout(&self.db, &guard)?;
        receipt.report(&self.project.root, state, json)?;
        Ok(ExitCode::SUCCESS)
    }

    pub fn install(&self, options: Install<'_>) -> Result<()> {
        if self.project.manager != native::NAME {
            ensure!(
                options.allow_build.is_empty(),
                "--allow-build requires native mode"
            );
            ensure!(
                !(options.locked || options.offline || options.hardlink),
                "sync flags require jsloom.lock; use jsl migrate --dry-run first"
            );
        }
        let root = &self.project.root;
        let guard = crate::session::exclusive(self.home, root)?;
        if options.edit.is_some() {
            self.db.require_idle(root)?;
        } else {
            self.recover(&guard)?;
        }
        let (node, backend) = Backend::select(self.home, &self.project, !options.offline)?;
        self.sync(&node, &backend, options)
    }

    fn sync(&self, node: &Node, backend: &Backend, options: Install<'_>) -> Result<()> {
        let (home, project, db) = (self.home, &self.project, &self.db);
        let root = &project.root;
        let record = |project: &Project| {
            db.record(
                root,
                &node.version,
                backend.id(),
                &project.stamp(&node.version, backend.id())?,
            )
        };
        match backend {
            Backend::Native => {
                let editing = options.edit.is_some();
                native::sync(home, node, project, options, db, || {
                    if editing {
                        record(&Project::find(&project.package, None)?)
                    } else {
                        record(project)
                    }
                })
            }
            Backend::Compatibility(manager) => {
                let previous = db.stamp(root)?;
                db.invalidate(root)?;
                if let Some(edit) = options.edit {
                    manager.edit(home, node, project, edit)?;
                } else {
                    let rebuild = previous
                        .as_deref()
                        .and_then(|s| s.split_once(':'))
                        .is_some_and(|(old, _)| old != node.version);
                    manager.install(home, node, project, rebuild)?;
                }
                record(project)
            }
        }
    }

    pub fn launch(self, target: Target<'_>, mode: LaunchMode, usage: &File) -> Result<ExitCode> {
        let project = &self.project;
        target.validate(project)?;
        let guard = ProjectGuard::acquire(self.home, &project.root, true)?;
        if matches!(mode, LaunchMode::Prepare) {
            self.recover(&guard)?;
        } else {
            self.db.require_idle(&project.root)?;
        }
        let current_only = matches!(mode, LaunchMode::Current);
        let (node, backend) = Backend::select(self.home, project, !current_only)?;
        if matches!(mode, LaunchMode::Prepare) {
            backend
                .preparation(self.home, project, &node, false, false)
                .checkout(&self.db, &guard)?;
        } else if !self
            .db
            .current(&project.root, &project.stamp(&node.version, backend.id())?)?
        {
            ensure!(
                !current_only,
                "dependencies not current in {}; run jsl sync",
                project.root.display()
            );
            guard.exclusive(&project.root)?;
            self.sync(&node, &backend, Install::default())?;
        }
        let command = backend.launch(self.home, &node, project, target)?;
        drop(self.db);
        let active = guard.running()?;
        handoff(command, &[usage, &active])
    }
}
