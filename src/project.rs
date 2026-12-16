use crate::workspace::Members;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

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
    members: Members,
    local_specs: Vec<(String, String)>,
    pub scripts: Value,
}

fn manifest(dir: &Path) -> Result<Value> {
    let path = dir.join("package.json");
    ensure!(path.is_file(), "not a regular manifest: {}", path.display());
    serde_json::from_slice(&fs::read(&path)?).with_context(|| format!("invalid {}", path.display()))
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

pub fn nearest(start: &Path) -> Option<&Path> {
    for dir in start.ancestors() {
        if dir.join("package.json").is_file() {
            return Some(dir);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    None
}

pub fn pin_root(start: &Path) -> Result<PathBuf> {
    if nearest(start).is_none() {
        return Ok(start.into());
    }
    let root = Project::find(start, None)?.root;
    ensure!(
        declared_runtime(&manifest(&root)?).is_none(),
        "package.json declares a runtime that would override .node-version"
    );
    Ok(root)
}

pub fn node_spec(dir: &Path, data: &Value) -> Result<Option<String>> {
    if let Some(spec) = declared_runtime(data) {
        return Ok(Some(spec.to_owned()));
    }
    for file in [".node-version", ".nvmrc"] {
        let path = dir.join(file);
        match fs::metadata(&path) {
            Ok(meta) => ensure!(
                meta.is_file() && meta.len() <= 4096,
                "expected a short version file: {}",
                path.display()
            ),
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
        match fs::read_to_string(path) {
            Ok(text) => {
                let value = text
                    .lines()
                    .map(|s| s.split('#').next().unwrap().trim())
                    .find(|s| !s.is_empty())
                    .with_context(|| format!("empty {file}"))?;
                return Ok(Some(value.to_owned()));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(data
        .pointer("/volta/node")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn manager(dir: &Path, data: &Value, preferred: Option<&str>) -> Result<String> {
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
    for &(file, name) in LOCKS {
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
        .map(|s| s.split('@').next().unwrap())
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

pub fn root_for(package: &Path) -> Result<PathBuf> {
    if package.join(".git").exists() {
        return Ok(package.into());
    }
    Ok(workspace_parent(package, &manifest(package)?)?
        .map_or(package, |(root, _, _)| root)
        .to_owned())
}

impl Project {
    pub fn find(start: &Path, preferred: Option<&str>) -> Result<Self> {
        let package = nearest(start).context("no package.json found; run `jsl init` first")?;
        let mut package_data = manifest(package)?;
        let parent = workspace_parent(package, &package_data)?;
        let (root, data, members) = match parent {
            Some((root, ref data, members)) => (root, data, members),
            None => (
                package,
                &package_data,
                Members::from_manifest(package, &package_data),
            ),
        };
        let mut node = None;
        for dir in root.ancestors() {
            node = node_spec(dir, if dir == root { data } else { &Value::Null })?;
            if node.is_some() || dir.join(".git").exists() {
                break;
            }
        }
        let node = node.or_else(|| {
            data.pointer("/engines/node")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let node_declared = node.is_some();
        let node = node.unwrap_or_else(|| "lts/*".into());
        let manager = manager(root, data, preferred)?;
        let local_specs = if manager == crate::native::NAME {
            crate::native::local::specs(data)
        } else {
            Vec::new()
        };
        Ok(Self {
            root: root.into(),
            package: package.into(),
            node,
            node_declared,
            manager,
            local_specs,
            members,
            scripts: package_data
                .get_mut("scripts")
                .map(Value::take)
                .unwrap_or_default(),
        })
    }

    pub fn locked(&self) -> bool {
        LOCKS.iter().any(|(file, _)| self.root.join(file).is_file())
    }

    pub fn script_names(&self) -> impl Iterator<Item = &str> {
        self.scripts
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(name, cmd)| !name.starts_with('-') && cmd.is_string())
            .map(|(name, _)| name.as_str())
    }

    pub fn script(&self, name: &str) -> Result<()> {
        if !name.starts_with('-') && self.scripts[name].is_string() {
            return Ok(());
        }
        let choices = self.script_summary();
        ensure!(
            !choices.is_empty(),
            "no scripts defined in {}",
            self.package.join("package.json").display()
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
        let mut inputs = vec![self.root.join("package.json")];
        self.members.manifests(&self.root, &mut inputs)?;
        for name in LOCKS.iter().map(|&(name, _)| name).chain([
            ".npmrc",
            ".yarnrc.yml",
            "pnpm-workspace.yaml",
            "bunfig.toml",
            ".pnpmfile.cjs",
        ]) {
            let path = self.root.join(name);
            if path.is_file() {
                inputs.push(path);
            }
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
        for input in [
            "NODE_ENV",
            "npm_config_production",
            "npm_config_omit",
            "YARN_NODE_LINKER",
        ] {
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
}
