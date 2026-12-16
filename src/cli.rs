use clap::{Parser, Subcommand};
use std::{ffi::OsString, path::PathBuf};
#[derive(Parser)]
#[command(name = "jsl", version, about)]
pub struct Cli {
    /// Select a project directory.
    #[arg(short = 'C', long, global = true)]
    pub directory: Option<PathBuf>,
    /// Choose a manager for an unpinned project. Never overrides a lockfile.
    #[arg(long, global = true, value_parser = ["npm", "pnpm", "yarn", "bun", "jsloom"])]
    pub manager: Option<String>,
    #[command(subcommand)]
    pub action: Option<Action>,
}

#[derive(Subcommand)]
pub enum Action {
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
    /// Print activation for POSIX shells or PowerShell on Windows.
    Env {
        #[arg(long)]
        off: bool,
    },
    /// Preview unused managed runtimes, caches and missing checkouts.
    Gc {
        #[arg(long)]
        apply: bool,
    },
    /// Initialize with pnpm (default), a selected manager or the native backend.
    Init {
        #[arg(long)]
        native: bool,
    },
    /// Prepare a locked checkout from verified packages without migrating or running hooks.
    Prepare {
        /// Check local lock and manifest compatibility without installing or fetching.
        #[arg(long, conflicts_with_all = ["offline", "hardlink"])]
        dry_run: bool,
        /// Require installed tools and cached packages.
        #[arg(long)]
        offline: bool,
        /// Share read-only inodes (trusted checkouts on one filesystem only).
        #[arg(long)]
        hardlink: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run a script in a disposable Git snapshot. Not a security sandbox.
    Isolate {
        #[arg(long = "ref", default_value = "HEAD")]
        revision: String,
        /// Require installed tools and cached packages (does not restrict the script).
        #[arg(long)]
        offline: bool,
        /// Prefer direct Node and local binary launches for simple scripts.
        #[arg(long)]
        direct: bool,
        script: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Import a locked dependency graph without rewriting the original files.
    Migrate {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        rollback: bool,
        /// Also fetch and stage locked packages outside the checkout. Runs no hooks.
        #[arg(long, conflicts_with = "rollback")]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Write a portable manager lockfile without overwriting existing files.
    Export {
        #[arg(long)]
        dry_run: bool,
        /// Write into an existing directory instead of the project root.
        #[arg(long)]
        output_dir: Option<PathBuf>,
    },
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
    Sync {
        /// Native: reject drift instead of resolving new versions.
        #[arg(long)]
        locked: bool,
        /// Native: require local Node and cached artifacts; implies --locked.
        #[arg(long)]
        offline: bool,
        /// Native: share read-only files on one filesystem. Never chmod them.
        #[arg(long)]
        hardlink: bool,
        /// Trust lifecycle scripts for this exact package@version or root, once.
        #[arg(long, value_name = "PACKAGE@VERSION|root")]
        allow_build: Vec<String>,
    },
    /// List scripts, or sync when necessary and run a package script.
    Run {
        /// Require an existing runtime, manager and up-to-date install.
        #[arg(long)]
        no_sync: bool,
        /// Prepare from the lock without install hooks or migration, then launch.
        #[arg(long, requires = "script", conflicts_with = "no_sync")]
        prepare: bool,
        /// Prefer direct Node and local binary launches; complex scripts keep their runner.
        #[arg(long, requires = "script")]
        direct: bool,
        script: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Launch a project's installed executable without fetching a standalone package.
    Exec {
        /// Require an existing runtime, manager and up-to-date install.
        #[arg(long)]
        no_sync: bool,
        /// Prepare from the lock without install hooks or migration, then launch.
        #[arg(long, conflicts_with = "no_sync")]
        prepare: bool,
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
        /// Trust lifecycle scripts for this exact package@version or root, once.
        #[arg(long, value_name = "PACKAGE@VERSION|root")]
        allow_build: Vec<String>,
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Remove dependencies through the project's package manager.
    Remove {
        /// Trust lifecycle scripts for this exact package@version or root, once.
        #[arg(long, value_name = "PACKAGE@VERSION|root")]
        allow_build: Vec<String>,
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Run a package on demand using the managed npm exec cache.
    X {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Install an isolated CLI into JSLOOM_HOME/bin.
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
pub enum Tool {
    Install { package: String },
}

fn days(s: &str) -> Result<u64, String> {
    s.trim_end_matches('d')
        .parse::<u64>()
        .ok()
        .filter(|n| *n <= 365000)
        .ok_or_else(|| "expected days, e.g. 90d".into())
}

impl Action {
    pub fn builds(&self) -> &[String] {
        match self {
            Self::Sync { allow_build, .. }
            | Self::Add { allow_build, .. }
            | Self::Remove { allow_build, .. } => allow_build,
            _ => &[],
        }
    }
}
