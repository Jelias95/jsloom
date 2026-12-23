mod audit;
mod backend;
mod cli;
mod dashboard;
mod discovery;
mod download;
mod gc;
mod isolate;
#[cfg(target_os = "linux")]
mod linux;
mod manager;
mod native;
mod node;
mod parallel;
mod platform;
mod project;
mod registry;
mod requirement;
mod script;
mod session;
mod shell;
mod tools;
mod workspace;

use anyhow::{Context, Result, ensure};
use backend::{Checkout, Target};
use clap::Parser;
use cli::{Action, Cli, Tool, report, setup, which};
use project::{Edit, Install, Project};
use registry::Registry;
use session::{exclusive as project_lock, handoff, lease};
use std::{
    env,
    fs::{self, File},
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    process::{ExitCode, ExitStatus},
};

fn json(value: &(impl serde::Serialize + ?Sized)) -> Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

fn has_install(root: &Path) -> bool {
    root.join("node_modules").is_dir()
        || root.join(".pnp.cjs").is_file()
        || root.join(".pnp.js").is_file()
}

fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
    };
    #[cfg(windows)]
    let code = status.code().unwrap_or(1);
    code
}

fn exit(status: ExitStatus) -> ExitCode {
    ExitCode::from(exit_code(status) as u8)
}

fn home_path() -> Result<PathBuf> {
    let home = if let Some(path) = env::var_os("JSLOOM_HOME") {
        PathBuf::from(path)
    } else {
        platform::data_dir()?.join("jsloom")
    };
    ensure!(home.is_absolute(), "JSLOOM_HOME must be absolute");
    Ok(home)
}

fn home() -> Result<PathBuf> {
    let home = home_path()?;
    fs::create_dir_all(&home)?;
    Ok(platform::canonicalize(home)?)
}

// GC uses directory mtime for the grace period. Refresh it at most daily,
// including for shell-only projects that have never run `jsl sync`.
fn used_runtime(dir: &Path) {
    if let Ok(meta) = dir.symlink_metadata()
        && platform::directory(&meta)
        && let Ok(modified) = meta.modified()
        && modified.elapsed().is_ok_and(|age| age.as_secs() >= 86_400)
    {
        #[cfg(windows)]
        let handle = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
            File::options()
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(dir)
        };
        #[cfg(unix)]
        let handle = File::open(dir);
        if let Ok(file) = handle {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }
}

