mod bun;
mod graph;
mod hooks;
mod install;
pub(crate) mod local;
mod migrate;
mod pnpm;
pub(crate) mod prepare;
mod publication;
mod resolve;
mod store;
#[cfg(test)]
mod tests;
mod yarn;

use crate::{manager, node::Node, project::Project};
use anyhow::{Context, Result, ensure};
pub use install::sync;
pub use migrate::{export, migrate};
pub use publication::recover;
pub use resolve::outdated;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap, env, ffi::OsString, fmt::Write as _, fs, io::Write, path::Path,
    process::Command,
};

pub const NAME: &str = "jsloom";
pub const LOCK: &str = "jsloom.lock";
const MANIFEST: &str = "package.json";
type Packages = BTreeMap<String, Value>;

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Lock {
    format: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    packages: Packages,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Origin {
    file: String,
    sha256: String,
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    out
}

fn registry_client() -> Command {
    let mut command = Command::new("curl");
    command.args([
        "-q",
        "--proto",
        "=https",
        "--fail",
        "--silent",
        "--show-error",
        "--globoff",
        "--max-time",
        "120",
        "--max-filesize",
        "134217728",
        "--header",
        "Accept: application/vnd.npm.install-v1+json",
    ]);
    command
}

fn fetch(url: &str, dest: &Path) -> Result<()> {
    ensure!(
        url.starts_with("https://registry.npmjs.org/"),
        "unsupported registry"
    );
    let status = registry_client()
        .arg("--output")
        .arg(dest)
        .arg(url)
        .status()?;
    ensure!(status.success(), "failed to fetch {url}");
    Ok(())
}

fn read(root: &Path, file: &str) -> Result<Vec<u8>> {
    let path = root.join(file);
    ensure!(
        path.symlink_metadata()
            .with_context(|| format!("opening {file}"))?
            .is_file(),
        "{file} must be a regular file"
    );
    Ok(fs::read(path)?)
}

fn manifest(root: &Path) -> Result<Value> {
    for config in [
        ".npmrc",
        ".pnpmfile.cjs",
        "pnpm-workspace.yaml",
        "bunfig.toml",
        ".yarnrc",
        ".yarnrc.yml",
        ".npm-extension.json",
        ".npm-extension.yaml",
        "binding.gyp",
    ] {
        ensure!(
            !root.join(config).try_exists()?,
            "cannot translate {config}; use compatibility mode"
        );
    }
    let data: Value = serde_json::from_slice(&read(root, MANIFEST)?)?;
    for event in ["prepare", "preprepare", "postprepare", "prepublish"] {
        ensure!(
            data["scripts"].get(event).is_none(),
            "{event} requires compatibility mode"
        );
    }
    Ok(data)
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().context("missing project directory")?)?;
    tmp.write_all(bytes)?;
    tmp.persist_noclobber(path)?;
    Ok(())
}

fn read_lock(root: &Path) -> Result<Lock> {
    let lock: Lock = serde_json::from_slice(&read(root, LOCK)?).context("invalid jsloom.lock")?;
    ensure!(lock.format == 1, "unsupported jsloom.lock format");
    Ok(lock)
}

fn load(root: &Path) -> Result<Lock> {
    let lock = read_lock(root)?;
    graph::validate(&manifest(root)?, &lock.packages)?;
    Ok(lock)
}

pub fn init(root: &Path, data: &Value) -> Result<()> {
    ensure!(
        !crate::project::LOCKS
            .iter()
            .any(|(file, _)| root.join(file).exists()),
        "existing lockfile; refusing native initialization"
    );
    let lock = Lock {
        format: 1,
        origin: None,
        packages: resolve::update(root, data, &Packages::new())?,
    };
    let path = root.join(LOCK);
    write_new(&path, &encode(&lock)?)?;
    if let Err(error) = write_new(&root.join(MANIFEST), &encode(data)?) {
        fs::remove_file(path)?;
        return Err(error);
    }
    println!("Initialized {} (JSLoom)", root.display());
    Ok(())
}

#[cfg(windows)]
pub fn run(
    home: &Path,
    node: &Node,
    project: &Project,
    script: &str,
    args: &[OsString],
) -> Result<Command> {
    let mut cmd = manager::command(home, node, &node.bin, "npm")?;
    cmd.current_dir(&project.package)
        .env("INIT_CWD", env::current_dir()?)
        .args(["run", script, "--"])
        .args(args);
    Ok(cmd)
}

#[cfg(unix)]
pub fn run(
    home: &Path,
    node: &Node,
    project: &Project,
    script: &str,
    args: &[OsString],
) -> Result<Command> {
    let mut cmd = manager::command(
        home,
        node,
        &project.root.join("node_modules/.bin"),
        "/bin/sh",
    )?;
    let body = project.scripts[script].as_str().context("missing script")?;
    cmd.current_dir(&project.package)
        .env("npm_package_json", project.package.join(MANIFEST))
        .env("INIT_CWD", env::current_dir()?);
    let pre = format!("pre{script}");
    let post = format!("post{script}");
    if !project.scripts[&pre].is_string() && !project.scripts[&post].is_string() {
        cmd.env("npm_lifecycle_script", body)
            .env("npm_lifecycle_event", script)
            .arg("-c");
        if args.is_empty() {
            cmd.arg(body);
        } else {
            cmd.arg(format!("{body} \"$@\""));
        }
        cmd.arg("jsl").args(args);
        return Ok(cmd);
    }
    let mut line = String::new();
    for event in [pre.as_str(), script, post.as_str()] {
        let Some(text) = project.scripts[event].as_str() else {
            continue;
        };
        if !line.is_empty() {
            line.push_str(" && ");
        }
        let quote = |s: &str| s.replace('\'', "'\\''");
        write!(
            line,
            "npm_lifecycle_event='{}' npm_lifecycle_script='{}' /bin/sh -c '{}{}' jsl",
            quote(event),
            quote(text),
            quote(text),
            if event == script && !args.is_empty() {
                " \"$@\""
            } else {
                ""
            }
        )?;
        if event == script && !args.is_empty() {
            line.push_str(" \"$@\"");
        }
    }
    cmd.args(["-c", &line, "jsl"]).args(args);
    Ok(cmd)
}
