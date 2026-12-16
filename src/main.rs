mod backend;
mod cli;
mod dashboard;
mod discovery;
mod gc;
mod isolate;
mod manager;
mod native;
mod node;
mod parallel;
mod platform;
mod project;
mod registry;
mod script;
mod session;
mod shell;
mod tools;
mod workspace;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use cli::{Action, Cli, Tool};
use manager::Manager;
use project::Project;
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

fn inspect(db: &Registry, project: &Project, doctor: bool, machine: bool) -> Result<()> {
    let stamp = db.stamp(&project.root)?;
    let previous = stamp
        .as_deref()
        .and_then(|s| s.split_once(':'))
        .and_then(|(node, rest)| Some((node, rest.split_once(':')?.0)));
    let state = match previous {
        _ if db.pending(&project.root)?.is_some() => "interrupted",
        None => "not synced",
        Some(_) if !has_install(&project.root) && !db.empty_install(&project.root)? => {
            "missing dependencies"
        }
        Some((node, pm)) if project.stamp(node, pm)? != stamp.as_deref().unwrap() => {
            "inputs changed"
        }
        _ => "ready",
    };
    if machine {
        let scripts = project.script_names().collect::<Vec<_>>();
        json(&serde_json::json!({
            "root":project.root, "package":project.package, "scripts":scripts,
            "node":project.node, "manager":project.manager, "status":state,
            "installed_node":previous.map(|p|p.0), "installed_manager":previous.map(|p|p.1),
            "checkout":discovery::checkout(&project.root)
        }))?;
        ensure!(!doctor || state == "ready", "{state}; run jsl sync");
        return Ok(());
    }
    println!(
        "{}  node {}  {}  [{state}]",
        project.root.display(),
        project.node,
        project.manager
    );
    if let Some((node, pm)) = previous {
        if node == "none" {
            println!("  last sync: {pm} (no Node requested)");
        } else {
            println!("  last sync: node@{node} {pm}");
        }
    }
    ensure!(!doctor || state == "ready", "{state}; run jsl sync");
    Ok(())
}

fn exit(status: ExitStatus) -> ExitCode {
    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
    };
    #[cfg(windows)]
    let code = status.code().unwrap_or(1);
    ExitCode::from(code as u8)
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

fn init(home: &Path, cwd: &Path, preferred: Option<&str>) -> Result<()> {
    let path = cwd.join("package.json");
    ensure!(!path.exists(), "package.json already exists");
    let name = cwd
        .file_name()
        .context("expected a project directory")?
        .to_string_lossy()
        .to_lowercase()
        .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-");
    let mut data = serde_json::json!({"name":name,"private":true,"version":"0.1.0","type":"module","scripts":{}});
    if preferred == Some(native::NAME) {
        return native::init(cwd, &data);
    }
    let spec = match preferred.unwrap_or("pnpm") {
        "pnpm" => "pnpm@10",
        "bun" => "bun@1",
        "yarn" => "yarn@4",
        _ => "npm",
    };
    let node = node::ensure(home, "lts/*")?;
    let pm = Manager::ensure(home, &node, spec)?;
    data["packageManager"] = pm.id.as_str().into();
    writeln!(
        File::create_new(path)?,
        "{}",
        serde_json::to_string_pretty(&data)?
    )?;
    println!("Initialized {} ({})", cwd.display(), pm.id);
    Ok(())
}

