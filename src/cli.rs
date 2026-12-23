mod launch;
pub mod report;
pub mod setup;
pub mod which;

use clap::{Args, Parser, Subcommand};
use std::{ffi::OsString, path::PathBuf};

const HELP: &str = "\
{about}

{usage-heading} {usage}

Start here:
  jsl info           Check the project, runtime and dependency manager
  jsl run            List scripts or tasks
  jsl run dev        Install if needed and run the dev script
  jsl add zod        Add a dependency
  jsl init           Start a project (Node by default, or bun / deno)

Commands:
  Project       info  which  run  exec  node  doctor  init
  Dependencies  sync  add  remove  outdated  prepare  migrate  export
  Inspect       tree  why  audit  sbom
  Worktrees     worktrees  isolate  scan  list  dashboard
  Tools         install  pin  env  x  tool
  Storage       storage  sleep  clean  gc

Options:
{options}

Run 'jsl help <command>' for details. Run 'jsl' to browse projects.
";

#[derive(Parser)]
#[command(name = "jsl", version, about, help_template = HELP)]
pub struct Cli {
    /// Select a project directory.
    #[arg(short = 'C', long, global = true)]
    pub directory: Option<PathBuf>,
    /// If unpinned: npm, pnpm, yarn, bun, deno or jsloom.
    #[arg(long, global = true, hide_possible_values = true, value_parser = ["npm", "pnpm", "yarn", "bun", "deno", "jsloom"])]
    pub manager: Option<String>,
    #[command(subcommand)]
    pub action: Option<Action>,
}

#[derive(Args)]
pub struct LaunchOptions {
    /// Require current dependencies and installed tools.
    #[arg(long)]
    pub no_sync: bool,
    /// Use a supported lock without install hooks.
    #[arg(long, conflicts_with = "no_sync")]
    pub prepare: bool,
    /// Preview setup and execution without downloading, installing or running project code.
    #[arg(long)]
    pub dry_run: bool,
    /// Print the preview as JSON.
    #[arg(long, requires = "dry_run")]
    pub json: bool,
    /// Write the result to a new JSON file without capturing child output.
    #[arg(long, conflicts_with = "dry_run", value_name = "FILE")]
    pub report: Option<PathBuf>,
}

impl LaunchOptions {
    pub fn mode(&self) -> crate::backend::LaunchMode {
        use crate::backend::LaunchMode;
        if self.no_sync {
            LaunchMode::Current
        } else if self.prepare {
            LaunchMode::Prepare
        } else {
            LaunchMode::Auto
        }
    }
}

