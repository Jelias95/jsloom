mod jsonc;

use crate::workspace::Members;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub const DENO_LOCK: &str = "deno.lock";
const DENO_CONFIG: &[&str] = &["deno.json", "deno.jsonc"];
const MAX_CONFIG: u64 = 1 << 20;
const DENO_DEFAULT: &str = "deno@2";
const BUN_DEFAULT: &str = "bun@1";

pub const LOCKS: &[(&str, &str)] = &[
    (crate::native::LOCK, crate::native::NAME),
    ("npm-shrinkwrap.json", "npm"),
    ("package-lock.json", "npm"),
    ("pnpm-lock.yaml", "pnpm"),
    ("yarn.lock", "yarn"),
    ("bun.lock", "bun"),
    ("bun.lockb", "bun"),
];

#[derive(Clone, Copy)]
pub enum Edit<'a> {
    Add { packages: &'a [String], dev: bool },
    Remove(&'a [String]),
}

#[derive(Default)]
pub struct Install<'a> {
    pub edit: Option<Edit<'a>>,
    pub locked: bool,
    pub offline: bool,
    pub hardlink: bool,
    pub allow_build: &'a [String],
}

pub struct Project {
    pub root: PathBuf,
    pub package: PathBuf,
    pub node: String,
    pub node_declared: bool,
    pub manager: String,
    deno: bool,
    members: Members,
    local_specs: Vec<(String, String)>,
    pub scripts: Value,
}

/// A directory JSLoom can open: a Node package or a Deno configuration.
pub fn has_manifest(dir: &Path) -> bool {
    dir.join("package.json").is_file() || DENO_CONFIG.iter().any(|name| dir.join(name).is_file())
}

fn manifest(dir: &Path) -> Result<Value> {
    let path = dir.join("package.json");
    ensure!(path.is_file(), "not a regular manifest: {}", path.display());
    serde_json::from_slice(&fs::read(&path)?).with_context(|| format!("invalid {}", path.display()))
}

