mod manager;
mod node;
mod project;
mod registry;
mod tools;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use manager::Manager;
use project::Project;
use registry::Registry;
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::Write,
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
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create a private package.json (defaults to pnpm).
    Init,
    /// Install a runtime or manager, e.g. node@22, bun@1, deno@2 or pnpm@10.
    Install { spec: String },
    /// Resolve node@<version> and write an exact .node-version.
    Pin { spec: String },
    /// Show project selection without downloading or running code.
    Info,
    /// Check recorded environments for missing or stale dependencies.
    Doctor {
        #[arg(long)]
        all: bool,
    },
    /// Install dependencies even if the project looks current.
    Sync,
    /// Sync when necessary, then run a package script.
    Run {
        script: String,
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
    /// List managed projects.
    List,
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

fn project_lock(home: &Path, root: &Path) -> Result<File> {
    let dir = home.join("locks");
    fs::create_dir_all(&dir)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!(
            "{:x}",
            Sha256::digest(root.as_os_str().as_encoded_bytes())
        )))?;
    file.try_lock()
        .with_context(|| format!("project busy: {}", root.display()))?;
    Ok(file)
}

fn has_install(root: &Path) -> bool {
    root.join("node_modules").is_dir()
        || root.join(".pnp.cjs").is_file()
        || root.join(".pnp.js").is_file()
}

fn inspect(db: &Registry, project: &Project, doctor: bool) -> Result<()> {
    let stamp = db.stamp(&project.root)?;
    let previous = stamp
        .as_deref()
        .and_then(|s| s.split_once(':'))
        .and_then(|(node, rest)| Some((node, rest.split_once(':')?.0)));
    let state = match previous {
        None => "not synced",
        Some(_) if !has_install(&project.root) => "missing dependencies",
        Some((node, pm)) if project.stamp(node, pm)? != stamp.as_deref().unwrap() => {
            "inputs changed"
        }
        _ => "ready",
    };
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

fn execute(home: &Path, db: &Registry, project: &Project, action: &Action) -> Result<ExitCode> {
    if let Action::Run { script, .. } = action {
        project.script(script)?;
    }
    let _lock = project_lock(home, &project.root)?;
    let node = node::ensure(home, &project.node)?;
    let manager = Manager::ensure(home, &node, &project.manager)?;
    let mut cmd = manager.cmd(home, &node, &project.package)?;
    if matches!(action, Action::Outdated { .. }) {
        if manager.name == "yarn" && !manager.id.starts_with("yarn@1.") {
            bail!("modern Yarn has no native outdated command");
        }
        return Ok(exit(cmd.arg("outdated").status()?));
    }
    let previous = db.stamp(&project.root)?;
    let mut stamp = project.stamp(&node.version, &manager.id)?;
    match action {
        Action::Add { packages, .. } | Action::Remove { packages } => {
            let npm = manager.name == "npm";
            cmd.arg(match (action, npm) {
                (Action::Add { .. }, true) => "install",
                (Action::Add { .. }, false) => "add",
                (_, true) => "uninstall",
                (_, false) => "remove",
            });
            if matches!(action, Action::Add { dev: true, .. }) {
                cmd.arg("-D");
            }
            db.invalidate(&project.root)?;
            manager::check(cmd.args(packages).status()?, "dependency edit")?;
            stamp = project.stamp(&node.version, &manager.id)?;
        }
        _ if matches!(action, Action::Sync)
            || !has_install(&project.root)
            || previous.as_ref() != Some(&stamp) =>
        {
            let rebuild = previous
                .as_deref()
                .and_then(|s| s.split_once(':'))
                .is_some_and(|(old, _)| old != node.version);
            db.invalidate(&project.root)?;
            manager.install(home, &node, project, rebuild)?;
            stamp = project.stamp(&node.version, &manager.id)?;
        }
        _ => (),
    }
    db.record(&project.root, &node.version, &manager.id, &stamp)?;
    if let Action::Run { script, args } = action {
        return Ok(exit(manager.run(
            home,
            &node,
            &project.package,
            script,
            args,
        )?));
    }
    Ok(ExitCode::SUCCESS)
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

fn run(cli: Cli) -> Result<ExitCode> {
    let home = env::var_os("NV_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".nv")))
        .context("set HOME or NV_HOME")?;
    ensure!(home.is_absolute(), "NV_HOME must be absolute");
    fs::create_dir_all(&home)?;
    let home = fs::canonicalize(home)?;
    if let Some(dir) = cli.directory {
        env::set_current_dir(dir)?;
    }
    let cwd = env::current_dir()?;
    let preferred = cli.manager.as_deref();
    let find = || Project::find(&cwd, preferred);
    let db = Registry::open(&home)?;
    match &cli.action {
        Action::Init => init(&home, &cwd, preferred)?,
        Action::Install { spec } => {
            if let Some(version) = spec.strip_prefix("node@") {
                let node = node::ensure(&home, version)?;
                println!("node@{} {}", node.version, node.bin.display());
            } else {
                let node = node::ensure(&home, "lts/*")?;
                let pm = Manager::ensure(&home, &node, spec)?;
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
        }
        Action::Node { .. } | Action::X { .. } | Action::Tool { .. } => {
            let spec = if cwd.ancestors().any(|p| p.join("package.json").is_file()) {
                find()?.node
            } else {
                project::node_spec(&cwd, &serde_json::Value::Null)?
                    .unwrap_or_else(|| "lts/*".into())
            };
            let node = node::ensure(&home, &spec)?;
            match &cli.action {
                Action::Node { args } => {
                    return Ok(exit(
                        manager::command(&home, &node, &node.bin, "node")?
                            .args(args)
                            .status()?,
                    ));
                }
                Action::X { args } => {
                    return Ok(exit(
                        manager::command(&home, &node, &node.bin, "npm")?
                            .args(["exec", "--yes", "--"])
                            .args(args)
                            .status()?,
                    ));
                }
                Action::Tool {
                    command: Tool::Install { package },
                } => tools::install(&home, &node, package)?,
                _ => unreachable!(),
            }
        }
        Action::List => db.list()?,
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
        Action::Info => inspect(&db, &find()?, false)?,
        Action::Doctor { all } | Action::Outdated { all } => {
            let roots = if *all { db.roots()? } else { vec![cwd] };
            let mut failed = false;
            for root in roots {
                let outcome = Project::find(&root, preferred).and_then(|p| {
                    if *all {
                        ensure!(p.root == root, "registered root is missing or moved");
                    }
                    if matches!(cli.action, Action::Doctor { .. }) {
                        inspect(&db, &p, true)?;
                    } else {
                        println!("{}", p.root.display());
                        failed |= execute(&home, &db, &p, &cli.action)? != ExitCode::SUCCESS;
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
        _ => return execute(&home, &db, &find()?, &cli.action),
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(status) => status,
        Err(err) => {
            eprintln!("nv: {err:#}");
            ExitCode::FAILURE
        }
    }
}
