use crate::project::Project;
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

pub fn scan(base: &Path, home: &Path, depth: usize) -> Result<BTreeSet<PathBuf>> {
    let base = base
        .canonicalize()
        .with_context(|| format!("opening {}", base.display()))?;
    ensure!(base.is_dir(), "not a directory: {}", base.display());
    let mut roots = BTreeSet::new();
    let mut skipped = 0;
    for entry in WalkDir::new(&base)
        .max_depth(depth)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.path() == home || !e.file_type().is_dir() {
                return false;
            }
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            (!name.starts_with('.') || name == ".worktrees")
                && !matches!(
                    name.as_ref(),
                    "node_modules"
                        | "target"
                        | "dist"
                        | "build"
                        | "coverage"
                        | "vendor"
                        | "out"
                        | "__pycache__"
                )
        })
    {
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        let dir = entry.path();
        if !dir
            .join("package.json")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
        {
            continue;
        }
        // Preserve invalid projects in the inventory with a diagnostic rather
        // than silently excluding them. Members share their workspace root.
        let root = Project::find(dir, None).map_or_else(|_| dir.to_path_buf(), |p| p.root);
        if root.to_str().is_some() {
            roots.insert(root);
        } else {
            skipped += 1;
        }
    }
    if skipped > 0 {
        eprintln!("nv: skipped {skipped} inaccessible or non-UTF-8 paths");
    }
    Ok(roots)
}

// Report stale Git metadata without invoking Git in newly discovered repositories.
// Only nv's own registry entries may be removed; Git owns the worktree records.
pub fn abandoned(roots: &[PathBuf]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for root in roots {
        let Some(repo) = root.ancestors().find(|dir| dir.join(".git").exists()) else {
            continue;
        };
        if !seen.insert(repo) {
            continue;
        }
        let worktrees = repo.join(".git/worktrees");
        if worktrees.canonicalize().as_ref().ok() != Some(&worktrees) {
            continue;
        }
        for entry in fs::read_dir(&worktrees)? {
            let entry = entry?;
            let meta = entry.path();
            if !entry.file_type()?.is_dir() || meta.join("locked").try_exists()? {
                continue;
            }
            let pointer = meta.join("gitdir");
            if !pointer
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= 4096)
            {
                continue;
            }
            let text = fs::read_to_string(pointer)?;
            let path = meta.join(text.trim_end());
            if path.file_name().is_some_and(|n| n == ".git")
                && let Some(dir) = path.parent()
                && matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == ErrorKind::NotFound)
            {
                println!("abandoned worktree {dir:?} (Git metadata retained in {repo:?})");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Registry;

    #[test]
    fn discovery_deduplicates_workspaces_and_never_adopts_a_foreign_install() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let home = root.join("nv-home");
        let db = Registry::open(&home)?;
        for name in [
            "app",
            "app/apps/ui",
            "app/node_modules/react",
            "app/dist",
            "nv-home/cache",
            "nested/standalone",
        ] {
            let path = root.join(name);
            fs::create_dir_all(&path)?;
            fs::write(
                path.join("package.json"),
                if name == "app" {
                    r#"{"workspaces":["apps/*"]}"#
                } else {
                    "{}"
                },
            )?;
        }
        let app = root.join("app");
        fs::write(app.join("package-lock.json"), "{}")?;
        std::os::unix::fs::symlink(&app, root.join("alias"))?;
        assert_eq!(db.discover(&root, 1)?, 1);
        assert_eq!(db.discover(&root, 5)?, 2);
        assert_eq!(
            db.inventory_roots()?,
            [app.clone(), root.join("nested/standalone")]
        );
        assert_eq!(db.inventory()?[0].status, "unmanaged");
        assert!(db.roots()?.is_empty());
        assert!(db.sleep(&app, true).is_err());
        db.clean(false, Some(0), true)?;
        assert!(app.join("node_modules/react/package.json").exists());
        assert!(!app.join("node_modules/.nv-installed").exists());
        Ok(())
    }
}
