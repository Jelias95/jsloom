mod snapshot;

use crate::{
    Project, Registry,
    native::insight::{self, Package},
};
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use snapshot::{Advisory, Snapshot};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Info,
    Low,
    Moderate,
    High,
    Critical,
}

#[derive(Args)]
pub(crate) struct Options {
    /// Send locked npm package names and versions to the configured registry.
    #[arg(long, conflicts_with = "offline")]
    online: bool,
    /// Read a trusted snapshot saved by an earlier online audit. No network requests.
    #[arg(long, value_name = "FILE")]
    offline: Option<PathBuf>,
    /// Reject offline snapshots older than this many seconds.
    #[arg(long, value_name = "SECONDS")]
    max_age: Option<u64>,
    /// Save the inventory and advisory response to a new private file.
    #[arg(long, requires = "online", value_name = "FILE")]
    save: Option<PathBuf>,
    /// Audit every registered installation instead of just this checkout.
    #[arg(long)]
    all: bool,
    /// Exclude packages reachable only through development dependencies.
    #[arg(long)]
    production: bool,
    /// Lowest severity that fails the audit. Lower severities are still reported.
    #[arg(long, value_enum, default_value = "info")]
    severity: Severity,
    /// Print a machine-readable report, including incomplete audits.
    #[arg(long)]
    json: bool,
}

struct Inventory {
    root: PathBuf,
    packages: Vec<Package>,
}

#[derive(Serialize)]
struct Finding<'a> {
    name: &'a str,
    version: &'a str,
    path: Vec<String>,
    #[serde(flatten)]
    advisory: &'a Advisory,
}

#[derive(Serialize)]
struct Report<'a> {
    root: &'a Path,
    packages: usize,
    findings: Vec<Finding<'a>>,
}

fn inventories(
    options: &Options,
    home: &Path,
    cwd: &Path,
    preferred: Option<&str>,
) -> Result<Vec<Inventory>> {
    let roots = if options.all {
        let roots = Registry::open(home)?.roots()?;
        ensure!(!roots.is_empty(), "no registered installations to audit");
        roots
    } else {
        vec![cwd.to_owned()]
    };
    roots
        .into_iter()
        .map(|root| {
            let project = Project::find(&root, preferred)?;
            ensure!(
                !options.all || project.root == root,
                "registered checkout moved: {}",
                root.display()
            );
            ensure!(
                !project.is_deno(),
                "Deno locks require deno audit: {}",
                root.display()
            );
            let packages = insight::inventory(&project.root, options.production)
                .with_context(|| format!("reading locked graph in {}", project.root.display()))?;
            Ok(Inventory {
                root: project.root,
                packages,
            })
        })
        .collect()
}

fn check(options: &Options, home: &Path, cwd: &Path, preferred: Option<&str>) -> Result<ExitCode> {
    ensure!(
        options.online || options.offline.is_some(),
        "choose --online to send package names and versions to the configured npm registry or --offline FILE to use a saved snapshot"
    );
    ensure!(
        options.max_age.is_none() || options.offline.is_some(),
        "--max-age requires --offline FILE"
    );
    if let Some(path) = &options.save {
        ensure!(
            !path.try_exists()? && !path.is_symlink(),
            "snapshot already exists"
        );
    }
    let projects = inventories(options, home, cwd, preferred)?;
    let snapshot = Snapshot::load(&projects, options.offline.as_deref())?;
    let age = if options.offline.is_some() {
        let age = snapshot.age()?;
        if let Some(limit) = options.max_age {
            ensure!(
                age <= limit,
                "snapshot is {age}s old, exceeding --max-age {limit}; refresh with --online --save FILE"
            );
        }
        Some(age)
    } else {
        None
    };
    let ranges = snapshot.ranges()?;
    let mut reports = Vec::with_capacity(projects.len());
    let mut failed = false;
    for project in &projects {
        let mut findings = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for package in &project.packages {
            let Some(entries) = ranges.get(package.name.as_str()) else {
                continue;
            };
            if !seen.insert((&package.name, &package.version)) {
                continue;
            }
            let version = node_semver::Version::parse(&package.version)?;
            for (advisory, range) in entries {
                if range.satisfies(&version) {
                    failed |= advisory.severity >= options.severity;
                    findings.push(Finding {
                        name: &package.name,
                        version: &package.version,
                        path: package.path(&project.packages),
                        advisory,
                    });
                }
            }
        }
        reports.push(Report {
            root: &project.root,
            packages: project.packages.len(),
            findings,
        });
    }
    if let Some(path) = &options.save {
        snapshot.save(path)?;
    }
    if options.json {
        #[derive(Serialize)]
        struct Summary<'a> {
            status: &'static str,
            checked_at: u64,
            #[serde(skip_serializing_if = "Option::is_none")]
            snapshot_age_seconds: Option<u64>,
            offline: bool,
            severity: Severity,
            production: bool,
            projects: Vec<Report<'a>>,
        }
        crate::json(&Summary {
            status: if failed { "failed" } else { "passed" },
            checked_at: snapshot.checked_at,
            snapshot_age_seconds: age,
            offline: options.offline.is_some(),
            severity: options.severity,
            production: options.production,
            projects: reports,
        })?;
    } else {
        if let Some(age) = age {
            println!(
                "Offline snapshot: {} (Unix seconds; {age}s old; not a live check)",
                snapshot.checked_at
            );
        }
        for report in reports {
            println!(
                "{}: {} locked packages, {} advisories",
                report.root.display(),
                report.packages,
                report.findings.len()
            );
            for finding in report.findings {
                let advisory = finding.advisory;
                println!(
                    "  {:?} {}@{}: {}",
                    advisory.severity, finding.name, finding.version, advisory.title
                );
                println!("    {}", finding.path.join(" -> "));
                println!(
                    "    affected: {}  {}",
                    advisory.vulnerable_versions, advisory.url
                );
            }
        }
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

pub(crate) fn run(
    options: &Options,
    home: &Path,
    cwd: &Path,
    preferred: Option<&str>,
) -> Result<ExitCode> {
    match check(options, home, cwd, preferred) {
        Ok(code) => Ok(code),
        Err(err) => {
            if options.json {
                crate::json(&serde_json::json!({"status":"error", "error":format!("{err:#}")}))?;
            } else {
                eprintln!("jsl: audit incomplete: {err:#}");
            }
            Ok(ExitCode::from(2))
        }
    }
}
