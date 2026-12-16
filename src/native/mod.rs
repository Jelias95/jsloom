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

use anyhow::{Context, Result, ensure};
pub use install::sync;
pub use migrate::{export, migrate};
pub use publication::recover;
pub use resolve::outdated;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fmt::Write as _, fs, io::Write, path::Path, process::Command};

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

fn download_batch<'a>(
    dir: &Path,
    urls: impl ExactSizeIterator<Item = &'a str>,
    metadata: bool,
) -> Result<()> {
    let mut command = registry_client();
    command.current_dir(dir);
    if metadata {
        command.args(["--header", "Accept-Encoding: gzip"]);
    }
    if urls.len() > 1 {
        command.args(["--parallel", "--parallel-max", "48", "--fail-early"]);
    }
    for (i, url) in urls.enumerate() {
        ensure!(
            url.starts_with("https://registry.npmjs.org/"),
            "unsupported registry"
        );
        command.arg("--output").arg(i.to_string()).arg(url);
    }
    let status = command
        .status()
        .context("running curl for registry downloads")?;
    ensure!(status.success(), "registry download failed ({status})");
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