fn deno_config(dir: &Path) -> Result<Option<Value>> {
    for name in DENO_CONFIG {
        let path = dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                ensure!(
                    meta.is_file() && meta.len() <= MAX_CONFIG,
                    "expected a regular Deno configuration: {}",
                    path.display()
                );
                return Ok(Some(
                    jsonc::parse(&mut fs::read(&path)?)
                        .with_context(|| format!("invalid {}", path.display()))?,
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(None)
}

fn workspace(dir: &Path, data: &Value) -> bool {
    data.get("workspaces").is_some() || dir.join("pnpm-workspace.yaml").is_file()
}

fn declared_runtime(data: &Value) -> Option<&str> {
    for key in ["/devEngines/runtime", "/engines/runtime"] {
        if let Some(decl) = data.pointer(key) {
            for runtime in decl
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(std::slice::from_ref(decl))
            {
                if runtime["name"] == "node"
                    && let Some(spec) = runtime["version"].as_str()
                {
                    return Some(spec);
                }
            }
        }
    }
    None
}

/// Nearest directory from `start` that JSLoom can open. Stops at the checkout
/// boundary so a worktree never inherits its parent's project.
pub fn nearest(start: &Path) -> Option<&Path> {
    for dir in start.ancestors() {
        if has_manifest(dir) {
            return Some(dir);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    None
}

fn read_pin(dir: &Path, file: &str) -> Result<Option<String>> {
    let path = dir.join(file);
    match fs::metadata(&path) {
        Ok(meta) => ensure!(
            meta.is_file() && meta.len() <= 4096,
            "expected a short version file: {}",
            path.display()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let text = fs::read_to_string(&path)?;
    let value = text
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .find(|line| !line.is_empty())
        .with_context(|| format!("empty {file}"))?;
    Ok(Some(value.to_owned()))
}

// dvm writes `.dvmrc` as `deno_version=2.1.4`, while `setup-deno` and the
// editor extensions expect a bare version in `.deno-version`.
fn dvm_pin(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        let value = match line.split_once('=') {
            Some((key, value)) if matches!(key.trim(), "deno" | "deno_version") => value.trim(),
            None if !line.is_empty() => line,
            _ => continue,
        };
        let value = value.strip_prefix('v').unwrap_or(value).trim();
        if !value.is_empty() {
            return Some(value.to_owned());
        }
    }
    None
}

pub fn runtime_spec(dir: &Path, name: &str) -> Result<String> {
    if name == "bun" {
        return bun_spec(dir, &Value::Null);
    }
    deno_spec(dir)
}

fn deno_spec(dir: &Path) -> Result<String> {
    let value = match read_pin(dir, ".deno-version")? {
        Some(version) => version,
        None => match read_pin(dir, ".dvmrc")? {
            Some(text) => dvm_pin(&text)
                .with_context(|| format!("no Deno version in {}", dir.join(".dvmrc").display()))?,
            None => return Ok(DENO_DEFAULT.into()),
        },
    };
    let value = value.strip_prefix('v').unwrap_or(&value);
    Ok(format!("deno@{value}"))
}

pub fn check_bun_pin(dir: &Path, version: &str) -> Result<()> {
    let data = manifest(dir)?;
    if let Some(pin) = data["packageManager"].as_str() {
        verify_bun_pin(pin, version)?;
    }
    Ok(())
}

fn verify_bun_pin(pin: &str, version: &str) -> Result<()> {
    let pinned = pin.strip_prefix("bun@").context("expected bun@version")?;
    ensure!(
        pinned.split('+').next() == Some(version),
        "conflicting Bun pins: packageManager={pin:?}, .bun-version={version:?}"
    );
    Ok(())
}

fn bun_spec(dir: &Path, data: &Value) -> Result<String> {
    let pin = data
        .get("packageManager")
        .and_then(Value::as_str)
        .filter(|spec| spec.split('@').next() == Some("bun"));
    let Some(file) = read_pin(dir, ".bun-version")? else {
        return Ok(pin.unwrap_or(BUN_DEFAULT).into());
    };
    let version = file.trim().trim_start_matches('v');
    match pin {
        Some(spec) => {
            verify_bun_pin(spec, version)?;
            Ok(spec.to_owned())
        }
        None => Ok(format!("bun@{version}")),
    }
}

pub fn pin_root(start: &Path) -> Result<PathBuf> {
    if nearest(start).is_none() {
        return Ok(start.into());
    }
    let project = Project::find(start, None)?;
    ensure!(
        !project.is_deno(),
        "Deno projects pin their runtime with `jsl pin deno@<version>`"
    );
    ensure!(
        declared_runtime(&manifest(&project.root)?).is_none(),
        "package.json declares a runtime that would override .node-version"
    );
    Ok(project.root)
}

pub fn node_spec(dir: &Path, data: &Value) -> Result<Option<String>> {
    if let Some(spec) = declared_runtime(data) {
        return Ok(Some(spec.to_owned()));
    }
    for file in [".node-version", ".nvmrc"] {
        if let Some(version) = read_pin(dir, file)? {
            return Ok(Some(version));
        }
    }
    Ok(data
        .pointer("/volta/node")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn select_deno(
    dir: &Path,
    data: Option<&Value>,
    config: &Value,
    preferred: Option<&str>,
) -> Result<bool> {
    let pinned = LOCKS.iter().any(|(name, _)| dir.join(name).is_file())
        || data.is_some_and(|p| p.get("packageManager").is_some());
    if data.is_none() || preferred == Some("deno") {
        ensure!(
            !pinned && preferred.is_none_or(|p| p == "deno"),
            "conflicting manager or lockfile in Deno project"
        );
        return Ok(true);
    }
    let has_entries = |value: &Value| value.as_object().is_some_and(|map| !map.is_empty());
    Ok(preferred.is_none()
        && !pinned
        && !data.is_some_and(|p| has_entries(&p["scripts"]))
        && (has_entries(&config["tasks"]) || dir.join(DENO_LOCK).is_file()))
}

fn node_manager(dir: &Path, data: &Value, preferred: Option<&str>) -> Result<String> {
    let lock = dir.join(crate::native::LOCK);
    if lock.try_exists()? || lock.is_symlink() {
        ensure!(
            lock.symlink_metadata()?.is_file(),
            "jsloom.lock must be a regular file"
        );
        ensure!(
            preferred.is_none_or(|p| p == crate::native::NAME),
            "jsloom.lock selects native mode; use jsl migrate --rollback to restore the original manager"
        );
        return Ok(crate::native::NAME.into());
    }
    ensure!(
        preferred != Some(crate::native::NAME),
        "no jsloom.lock; use jsl migrate or jsl init --native"
    );
    let mut locked = None;
    for &(file, name) in LOCKS.iter().skip(1) {
        if dir.join(file).is_file() {
            ensure!(
                locked.is_none_or(|x| x == name),
                "conflicting lockfiles in {}",
                dir.display()
            );
            locked = Some(name);
        }
    }
    let pin = data.get("packageManager").and_then(Value::as_str);
    let name = pin
        .map(|s| s.split('@').next().unwrap_or_default())
        .or(locked)
        .or(preferred)
        .unwrap_or(if dir.join("pnpm-workspace.yaml").is_file() {
            "pnpm"
        } else {
            "npm"
        });
    ensure!(
        locked.is_none_or(|x| x == name) && preferred.is_none_or(|x| x == name),
        "package manager conflict: packageManager={pin:?}, lockfile={locked:?}, requested={preferred:?}"
    );
    ensure!(
        matches!(name, "npm" | "pnpm" | "yarn" | "bun"),
        "unknown package manager {name}"
    );
    if name == "bun" {
        return bun_spec(dir, data);
    }
    if let Some(spec) = pin {
        return Ok(spec.to_owned());
    }
    let modern_yarn = name == "yarn"
        && (dir.join(".yarnrc.yml").is_file()
            || (locked.is_some()
                && fs::read_to_string(dir.join("yarn.lock"))?.contains("__metadata:")));
    Ok(crate::manager::default_spec(name, modern_yarn).into())
}

// Stop at a checkout boundary, even in a .worktrees directory nested
// inside another workspace with its own lockfile.
fn workspace_parent<'a>(
    package: &'a Path,
    data: &Value,
) -> Result<Option<(&'a Path, Value, Members)>> {
    if workspace(package, data)
        || package.join(".git").exists()
        || LOCKS.iter().any(|(file, _)| package.join(file).is_file())
    {
        return Ok(None);
    }
    for dir in package.ancestors().skip(1) {
        if dir.join("package.json").is_file() {
            let parent = manifest(dir)?;
            if workspace(dir, &parent) {
                let members = Members::from_manifest(dir, &parent);
                if members.includes(package.strip_prefix(dir)?) {
                    return Ok(Some((dir, parent, members)));
                }
            }
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    Ok(None)
}

/// Workspace root for a package directory. A Deno configuration makes the
/// directory its own root: Deno has no workspace member syntax JSLoom reads,
/// and its `deno.lock` never belongs to the parent's installer.
pub fn root_for(package: &Path) -> Result<PathBuf> {
    if !package.join("package.json").is_file()
        || DENO_CONFIG.iter().any(|name| package.join(name).is_file())
        || package.join(".git").exists()
    {
        return Ok(package.into());
    }
    Ok(workspace_parent(package, &manifest(package)?)?
        .map_or(package, |(root, _, _)| root)
        .to_owned())
}

impl Project {
    pub fn find(start: &Path, preferred: Option<&str>) -> Result<Self> {
        let package =
            nearest(start).context("no package.json or deno.json found; run `jsl init` first")?;
        let data = package
            .join("package.json")
            .is_file()
            .then(|| manifest(package))
            .transpose()?;
        if let Some(mut config) = deno_config(package)?
            && select_deno(package, data.as_ref(), &config, preferred)?
        {
            return Ok(Self {
                root: package.into(),
                package: package.into(),
                node: "none".into(),
                node_declared: false,
                manager: deno_spec(package)?,
                deno: true,
                members: Members::Single,
                local_specs: Vec::new(),
                scripts: config.get_mut("tasks").map(Value::take).unwrap_or_default(),
            });
        }
        ensure!(
            preferred != Some("deno"),
            "expected deno.json or deno.jsonc"
        );
        let mut package_data = data.context("missing package.json")?;
        let parent = workspace_parent(package, &package_data)?;
        let (root, data, members) = match parent {
            Some((root, ref data, members)) => (root, data, members),
            None => (
                package,
                &package_data,
                Members::from_manifest(package, &package_data),
            ),
        };
        let manager = node_manager(root, data, preferred)?;
        let declared = node_requirement(root, data)?;
        let node_declared = declared.is_some();
        let node = declared.unwrap_or_else(|| {
            if manager.starts_with("bun@") {
                "none".into()
            } else {
                "lts/*".into()
            }
        });
        let local_specs = if manager == crate::native::NAME {
            crate::native::local::specs(data)
        } else {
            Vec::new()
        };
        let scripts = package_data
            .get_mut("scripts")
            .map(Value::take)
            .unwrap_or_default();
        Ok(Self {
            root: root.into(),
            package: package.into(),
            node,
            node_declared,
            manager,
            deno: false,
            members,
            local_specs,
            scripts,
        })
    }

    pub fn is_deno(&self) -> bool {
        self.deno
    }

    pub fn runtime(&self) -> &'static str {
        if self.deno {
            "deno"
        } else if self.manager.starts_with("bun@") && !self.node_declared {
            "bun"
        } else {
            "node"
        }
    }

    pub fn locked(&self) -> bool {
        if self.deno {
            return self.root.join(DENO_LOCK).is_file();
        }
        LOCKS.iter().any(|(file, _)| self.root.join(file).is_file())
    }

    fn runnable(&self, name: &str, task: &Value) -> bool {
        !name.starts_with('-')
            && (task.is_string()
                || (self.deno && (task["command"].is_string() || task["dependencies"].is_array())))
    }

    pub fn script_names(&self) -> impl Iterator<Item = &str> {
        self.scripts
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(name, cmd)| self.runnable(name, cmd))
            .map(|(name, _)| name.as_str())
    }

    pub fn script(&self, name: &str) -> Result<()> {
        if self.runnable(name, &self.scripts[name]) {
            return Ok(());
        }
        let choices = self.script_summary();
        ensure!(
            !choices.is_empty(),
            "no scripts or tasks defined in {}",
            self.package.display()
        );
        bail!(
            "no script {name:?} in {}; available: {choices}",
            self.package.display()
        )
    }

    pub fn script_summary(&self) -> String {
        let mut names = self.script_names();
        let mut choices = String::new();
        for script in names.by_ref().take(8) {
            if !choices.is_empty() {
                choices.push_str(", ");
            }
            choices.extend(script.escape_default());
        }
        if names.next().is_some() {
            choices.push_str(", ... (list all with `jsl run`)");
        }
        choices
    }

    // Hash content, not mtimes: worktrees and branch switches can preserve timestamps.
    pub fn stamp(&self, node: &str, manager: &str) -> Result<String> {
        let mut hash = Sha256::new();
        hash.update(self.node.as_bytes());
        hash.update([0]);
        let mut inputs = Vec::new();
        let include = |name: &str| {
            let path = self.root.join(name);
            path.is_file().then_some(path)
        };
        if self.deno {
            inputs.extend(
                DENO_CONFIG
                    .iter()
                    .copied()
                    .chain([
                        DENO_LOCK,
                        "import_map.json",
                        "package.json",
                        ".deno-version",
                        ".dvmrc",
                    ])
                    .filter_map(include),
            );
        } else {
            inputs.push(self.root.join("package.json"));
            self.members.manifests(&self.root, &mut inputs)?;
            inputs.extend(
                LOCKS
                    .iter()
                    .map(|&(name, _)| name)
                    .chain([
                        ".npmrc",
                        ".yarnrc.yml",
                        "pnpm-workspace.yaml",
                        "bunfig.toml",
                        ".pnpmfile.cjs",
                        ".bun-version",
                    ])
                    .filter_map(include),
            );
        }
        for path in inputs {
            let mut file =
                fs::File::open(&path).with_context(|| format!("reading {}", path.display()))?;
            hash.update(path.as_os_str().as_encoded_bytes());
            hash.update([0]);
            hash.update(file.metadata()?.len().to_le_bytes());
            io::copy(&mut file, &mut hash)?;
        }
        for (name, spec) in &self.local_specs {
            crate::native::local::stamp(&mut hash, &self.root, name, spec);
        }
        // Deno downloads modules into DENO_DIR, so a different cache is a
        // different installation state for the same sources.
        let env: &[&str] = if self.deno {
            &["DENO_DIR"]
        } else {
            &[
                "NODE_ENV",
                "npm_config_production",
                "npm_config_omit",
                "YARN_NODE_LINKER",
            ]
        };
        for input in env {
            hash.update([0]);
            hash.update(
                std::env::var_os(input)
                    .unwrap_or_default()
                    .as_encoded_bytes(),
            );
        }
        Ok(format!("{node}:{manager}:{:x}", hash.finalize()))
    }
}

fn node_requirement(root: &Path, data: &Value) -> Result<Option<String>> {
    for dir in root.ancestors() {
        let spec = node_spec(dir, if dir == root { data } else { &Value::Null })?;
        if spec.is_some() {
            return Ok(spec);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    Ok(data
        .pointer("/engines/node")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_scripts_use_workspace_lock_and_invalidate_on_member_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let member = root.join("apps/demo");
        fs::create_dir_all(&member)?;
        fs::write(
            root.join("package.json"),
            r#"{"workspaces":["apps/*"],"engines":{"node":">=18"}}"#,
        )?;
        fs::write(root.join(".nvmrc"), "22 # app\n")?;
        fs::write(root.join("pnpm-lock.yaml"), "")?;
        fs::write(member.join("package.json"), "{}")?;
        let p = Project::find(&member, None)?;
        assert_eq!(p.root, root);
        assert_eq!(p.package, member);
        assert_eq!(p.node, "22");
        assert!(p.manager.starts_with("pnpm@"));
        let stamp = p.stamp("22", "pnpm")?;
        fs::write(
            member.join("package.json"),
            r#"{"dependencies":{"foo":"1"}}"#,
        )?;
        assert_ne!(stamp, p.stamp("22", "pnpm")?);
        Ok(())
    }

    #[test]
    fn conflicting_managers_are_not_silently_migrated() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join("package.json"),
            r#"{"packageManager":"pnpm@10.0.0"}"#,
        )?;
        fs::write(dir.path().join("package-lock.json"), "{}")?;
        assert!(Project::find(dir.path(), None).is_err());
        Ok(())
    }

    #[test]
    fn mixed_project_never_overrides_an_existing_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("deno.json"),
            r#"{"tasks":{"all":{"dependencies":["test"]},"test":"deno test"}}"#,
        )?;
        fs::write(root.join(".dvmrc"), "deno_version=2.1.0")?;
        fs::write(root.join(".deno-version"), "2.9.9")?;
        let deno = Project::find(root, None)?;
        assert_eq!(deno.manager, "deno@2.9.9");
        assert_eq!(deno.script_names().collect::<Vec<_>>(), ["all", "test"]);
        fs::write(root.join("package.json"), "{}")?;
        fs::write(root.join("package-lock.json"), "{}")?;
        let node = Project::find(root, None)?;
        assert_eq!(node.manager, "npm");
        assert!(node.script("all").is_err());
        assert!(Project::find(root, Some("deno")).is_err());
        Ok(())
    }

    #[test]
    fn bun_pin_keeps_package_manager_checksum() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("package.json"),
            r#"{"packageManager":"bun@1.4.5+sha512.abc"}"#,
        )?;
        fs::write(root.join(".bun-version"), "1.4.5")?;
        assert_eq!(Project::find(root, None)?.manager, "bun@1.4.5+sha512.abc");
        fs::write(root.join(".bun-version"), "1.4.4")?;
        assert!(Project::find(root, None).is_err());
        Ok(())
    }
}
