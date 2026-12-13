use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

// Common workspace declarations can be expanded by visiting only their
// package directories. Complex globs retain the conservative full walk.
#[derive(Default)]
pub enum Members {
    #[default]
    Single,
    Direct(Vec<String>),
    Recursive,
}

#[derive(Deserialize)]
struct Pnpm {
    packages: Vec<String>,
}

impl Members {
    pub fn from_manifest(root: &Path, data: &Value) -> Self {
        let mut patterns = Vec::new();
        if let Some(workspaces) = data.get("workspaces") {
            let Some(values) = workspaces.get("packages").unwrap_or(workspaces).as_array() else {
                return Self::Recursive;
            };
            for value in values {
                let Some(pattern) = value.as_str() else {
                    return Self::Recursive;
                };
                patterns.push(pattern.to_owned());
            }
        }
        let config = root.join("pnpm-workspace.yaml");
        if config.is_file() {
            let Some(pnpm) = fs::read(config)
                .ok()
                .and_then(|bytes| serde_yaml_ng::from_slice::<Pnpm>(&bytes).ok())
            else {
                return Self::Recursive;
            };
            patterns.extend(pnpm.packages);
        }
        if patterns.is_empty() {
            return Self::Single;
        }
        for pattern in &patterns {
            if pattern.starts_with('/')
                || (cfg!(windows) && pattern.contains(':'))
                || pattern.split('/').count() > 64
                || pattern.split('/').any(|part| {
                    part == ".."
                        || (part != "*"
                            && part.contains(['*', '?', '!', '[', ']', '{', '}', '(', ')', '\\']))
                })
            {
                return Self::Recursive;
            }
        }
        Self::Direct(patterns)
    }

    pub fn includes(&self, relative: &Path) -> bool {
        match self {
            Self::Single => false,
            Self::Recursive => true,
            Self::Direct(patterns) => patterns.iter().any(|pattern| {
                let mut path = relative.iter();
                pattern
                    .split('/')
                    .filter(|part| !matches!(*part, "" | "."))
                    .all(|part| path.next().is_some_and(|name| part == "*" || name == part))
                    && path.next().is_none()
            }),
        }
    }

    pub fn manifests(&self, root: &Path, inputs: &mut Vec<PathBuf>) -> Result<()> {
        let start = inputs.len();
        match self {
            Self::Single => return Ok(()),
            Self::Direct(patterns) => {
                for pattern in patterns {
                    let mut path = root.to_owned();
                    let parts = pattern
                        .split('/')
                        .filter(|part| !matches!(*part, "" | "."))
                        .collect::<Vec<_>>();
                    if !parts.is_empty() {
                        expand(&mut path, &parts, inputs)?;
                    }
                }
            }
            Self::Recursive => {
                for entry in WalkDir::new(root).into_iter().filter_entry(|e| {
                    e.depth() == 0
                        || !matches!(
                            e.file_name().to_str(),
                            Some(
                                "node_modules"
                                    | ".git"
                                    | ".yarn"
                                    | "dist"
                                    | "target"
                                    | ".next"
                                    | ".worktrees"
                            )
                        )
                }) {
                    let entry = entry?;
                    if entry.depth() > 1
                        && entry.file_name() == "package.json"
                        && entry.file_type().is_file()
                    {
                        inputs.push(entry.into_path());
                    }
                }
            }
        }
        inputs[start..].sort_unstable();
        inputs.dedup();
        Ok(())
    }
}

fn expand(path: &mut PathBuf, parts: &[&str], inputs: &mut Vec<PathBuf>) -> Result<()> {
    let Some((head, rest)) = parts.split_first() else {
        let manifest = path.join("package.json");
        if manifest.is_file() {
            inputs.push(manifest);
        }
        return Ok(());
    };
    if *head == "*" {
        for entry in fs::read_dir(&*path)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if matches!(name.to_str(), Some("node_modules" | ".git" | ".worktrees")) {
                continue;
            }
            path.push(name);
            expand(path, rest, inputs)?;
            path.pop();
        }
    } else {
        path.push(head);
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => expand(path, rest, inputs)?,
            Err(err) if err.kind() != ErrorKind::NotFound => return Err(err.into()),
            _ => (),
        }
        path.pop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Project;

    #[test]
    fn stamp_tracks_pnpm_members_but_not_unrelated_examples() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(root.join("package.json"), "{}")?;
        fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages:\n - 'lib/*/*'\n",
        )?;
        let stamp = || Project::find(root, None)?.stamp("24", "pnpm");
        let a = stamp()?;
        fs::create_dir_all(root.join("examples/demo"))?;
        fs::write(root.join("examples/demo/package.json"), "{}")?;
        let demo = root.join("examples/demo");
        assert_eq!(Project::find(&demo, None)?.root, demo);
        assert_eq!(a, stamp()?);
        fs::create_dir_all(root.join("lib/one/ui"))?;
        let member = root.join("lib/one/ui/package.json");
        fs::write(&member, "{}")?;
        assert_eq!(Project::find(&root.join("lib/one/ui"), None)?.root, root);
        assert_ne!(a, stamp()?);
        fs::remove_file(member)?;
        assert_eq!(a, stamp()?);
        Ok(())
    }
}
