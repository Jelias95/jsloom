mod dashboard;
mod discovery;
mod gc;
mod manager;
mod node;
mod project;
mod registry;
mod session;
mod shell;
mod tools;
mod workspace;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use manager::Manager;
use project::Project;
use registry::Registry;
use session::{ProjectGuard, exclusive as project_lock, handoff, lease};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{IsTerminal, Write},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{ExitCode, ExitStatus},
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Select a project directory.
    #[arg(short = 'C', long, global = true)]
    directory: Option<PathBuf>,
    /// Choose a manager for an unpinned project. Never overrides a lockfile.
    #[arg(long, global = true, value_parser = ["npm", "pnpm", "yarn", "bun"])]
    manager: Option<String>,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Discover projects without installing dependencies or adopting existing trees.
    Scan {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long, default_value_t = 4)]
        depth: usize,
        #[arg(long)]
        json: bool,
    },
    /// Browse local projects (the default in a terminal).
    Dashboard,
    /// Print an optional POSIX shell activation: eval "$(nv env)".
    Env {
        #[arg(long)]
        off: bool,
    },
    /// Preview unused managed runtimes, caches and missing checkouts.
    Gc {
        #[arg(long)]
        apply: bool,
    },
    /// Create a private package.json (defaults to pnpm).
    Init,
    /// Install a runtime or manager, e.g. node@22, bun@1, deno@2 or pnpm@10.
    Install { spec: String },
    /// Resolve node@<version> and write an exact .node-version.
    Pin { spec: String },
    /// Show project selection without downloading or running code.
    Info {
        #[arg(long)]
        json: bool,
    },
    /// Check recorded environments for missing or stale dependencies.
    Doctor {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Install dependencies even if the project looks current.
    Sync,
    /// List scripts, or sync when necessary and run a package script.
    Run {
        /// Require an existing runtime, manager and up-to-date install.
        #[arg(long)]
        no_sync: bool,
        script: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Launch a project's installed executable without fetching a standalone package.
    Exec {
        /// Require an existing runtime, manager and up-to-date install.
        #[arg(long)]
        no_sync: bool,
        binary: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Launch the selected Node runtime without syncing dependencies.
    Node {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Add dependencies through the project's package manager.
    Add {
        #[arg(short = 'D', long)]
        dev: bool,
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Remove dependencies through the project's package manager.
    Remove {
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Run a package on demand using the managed npm exec cache.
    X {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Install an isolated CLI into NV_HOME/bin.
    Tool {
        #[command(subcommand)]
        command: Tool,
    },
    /// Report outdated dependencies via each project's native manager.
    Outdated {
        #[arg(long)]
        all: bool,
    },
    /// List discovered and managed projects.
    List {
        #[arg(long)]
        json: bool,
        /// Use registry data only; no scan or live health checks.
        #[arg(long)]
        cached: bool,
    },
    /// Discover and list this Git repository's linked checkouts and their projects.
    Worktrees {
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 4)]
        depth: usize,
    },
    /// Measure allocated storage, counting hardlinks once.
    Storage,
    /// Preview removing a registered root node_modules. Use --apply to remove it.
    Sleep {
        path: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
    },
    /// Forget vanished projects or sleep inactive installs (preview by default).
    Clean {
        #[arg(long)]
        unused: bool,
        #[arg(long, value_name="DAYS", value_parser=days)]
        inactive: Option<u64>,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum Tool {
    Install { package: String },
}

fn days(s: &str) -> Result<u64, String> {
    s.trim_end_matches('d')
        .parse::<u64>()
        .ok()
        .filter(|n| *n <= 365000)
        .ok_or_else(|| "expected days, e.g. 90d".into())
}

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
        ensure!(!doctor || state == "ready", "{state}; run nv sync");
        return Ok(());
    }
    println!(
        "{}  node {}  {}  [{state}]",
        project.root.display(),
        project.node,
        project.manager
    );
    if let Some((node, pm)) = previous {
        println!("  last sync: node@{node} {pm}");
    }
    ensure!(!doctor || state == "ready", "{state}; run nv sync");
    Ok(())
}

fn exit(status: ExitStatus) -> ExitCode {
    ExitCode::from(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)) as u8,
    )
}

fn outdated(home: &Path, project: &Project) -> Result<ExitCode> {
    let _lock = project_lock(home, &project.root)?;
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

fn execute(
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
    let allow_install = !matches!(
        action,
        Action::Run { no_sync: true, .. } | Action::Exec { no_sync: true, .. }
    );
    let node = node::for_project(home, &project.node, allow_install)?;
    let manager = Manager::for_project(home, &node, &project.manager, allow_install)?;
    let warm = launch && db.current(root, &project.stamp(&node.version, &manager.id)?)?;
    if !warm {
        ensure!(
            allow_install,
            "dependencies not current in {}; run nv sync",
            root.display()
        );
        guard.exclusive(root)?;
        let previous = db.stamp(root)?;
        db.invalidate(root)?;
        if let Action::Add { packages, .. } | Action::Remove { packages } = action {
            let mut cmd = manager.cmd(home, &node, &project.package)?;
            cmd.env("NV_INSTALL_ROOT", root)
                .arg(match (action, manager.name == "npm") {
                    (Action::Add { .. }, true) => "install",
                    (Action::Add { .. }, false) => "add",
                    (_, true) => "uninstall",
                    (_, false) => "remove",
                });
            if matches!(action, Action::Add { dev: true, .. }) {
                cmd.arg("-D");
            }
            manager::check(cmd.args(packages).status()?, "dependency edit")?;
        } else {
            let rebuild = previous
                .as_deref()
                .and_then(|s| s.split_once(':'))
                .is_some_and(|(old, _)| old != node.version);
            manager.install(home, &node, project, rebuild)?;
        }
        db.record(
            root,
            &node.version,
            &manager.id,
            &project.stamp(&node.version, &manager.id)?,
        )?;
    }
    let command = match action {
        Action::Run {
            script: Some(script),
            args,
            ..
        } => manager.run(home, &node, &project.package, script, args)?,
        Action::Exec { binary, args, .. } => manager.local(home, &node, project, binary, args)?,
        _ => return Ok(ExitCode::SUCCESS),
    };
    drop(db);
    let active = guard.running()?;
    handoff(command, &[usage, &active])
}

fn init(home: &Path, cwd: &Path, preferred: Option<&str>) -> Result<()> {
    let path = cwd.join("package.json");
    ensure!(!path.exists(), "package.json already exists");
    let spec = match preferred.unwrap_or("pnpm") {
        "pnpm" => "pnpm@10",
        "bun" => "bun@1",
        "yarn" => "yarn@4",
        _ => "npm",
    };
    let node = node::ensure(home, "lts/*")?;
    let pm = Manager::ensure(home, &node, spec)?;
    let name = cwd
        .file_name()
        .context("expected a project directory")?
        .to_string_lossy()
        .to_lowercase()
        .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-");
    let data = serde_json::json!({"name":name,"private":true,"version":"0.1.0","type":"module","packageManager":pm.id,"scripts":{}});
    writeln!(
        File::create_new(path)?,
        "{}",
        serde_json::to_string_pretty(&data)?
    )?;
    println!("Initialized {} ({})", cwd.display(), pm.id);
    Ok(())
}

fn home() -> Result<PathBuf> {
    let home = if let Some(path) = env::var_os("NV_HOME") {
        PathBuf::from(path)
    } else {
        let user = PathBuf::from(env::var_os("HOME").context("set HOME or NV_HOME")?);
        // Do not populate NVIDIA's ~/.nv unless it's already a v0.1 registry.
        let previous = user.join(".nv");
        if previous.join("registry.db").is_file() {
            previous
        } else {
            env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| user.join(".local/share"))
                .join("nv")
        }
    };
    ensure!(home.is_absolute(), "NV_HOME must be absolute");
    fs::create_dir_all(&home)?;
    Ok(fs::canonicalize(home)?)
}

// GC uses directory mtime for the grace period. Refresh it at most daily,
// including for shell-only projects that have never run `nv sync`.
fn used_runtime(dir: &Path) {
    if let Ok(meta) = dir.symlink_metadata()
        && meta.is_dir()
        && let Ok(modified) = meta.modified()
        && modified.elapsed().is_ok_and(|age| age.as_secs() >= 86_400)
        && let Ok(file) = File::open(dir)
    {
        let _ = file.set_modified(std::time::SystemTime::now());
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
            db.clean(true, None, *apply)?;
        }
        Action::Init => init(&home, &cwd, preferred)?,
        Action::Install { spec } => {
            if let Some(version) = spec.strip_prefix("node@") {
                let node = node::ensure_managed(&home, version)?;
                db.keep_runtime(node.bin.parent().context("missing runtime root")?)?;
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
                db.keep_runtime(node.bin.parent().context("missing runtime root")?)?;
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
                .map_or_else(|| Ok(cwd.clone()), fs::canonicalize)?;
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
        _ => return execute(&home, db, &find()?, &action, &usage),
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => status,
        Err(err) => {
            eprintln!("nv: {err:#}");
            ExitCode::FAILURE
        }
    }
}
