use super::{
    DENO_CONFIG, DENO_LOCK, LOCKS, Members, Project, deno_config, deno_spec, manifest, select_deno,
};
use crate::platform;
use anyhow::{Context, Result, ensure};
use glob::{MatchOptions, Pattern};
use serde_json::{Map, Value};
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

struct Rule {
    pattern: Pattern,
    exclude: bool,
    base: PathBuf,
    depth: usize,
}

impl Rule {
    fn parse(text: &str) -> Result<Self> {
        let (exclude, path) = text.strip_prefix('!').map_or((false, text), |p| (true, p));
        let path = path.trim_start_matches("./").trim_end_matches('/');
        ensure!(
            !path.is_empty()
                && !path.contains(['\\', ':'])
                && path
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".." | ".git" | "node_modules")),
            "invalid Deno workspace member: {text}"
        );
        let base = path
            .split('/')
            .take_while(|p| !p.contains(['*', '?', '[']))
            .collect::<PathBuf>();
        let depth = if path.split('/').any(|part| part == "**") {
            usize::MAX
        } else {
            path.split('/').count() - base.components().count()
        };
        // Match at directory boundaries, including the final directory of a recursive glob.
        let pattern = Pattern::new(&format!("{path}/"))?;
        Ok(Self {
            pattern,
            exclude,
            base,
            depth,
        })
    }

    fn matches(&self, path: &Path) -> bool {
        self.pattern.matches_path_with(
            path,
            MatchOptions {
                require_literal_separator: true,
                ..MatchOptions::new()
            },
        )
    }
}

pub(super) struct Workspace {
    pub lock: Option<PathBuf>,
    import_map: Option<PathBuf>,
    includes: Vec<Rule>,
    excludes: Vec<Rule>,
}

fn local_path(root: &Path, name: &str) -> Result<PathBuf> {
    let path = Path::new(name);
    ensure!(
        !name.is_empty()
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
        "expected a project-relative Deno path: {name}"
    );
    let mut result = root.to_owned();
    for part in path.components() {
        result.push(part);
        if let Ok(meta) = result.symlink_metadata() {
            ensure!(
                meta.is_file() || platform::directory(&meta),
                "invalid Deno input: {}",
                result.display()
            );
        }
    }
    Ok(result)
}

impl Workspace {
    fn parse(root: &Path, config: &Value) -> Result<Self> {
        let lock = &config["lock"];
        let lock = if lock == false {
            None
        } else {
            let path = lock
                .as_str()
                .or_else(|| lock["path"].as_str())
                .unwrap_or(DENO_LOCK);
            Some(local_path(root, path)?)
        };
        let import_map = config["importMap"]
            .as_str()
            .filter(|p| !p.contains("://"))
            .map(|p| local_path(root, p))
            .transpose()?;
        let mut includes = Vec::new();
        let mut excludes = Vec::new();
        if let Some(workspace) = config.get("workspace") {
            for member in workspace
                .get("members")
                .unwrap_or(workspace)
                .as_array()
                .context("expected Deno workspace members")?
            {
                let rule = Rule::parse(member.as_str().context("expected a Deno member path")?)?;
                if rule.exclude {
                    excludes.push(rule);
                } else {
                    includes.push(rule);
                }
            }
        }
        Ok(Self {
            lock,
            import_map,
            includes,
            excludes,
        })
    }

    fn includes(&self, relative: &Path) -> bool {
        let dir = relative.join("");
        self.includes.iter().any(|rule| rule.matches(&dir))
            && !self.excludes.iter().any(|rule| rule.matches(&dir))
    }

    pub fn inputs(&self, root: &Path, inputs: &mut Vec<PathBuf>) -> Result<()> {
        let mut add = |dir: &Path| {
            for name in
                DENO_CONFIG
                    .iter()
                    .copied()
                    .chain(["package.json", "import_map.json", ".npmrc"])
            {
                let path = dir.join(name);
                if path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    inputs.push(path);
                }
            }
        };
        add(root);
        for rule in &self.includes {
            let mut base = root.to_owned();
            let reachable = rule.base.iter().all(|part| {
                base.push(part);
                base.symlink_metadata()
                    .is_ok_and(|m| platform::directory(&m))
                    && !base.join(".git").exists()
            });
            if !reachable {
                continue;
            }
            if rule.depth == 0 && self.excludes.is_empty() {
                add(&base);
                continue;
            }
            for entry in WalkDir::new(&base)
                .max_depth(rule.depth)
                .into_iter()
                .filter_entry(|entry| {
                    entry.depth() == 0
                        || (entry.file_type().is_dir()
                            && !matches!(
                                entry.file_name().to_str(),
                                Some(".git" | "node_modules" | ".worktrees")
                            )
                            && !entry.path().join(".git").exists()
                            && (!cfg!(windows)
                                || entry.metadata().is_ok_and(|m| platform::directory(&m))))
                })
            {
                let entry = entry?;
                let path = entry.path();
                if path == root {
                    continue;
                }
                let dir = path.strip_prefix(root)?.join("");
                if rule.matches(&dir)
                    && !self.excludes.iter().any(|excluded| excluded.matches(&dir))
                {
                    add(path);
                }
            }
        }
        for path in self.lock.iter().chain(&self.import_map) {
            if path.is_file() {
                inputs.push(path.clone());
            }
        }
        inputs.sort_unstable();
        inputs.dedup();
        Ok(())
    }
}