fn run() -> Result<ExitCode> {
    if let Some(name) = shell::invoked_as() {
        let home = home()?;
        let usage = lease(&home, false)?;
        return handoff(shell::dispatch(&home, name)?, &[&usage]);
    }
    let cli = Cli::parse();
    let action = cli.action.unwrap_or(Action::Dashboard);
    if let Some(dir) = cli.directory {
        env::set_current_dir(&dir)
            .with_context(|| format!("selecting directory {}", dir.display()))?;
    }
    let cwd = env::current_dir()?;
    let preferred = cli.manager.as_deref();
    if let Action::Which { tool, json } = &action {
        let home = home_path()?;
        let home = if home.try_exists()? {
            platform::canonicalize(home)?
        } else {
            home
        };
        return which::run(&home, &cwd, preferred, tool, *json);
    }
    let home = home()?;
    let find = || Project::find(&cwd, preferred);
    if matches!(action, Action::Dashboard)
        && std::io::stdout().is_terminal()
        && std::io::stdin().is_terminal()
    {
        dashboard::run(&home, &cwd)?;
        return Ok(ExitCode::SUCCESS);
    }
    let usage = lease(&home, matches!(action, Action::Gc { apply: true }))?;
    let registry = || Registry::open(&home);
    let checkout = || -> Result<Checkout<'_>> {
        Ok(Checkout {
            home: &home,
            project: find()?,
            db: registry()?,
        })
    };
    match &action {
        Action::Env { off } => {
            shell::env_script(&home, *off)?;
            return Ok(ExitCode::SUCCESS);
        }
        Action::Run {
            script: None,
            options,
            ..
        } => {
            ensure!(options.report.is_none(), "--report requires a script");
            let project = find()?;
            let mut names = project.script_names().peekable();
            if names.peek().is_none() {
                eprintln!(
                    "No scripts or tasks defined in {}",
                    project.package.display()
                );
            }
            for name in names {
                println!("{}", name.escape_default());
            }
            return Ok(ExitCode::SUCCESS);
        }
        Action::Node { args } | Action::X { args } => {
            let (spec, _) = shell::selection(&cwd, preferred)?;
            let node = node::ensure(&home, &spec)?;
            let x = matches!(action, Action::X { .. });
            let mut cmd =
                manager::command(&home, &node, &node.bin, if x { "npm" } else { "node" })?;
            if x {
                cmd.args(["exec", "--yes", "--"]);
            }
            cmd.args(args);
            return handoff(cmd, &[&usage]);
        }
        Action::Which { .. } => unreachable!("handled before opening the store"),
        Action::Isolate {
            revision,
            offline,
            script,
            args,
            direct,
        } => {
            let target = Target::Script {
                name: script,
                args,
                direct: *direct,
            };
            return isolate::run(&home, &cwd, preferred, revision, *offline, target, &usage);
        }
        Action::Scan { path, depth, json } => {
            let db = registry()?;
            let found = db.discover(path, *depth)?;
            if !json {
                println!("Found {} project(s) from {}", found.len(), path.display());
            }
            Registry::list(&db.live_inventory(found, None)?, *json)?;
        }
        Action::Dashboard => {
            let db = registry()?;
            db.discover(&cwd, 4)?;
            Registry::list(&db.inventory()?, false)?;
        }
        Action::Worktrees { json, depth } => {
            let db = registry()?;
            let checkout = discovery::checkout(&cwd).context("not in a Git worktree")?;
            let found = db.discover(&checkout.root, *depth)?;
            Registry::list(&db.live_inventory(found, Some(&checkout.common))?, *json)?;
        }
        Action::Gc { apply } => {
            let db = registry()?;
            discovery::abandoned(&db.inventory_roots()?)?;
            gc::collect(&home, &db, *apply)?;
            isolate::collect(&home, *apply)?;
            db.clean(true, None, *apply)?;
        }
        Action::Init { native, runtime } => {
            let plan = setup::init_manager(runtime.as_deref(), preferred, *native)?;
            let _guard = project_lock(&home, &cwd)?;
            setup::init(&home, &cwd, plan)?;
        }
        Action::Migrate {
            dry_run,
            rollback,
            verify,
            json,
        } => {
            let project = find()?;
            ensure!(!project.is_deno(), "Deno projects keep their own lockfiles");
            let db = registry()?;
            let _guard = project_lock(&home, &project.root)?;
            db.require_idle(&project.root)?;
            native::migrate(
                &project.root,
                &db,
                *dry_run,
                *rollback,
                *json,
                verify.then_some(home.as_path()),
            )?;
        }
        Action::Export {
            dry_run,
            output_dir,
        } => {
            let project = Project::find(&cwd, None)?;
            let db = registry()?;
            let _guard = project_lock(&home, &project.root)?;
            db.require_idle(&project.root)?;
            native::export(
                &project.root,
                preferred.unwrap_or("npm"),
                *dry_run,
                output_dir.as_deref().unwrap_or(&project.root),
            )?;
        }
        Action::Install { spec } => setup::install(&home, &registry()?, spec)?,
        Action::Pin { spec } => setup::pin(&home, &registry()?, &cwd, spec)?,
        Action::Tool {
            command: Tool::Install { package },
        } => {
            let (spec, _) = shell::selection(&cwd, preferred)?;
            let node = node::ensure_managed(&home, &spec)?;
            tools::install(&home, &node, package)?;
        }
        Action::List { json, cached } => {
            let db = registry()?;
            let entries = if *cached {
                db.cached_inventory()?
            } else {
                let roots = db.inventory_roots()?;
                if roots.is_empty() {
                    db.live_inventory(db.discover(&cwd, 4)?, None)?
                } else {
                    db.live_inventory(roots, None)?
                }
            };
            Registry::list(&entries, *json)?;
        }
        Action::Storage => registry()?.storage()?,
        Action::Sleep { path, apply } => {
            let target = path.as_ref().map(platform::canonicalize).transpose()?;
            registry()?.sleep(
                &Project::find(target.as_deref().unwrap_or(&cwd), preferred)?.root,
                *apply,
            )?;
        }
        Action::Clean {
            unused,
            inactive,
            apply,
        } => registry()?.clean(*unused || inactive.is_none(), *inactive, *apply)?,
        Action::Audit(options) => return audit::run(options, &home, &cwd, preferred),
        Action::Tree { production, json }
        | Action::Why {
            production, json, ..
        } => {
            let project = find()?;
            ensure!(!project.is_deno(), "Deno graphs require Deno's own tools");
            let name = match &action {
                Action::Why { name, .. } => Some(name.as_str()),
                _ => None,
            };
            native::insight::inspect(&project.root, name, *production, *json)?;
        }
        Action::Sbom { production } => {
            let project = find()?;
            ensure!(!project.is_deno(), "Deno graphs require Deno's own tools");
            native::insight::sbom::write(&project.root, *production)?;
        }
        Action::Info { json } | Action::Doctor { all: false, json } => {
            let ready = report::inspect(&registry()?, &find()?, *json)?;
            if !ready && matches!(action, Action::Doctor { .. }) {
                return Ok(ExitCode::FAILURE);
            }
        }
        Action::Doctor { all: true, json } => return report::doctor_all(&registry()?, *json),
        Action::Outdated { all } => {
            return report::updates(&home, &registry()?, &cwd, preferred, *all);
        }
        Action::Run {
            script: Some(name),
            args,
            direct,
            options,
        } => {
            return options.execute(
                checkout,
                Target::Script {
                    name,
                    args,
                    direct: *direct,
                },
                &usage,
            );
        }
        Action::Exec {
            binary: name,
            args,
            options,
        } => {
            return options.execute(checkout, Target::Binary { name, args }, &usage);
        }
        Action::Prepare {
            dry_run,
            offline,
            hardlink,
            json,
        } => return checkout()?.prepare(*dry_run, *offline, *hardlink, *json),
        Action::Sync {
            locked,
            offline,
            hardlink,
            allow_build,
        } => checkout()?.install(Install {
            locked: *locked,
            offline: *offline,
            hardlink: *hardlink,
            allow_build,
            edit: None,
        })?,
        Action::Add {
            packages,
            dev,
            allow_build,
        } => checkout()?.install(Install {
            edit: Some(Edit::Add {
                packages,
                dev: *dev,
            }),
            allow_build,
            ..Install::default()
        })?,
        Action::Remove {
            packages,
            allow_build,
        } => checkout()?.install(Install {
            edit: Some(Edit::Remove(packages)),
            allow_build,
            ..Install::default()
        })?,
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => status,
        Err(err) => {
            eprintln!("jsl: {err:#}");
            ExitCode::FAILURE
        }
    }
}
