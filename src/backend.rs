use crate::{
    manager::Manager,
    native,
    node::{self, Node},
    project::{Install, Project},
    registry::Registry,
    session::{ProjectGuard, handoff},
};
use anyhow::{Context, Result, ensure};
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

pub enum Environment {
    Native(Node),
    Delegated {
        manager: Manager,
        node: Option<Node>,
    },
}

impl Environment {
    pub fn select(home: &Path, project: &Project, allow_install: bool) -> Result<Self> {
        let native = project.manager == native::NAME;
        ensure!(
            native == project.root.join(native::LOCK).try_exists()?,
            "backend changed during preparation; retry"
        );
        if native {
            return Ok(Self::Native(node::for_project(
                home,
                &project.node,
                allow_install,
            )?));
        }
        let node = (project.runtime() == "node")
            .then(|| node::for_project(home, &project.node, allow_install))
            .transpose()?;
        let manager = if matches!(project.manager.split('@').next(), Some("bun" | "deno")) {
            Manager::runtime(home, &project.manager, allow_install)?
        } else {
            Manager::for_project(
                home,
                node.as_ref().context("manager requires Node")?,
                &project.manager,
                allow_install,
            )?
        };
        Ok(Self::Delegated { manager, node })
    }

    pub fn manager(&self) -> Option<&Manager> {
        match self {
            Self::Native(_) => None,
            Self::Delegated { manager, .. } => Some(manager),
        }
    }

    pub fn node(&self) -> Option<&Node> {
        match self {
            Self::Native(node) => Some(node),
            Self::Delegated { node, .. } => node.as_ref(),
        }
    }

    fn node_version(&self) -> &str {
        self.node().map_or("none", |node| &node.version)
    }

    fn libc(&self, home: &Path) -> &'static str {
        if let Some(node) = self.node() {
            return node.libc(home);
        }
        crate::platform::runtime_libc(
            crate::platform::musl_host()
                && self
                    .manager()
                    .is_some_and(|pm| pm.bin.starts_with(home.join("runtimes"))),
        )
    }

    fn id(&self) -> &str {
        self.manager().map_or("jsloom@1", |pm| &pm.id)
    }

    fn launch(&self, home: &Path, project: &Project, target: Target<'_>) -> Result<Command> {
        let manager = self.manager();
        let node = self.node();
        match target {
            Target::Script { name, args, direct } => {
                if let Some(pm) = manager
                    && (!direct || node.is_none())
                {
                    return pm.run(home, node, &project.package, name, args);
                }
                crate::script::run(
                    home,
                    node.context("script requires Node")?,
                    project,
                    manager,
                    name,
                    args,
                )
            }
            Target::Binary { name, args } => {
                if let Some(pm) = manager
                    && name == pm.name
                    && matches!(name, "bun" | "deno")
                {
                    let mut cmd = pm.cmd(home, node, &project.package)?;
                    cmd.args(args);
                    return Ok(cmd);
                }
                Manager::local(manager, home, node, project, name, args)
            }
        }
    }

    fn preparation<'a>(
        &'a self,
        home: &'a Path,
        project: &'a Project,
        offline: bool,
        hardlink: bool,
    ) -> native::prepare::Preparation<'a> {
        native::prepare::Preparation {
            home,
            project,
            runtime: self.node_version(),
            libc: self.libc(home),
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
    let env = Environment::select(home, project, !offline)?;
    if let Some(pm) = env.manager().filter(|pm| pm.name == "deno") {
        ensure!(project.locked(), "isolate requires a Deno lockfile");
        pm.install_deno(home, project, offline)?;
    } else {
        env.preparation(home, project, offline, false).snapshot()?;
    }
    env.launch(home, project, target)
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
        ensure!(!self.project.is_deno(), "Deno uses `jsl sync`, not prepare");
        let guard = ProjectGuard::acquire(self.home, &self.project.root, true)?;
        if dry_run {
            return native::prepare::preview(&self.project, &self.db, json);
        }
        self.recover(&guard)?;
        let env = Environment::select(self.home, &self.project, !offline)?;
        let (receipt, state) = env
            .preparation(self.home, &self.project, offline, hardlink)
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
            ensure!(!options.hardlink, "--hardlink requires native mode");
            if options.locked || options.offline {
                ensure!(
                    self.project.is_deno(),
                    "--locked and --offline require native mode or Deno"
                );
                ensure!(
                    self.project.locked(),
                    "locked sync requires a Deno lockfile"
                );
            }
        }
        let root = &self.project.root;
        let guard = crate::session::exclusive(self.home, root)?;
        if options.edit.is_some() {
            self.db.require_idle(root)?;
        } else {
            self.recover(&guard)?;
        }
        let env = Environment::select(self.home, &self.project, !options.offline)?;
        self.sync(&env, options)
    }

    fn sync(&self, env: &Environment, options: Install<'_>) -> Result<()> {
        let version = env.node_version();
        let (home, project, db) = (self.home, &self.project, &self.db);
        let root = &project.root;
        let record = |project: &Project| {
            db.record(
                root,
                version,
                env.id(),
                &project.stamp_for(version, env.id(), env.libc(home))?,
            )
        };
        match env {
            Environment::Native(node) => {
                let editing = options.edit.is_some();
                native::sync(home, node, project, options, db, || {
                    if editing {
                        record(&Project::find(&project.package, None)?)
                    } else {
                        record(project)
                    }
                })
            }
            Environment::Delegated { manager, node } => {
                let previous = db.stamp(root)?;
                db.invalidate(root)?;
                if let Some(edit) = options.edit {
                    manager.edit(home, node.as_ref(), project, edit)?;
                } else if project.is_deno() {
                    manager.install_deno(home, project, options.offline)?;
                } else {
                    let rebuild = previous
                        .as_deref()
                        .and_then(|s| s.split_once(':'))
                        .is_some_and(|(old, _)| old != version);
                    manager.install(home, node.as_ref(), project, rebuild)?;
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
        ensure!(
            !project.is_deno() || !matches!(mode, LaunchMode::Prepare),
            "Deno uses `jsl sync`, not prepare"
        );
        let env = Environment::select(self.home, project, !current_only)?;
        if matches!(mode, LaunchMode::Prepare) {
            env.preparation(self.home, project, false, false)
                .checkout(&self.db, &guard)?;
        } else if !self.db.current(
            &project.root,
            &project.stamp_for(env.node_version(), env.id(), env.libc(self.home))?,
        )? {
            ensure!(
                !current_only,
                "dependencies not current in {}; run jsl sync",
                project.root.display()
            );
            guard.exclusive(&project.root)?;
            self.sync(&env, Install::default())?;
        }
        let command = env.launch(self.home, project, target)?;
        drop(self.db);
        let active = guard.running()?;
        handoff(command, &[usage, &active])
    }
}