fn tasks(out: &mut Map<String, Value>, package: Option<&mut Value>, config: Option<&mut Value>) {
    for (source, key) in [(package, "scripts"), (config, "tasks")] {
        if let Some(Value::Object(map)) = source.and_then(|data| data.get_mut(key)) {
            out.append(map);
        }
    }
}

fn parent<'a>(
    package: &'a Path,
    preferred: Option<&str>,
    scripts: &mut Map<String, Value>,
) -> Result<Option<(&'a Path, Workspace)>> {
    for dir in package.ancestors().skip(1) {
        if let Some(mut config) = deno_config(dir)?
            && config.get("workspace").is_some()
        {
            let workspace = Workspace::parse(dir, &config)?;
            if !workspace.includes(package.strip_prefix(dir)?) {
                break;
            }
            let mut data = dir
                .join("package.json")
                .is_file()
                .then(|| manifest(dir))
                .transpose()?;
            if select_deno(dir, data.as_ref(), &config, preferred)? {
                tasks(scripts, data.as_mut(), Some(&mut config));
                return Ok(Some((dir, workspace)));
            }
            break;
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    Ok(None)
}

pub(super) fn resolve(
    package: &Path,
    data: &mut Option<Value>,
    preferred: Option<&str>,
) -> Result<Option<Project>> {
    let mut config = deno_config(package)?;
    let mut scripts = Map::new();
    let parent = if preferred.is_none_or(|p| p == "deno")
        && !package.join(".git").exists()
        && !config
            .as_ref()
            .is_some_and(|c| c.get("workspace").is_some())
        && !data
            .as_ref()
            .is_some_and(|p| p.get("packageManager").is_some())
        && !LOCKS.iter().any(|(name, _)| package.join(name).is_file())
    {
        parent(package, preferred, &mut scripts)?
    } else {
        None
    };
    let (root, workspace) = match parent {
        Some(found) => found,
        None => {
            let Some(local) = &config else {
                return Ok(None);
            };
            if !select_deno(package, data.as_ref(), local, preferred)? {
                return Ok(None);
            }
            (package, Workspace::parse(package, local)?)
        }
    };
    tasks(&mut scripts, data.as_mut(), config.as_mut());
    Ok(Some(Project {
        root: root.into(),
        package: package.into(),
        node: "none".into(),
        node_declared: false,
        manager: deno_spec(root)?,
        deno: Some(workspace),
        members: Members::Single,
        local_specs: Vec::new(),
        scripts: Value::Object(scripts),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn recursive_members_exclude_unlisted_packages_and_nested_checkouts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("deno.json"),
            r#"{"workspace":{"members":["./pkg/**","!pkg/skip"]}}"#,
        )?;
        let member = root.join("pkg/libs/common");
        let skipped = root.join("pkg/skip");
        let tree = root.join("pkg/other");
        for dir in [&member, &skipped, &tree] {
            fs::create_dir_all(dir)?;
            fs::write(dir.join("deno.json"), "{}")?;
        }
        fs::write(tree.join(".git"), "gitdir: elsewhere")?;
        let p = Project::find(&member, None)?;
        assert_eq!(p.root, root);
        assert_eq!(Project::find(&skipped, None)?.root, skipped);
        assert_eq!(Project::find(&tree, None)?.root, tree);
        let stamp = || p.stamp("none", "deno@2");
        let before = stamp()?;
        for dir in [&skipped, &tree] {
            fs::write(dir.join("deno.json"), r#"{"version":"1.2.3"}"#)?;
        }
        assert_eq!(before, stamp()?);
        fs::write(member.join("package.json"), "{}")?;
        assert_ne!(before, stamp()?);
        Ok(())
    }

    #[test]
    fn custom_lock_and_import_map_are_workspace_inputs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let config = root.join("deno.json");
        fs::write(
            &config,
            r#"{"lock":{"path":"deps.lock"},"importMap":"./imports.json"}"#,
        )?;
        fs::write(root.join("deno.lock"), "{}")?;
        let p = Project::find(root, None)?;
        assert!(!p.locked());
        let stamp = || p.stamp("none", "deno@2");
        let original = stamp()?;
        fs::write(root.join("deps.lock"), "{}")?;
        assert!(p.locked());
        let locked = stamp()?;
        assert_ne!(original, locked);
        fs::write(root.join("imports.json"), "{}")?;
        assert_ne!(locked, stamp()?);
        fs::write(&config, r#"{"lock":false}"#)?;
        assert!(!Project::find(root, None)?.locked());
        fs::write(&config, r#"{"lock":"../deno.lock"}"#)?;
        assert!(Project::find(root, None).is_err());
        Ok(())
    }
}