#[derive(Subcommand)]
pub enum Action {
    /// Display the locked dependency graph without installing packages.
    Tree {
        /// Omit dependencies reachable only through development dependencies.
        #[arg(long)]
        production: bool,
        /// Print a machine-readable graph.
        #[arg(long)]
        json: bool,
    },
    /// Explain why a locked dependency is present.
    Why {
        /// Package name or alias.
        name: String,
        /// Omit dependencies reachable only through development dependencies.
        #[arg(long)]
        production: bool,
        /// Print a machine-readable explanation.
        #[arg(long)]
        json: bool,
    },
    /// Write a CycloneDX 1.6 JSON software bill of materials for the locked graph.
    Sbom {
        /// Omit dependencies reachable only through development dependencies.
        #[arg(long)]
        production: bool,
    },
    /// Check locked npm packages for known vulnerabilities without installing them.
    #[command(
        after_help = "Choose --online to share package names and versions with the configured npm registry, or --offline FILE for a trusted snapshot. Exit 0: below threshold; 1: findings; 2: incomplete audit."
    )]
    Audit(crate::audit::Options),
    /// Discover projects without installing dependencies or adopting existing trees.
    Scan {
        /// Folder to search.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Maximum directory depth to search.
        #[arg(long, default_value_t = 4)]
        depth: usize,
        /// Print a JSON array of discovered projects.
        #[arg(long)]
        json: bool,
    },
    /// Browse local projects (the default in a terminal).
    Dashboard,
    /// Print activation for POSIX shells or PowerShell on Windows.
    Env {
        /// Remove JSLoom shims from the shell search path.
        #[arg(long)]
        off: bool,
    },
    /// Preview unused managed runtimes, caches and missing checkouts.
    Gc {
        /// Delete eligible items instead of previewing.
        #[arg(long)]
        apply: bool,
    },
    /// Start a project with Node and JSLoom, Bun or Deno.
    Init {
        /// Use the selected ecosystem's own project files.
        #[arg(value_parser = ["node", "bun", "deno"])]
        runtime: Option<String>,
        /// Create package.json and jsloom.lock without a package manager.
        #[arg(long)]
        native: bool,
    },
    /// Install from a supported lock without migrating or running install hooks.
    #[command(
        after_help = "Check first: jsl prepare --dry-run --json\nSecond checkout: jsl -C ../feature prepare --offline, then jsl -C ../feature run --no-sync test\nFor workspaces or manager-specific installs, use 'jsl sync'."
    )]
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
        /// Print a machine-readable report.
        #[arg(long)]
        json: bool,
    },
    /// Run a script in a disposable Git snapshot. Not a security sandbox.
    Isolate {
        /// Local Git revision to archive.
        #[arg(long = "ref", default_value = "HEAD")]
        revision: String,
        /// Require installed tools and cached packages (does not restrict the script).
        #[arg(long)]
        offline: bool,
        /// Prefer direct Node and local binary launches for simple scripts.
        #[arg(long)]
        direct: bool,
        /// Package script to run in the snapshot.
        script: String,
        /// Arguments forwarded to the script.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Import a locked dependency graph without rewriting the original files.
    Migrate {
        /// Preview the migration without changing project files.
        #[arg(long)]
        dry_run: bool,
        /// Restore the original manager if both locks are unchanged.
        #[arg(long)]
        rollback: bool,
        /// Also fetch and stage locked packages outside the checkout. Runs no hooks.
        #[arg(long, conflicts_with = "rollback")]
        verify: bool,
        /// Print a machine-readable migration report.
        #[arg(long)]
        json: bool,
    },
    /// Write a portable manager lockfile without overwriting existing files.
    #[command(after_help = "Choose a target with --manager npm (default), pnpm or yarn.")]
    Export {
        /// Check export compatibility without writing a lock.
        #[arg(long)]
        dry_run: bool,
        /// Write into an existing directory instead of the project root.
        #[arg(long)]
        output_dir: Option<PathBuf>,
    },
    /// Install a runtime or manager, not project dependencies.
    #[command(
        arg_required_else_help = true,
        after_help = "Examples: jsl install node@22, jsl install pnpm@10\nFor project dependencies, use 'jsl sync' or just 'jsl run <script>'."
    )]
    Install {
        /// Tool and version, e.g. node@22 or pnpm@10.
        spec: String,
    },
    /// Write an exact .node-version, .bun-version or .deno-version.
    Pin {
        /// Runtime and version, e.g. node@22, bun@1 or deno@2.
        spec: String,
    },
    /// Show project selection without downloading or running code.
    Info {
        /// Print project paths, scripts, selected tools and status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check recorded environments for missing or stale dependencies.
    Doctor {
        /// Check every recorded installation.
        #[arg(long)]
        all: bool,
        /// Print JSON. A failing check still returns a nonzero exit code.
        #[arg(long)]
        json: bool,
    },
    /// Install project dependencies even if they look current.
    #[command(
        after_help = "Delegated installs may download packages, run hooks and change locks. For a supported npm lock and a warm cache, use 'jsl prepare --offline'."
    )]
    Sync {
        /// Native or Deno: require an existing lock and reject dependency drift.
        #[arg(long)]
        locked: bool,
        /// Native or Deno: require installed tools and cached dependencies; implies --locked.
        #[arg(long)]
        offline: bool,
        /// Native: share read-only files on one filesystem. Never chmod them.
        #[arg(long)]
        hardlink: bool,
        /// Trust lifecycle scripts for this exact package@version or root, once.
        #[arg(long, value_name = "PACKAGE@VERSION|root")]
        allow_build: Vec<String>,
    },
    /// List scripts or tasks, or install dependencies if needed and run one.
    #[command(
        after_help = "Examples:\n  jsl run                     List scripts without installing\n  jsl run test -- --watch     Pass --watch to the test script\n  jsl run --dry-run test      Preview installation and hook policy\n  jsl run --no-sync test      Run only if already set up\n\nAutomatic sync may download packages, run manager hooks and update locks. --prepare avoids install hooks, not script execution. Child exit codes pass through; use --report FILE to distinguish setup errors. Put JSLoom options before the script name."
    )]
    Run {
        #[command(flatten)]
        options: LaunchOptions,
        /// Skip manager startup for simple Node scripts and local binaries.
        #[arg(long, requires = "script")]
        direct: bool,
        /// Package script or Deno task. Omit to list names.
        #[arg(required_if_eq("prepare", "true"), required_if_eq("dry_run", "true"))]
        script: Option<String>,
        /// Arguments forwarded to the script.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Run a project binary or the project's Bun or Deno runtime.
    Exec {
        #[command(flatten)]
        options: LaunchOptions,
        /// Binary name, e.g. tsc.
        binary: String,
        /// Arguments forwarded to the binary.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Launch the selected Node runtime without syncing dependencies.
    Node {
        /// Arguments forwarded to Node.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Resolve the local Node executable without downloading or running code.
    #[command(
        after_help = "Examples:\n  jsl which node             Use this checkout's Node selection\n  jsl which node@22          Resolve an explicit local Node spec\n  jsl which node --json      Print the spec, selected node and executable as JSON\n\nRead-only: never downloads, runs project scripts or uses shell shims. Prints an absolute executable path, or exits 1 when no matching local Node is installed. --json returns null selected_node and executable fields when unavailable."
    )]
    Which {
        /// Tool to resolve: node or node@SPEC.
        #[arg(value_name = "TOOL")]
        tool: String,
        /// Print the selected node and executable path as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add dependencies through the project's package manager.
    Add {
        /// Add as a development dependency.
        #[arg(short = 'D', long)]
        dev: bool,
        /// Trust lifecycle scripts for this exact package@version or root, once.
        #[arg(long, value_name = "PACKAGE@VERSION|root")]
        allow_build: Vec<String>,
        /// Packages to add, optionally with a version or range.
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Remove dependencies through the project's package manager.
    Remove {
        /// Trust lifecycle scripts for this exact package@version or root, once.
        #[arg(long, value_name = "PACKAGE@VERSION|root")]
        allow_build: Vec<String>,
        /// Direct dependencies to remove.
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Run a package on demand using the managed npm exec cache.
    X {
        /// Package followed by arguments for its executable.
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
        /// Check every recorded installation.
        #[arg(long)]
        all: bool,
    },
    /// List discovered and managed projects.
    List {
        /// Print a JSON array of projects.
        #[arg(long)]
        json: bool,
        /// Use registry data only; no scan or live health checks.
        #[arg(long)]
        cached: bool,
    },
    /// Discover and list this Git repository's linked checkouts and their projects.
    Worktrees {
        /// Print a JSON array of worktree projects.
        #[arg(long)]
        json: bool,
        /// Maximum directory depth to search.
        #[arg(long, default_value_t = 4)]
        depth: usize,
    },
    /// Measure allocated storage, counting hardlinks once.
    Storage,
    /// Preview removing a registered root node_modules. Use --apply to remove it.
    Sleep {
        /// Project to sleep, defaulting to the current project.
        path: Option<PathBuf>,
        /// Remove the managed install instead of previewing.
        #[arg(long)]
        apply: bool,
    },
    /// Forget vanished projects or sleep inactive installs (preview by default).
    Clean {
        /// Forget missing projects (default if --inactive is omitted).
        #[arg(long)]
        unused: bool,
        /// Sleep restorable installs unused for e.g. 90d.
        #[arg(long, value_name="DAYS", value_parser=days)]
        inactive: Option<u64>,
        /// Apply the proposed cleanup.
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
pub enum Tool {
    /// Install a package and expose its executable in JSLoom's bin directory.
    Install { package: String },
}

fn days(s: &str) -> Result<u64, String> {
    s.strip_suffix('d')
        .unwrap_or(s)
        .parse::<u64>()
        .ok()
        .filter(|n| *n <= 365000)
        .ok_or_else(|| "expected days, e.g. 90d".into())
}