fn home() -> Result<PathBuf> {
    let home = if let Some(path) = env::var_os("JSLOOM_HOME") {
        PathBuf::from(path)
    } else {
        platform::data_dir()?.join("jsloom")
    };
    ensure!(home.is_absolute(), "JSLOOM_HOME must be absolute");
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
    let home = home()?;
    if let Some(dir) = cli.directory {
        env::set_current_dir(dir)?;
    }
    let cwd = env::current_dir()?;
    let preferred = cli.manager.as_deref();
    let find = || Project::find(&cwd, preferred);
    match &action {
        Action::Dashboard if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() => {
            dashboard::run(&home, &cwd)?;
            return Ok(ExitCode::SUCCESS);
        }
        Action::Env { off } => {
            shell::env_script(&home, *off)?;
            return Ok(ExitCode::SUCCESS);
        }
        Action::Run { script: None, .. } => {
            for name in find()?.script_names() {
                println!("{}", name.escape_default());
            }
            return Ok(ExitCode::SUCCESS);
        }
        Action::Node { args } | Action::X { args } => {
            let usage = lease(&home, false)?;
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
        _ => (),
    }
    let usage = lease(&home, matches!(action, Action::Gc { apply: true }))?;
    if let Action::Isolate { revision, .. } = &action {
        return isolate::run(&home, &cwd, preferred, revision, &action, &usage);
    }
    let db = Registry::open(&home)?;
    match &action {
        Action::Scan { path, depth, json } => {
            let found = db.discover(path, *depth)?;
            if !json {
                println!("Found {} project(s) from {}", found.len(), path.display());
            }
            Registry::list(&db.live_inventory(found, None)?, *json)?;
        }
        Action::Dashboard => {
            db.discover(&cwd, 4)?;
            Registry::list(&db.inventory()?, false)?;
        }
        Action::Worktrees { json, depth } => {
            let checkout = discovery::checkout(&cwd).context("not in a Git worktree")?;
            let found = db.discover(&checkout.root, *depth)?;
            Registry::list(&db.live_inventory(found, Some(&checkout.common))?, *json)?;
        }
        Action::Gc { apply } => {
            discovery::abandoned(&db.inventory_roots()?)?;
            gc::collect(&home, &db, *apply)?;
            isolate::collect(&home, *apply)?;
            db.clean(true, None, *apply)?;
        }
        Action::Init { native } => {
            ensure!(
                !native || preferred.is_none_or(|m| m == native::NAME),
                "conflicting manager choices"
            );
            init(
                &home,
                &cwd,
                if *native {
                    Some(native::NAME)
                } else {
                    preferred
                },
            )?;
        }
        Action::Migrate {
            dry_run,
            rollback,
            verify,
            json,
        } => {
            let project = find()?;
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
            let _guard = project_lock(&home, &project.root)?;
            db.require_idle(&project.root)?;
            native::export(
                &project.root,
                preferred.unwrap_or("npm"),
                *dry_run,
                output_dir.as_deref().unwrap_or(&project.root),
            )?;
        }
        Action::Install { spec } => {
            if let Some(version) = spec.strip_prefix("node@") {
                let node = node::ensure_managed(&home, version)?;
                db.keep_runtime(platform::node_root(&node.bin)?)?;
                println!("node@{} {}", node.version, node.bin.display());
            } else {
                let node = node::ensure(&home, "lts/*")?;
                let pm = Manager::ensure(&home, &node, spec)?;
                if matches!(pm.name.as_str(), "deno" | "bun") {
                    db.keep_runtime(pm.bin.ancestors().nth(2).context("missing runtime root")?)?;
                }
                println!("{} {}", pm.id, pm.bin.display());
            }
        }
        Action::Pin { spec } => {
            let version = spec
                .strip_prefix("node@")
                .context("expected node@<version>")?;
            let node = node::ensure(&home, version)?;
            let root = project::pin_root(&cwd)?;
            let mut temp = tempfile::NamedTempFile::new_in(&root)?;
            writeln!(temp, "{}", node.version)?;
            temp.persist(root.join(".node-version"))?;
            println!("Pinned node@{} in {}", node.version, root.display());
            if node.bin.starts_with(home.join("runtimes/node")) {
                db.keep_runtime(platform::node_root(&node.bin)?)?;
            }
        }
        Action::Tool {
            command: Tool::Install { package },
        } => {
            let (spec, _) = shell::selection(&cwd, preferred)?;
            let node = node::ensure_managed(&home, &spec)?;
            tools::install(&home, &node, package)?;
        }
        Action::List { json, cached } => {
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
        Action::Storage => db.storage()?,
        Action::Sleep { path, apply } => {
            let target = path
                .as_ref()
                .map_or_else(|| Ok(cwd.clone()), platform::canonicalize)?;
            db.sleep(&Project::find(&target, preferred)?.root, *apply)?;
        }
        Action::Clean {
            unused,
            inactive,
            apply,
        } => db.clean(*unused || inactive.is_none(), *inactive, *apply)?,
        Action::Info { json } => inspect(&db, &find()?, false, *json)?,
        Action::Doctor {
            all: false,
            json: true,
        } => inspect(&db, &find()?, true, true)?,
        Action::Doctor {
            all: true,
            json: true,
        } => {
            let items: Vec<_> = db
                .inventory()?
                .into_iter()
                .filter(|item| item.installed_node.is_some())
                .collect();
            json(&items)?;
            if items.iter().any(|item| {
                !matches!(
                    item.status.as_str(),
                    "active" | "ready (pnp)" | "ready (empty)"
                )
            }) {
                return Ok(ExitCode::FAILURE);
            }
        }
        Action::Doctor { all, .. } | Action::Outdated { all } => {
            let roots = if *all { db.roots()? } else { vec![cwd] };
            let mut failed = false;
            for root in roots {
                let outcome = Project::find(&root, preferred).and_then(|p| {
                    if *all {
                        ensure!(p.root == root, "registered root is missing or moved");
                    }
                    if matches!(action, Action::Doctor { .. }) {
                        inspect(&db, &p, true, false)?;
                    } else {
                        println!("{}", p.root.display());
                        failed |= outdated(&home, &p)? != ExitCode::SUCCESS;
                    }
                    Ok(())
                });
                if let Err(err) = outcome {
                    eprintln!("{}: {err:#}", root.display());
                    failed = true;
                }
            }
            if failed {
                return Ok(ExitCode::FAILURE);
            }
        }
        Action::Env { .. } | Action::X { .. } | Action::Node { .. } => unreachable!(),
        _ => return backend::execute(&home, db, &find()?, &action, &usage),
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
