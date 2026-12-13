use crate::project::root_for;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

const MAX_METADATA: u64 = 4096;
const MAX_WORKTREES: usize = 1024;

const GENERATED: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    "coverage",
    "vendor",
    "__pycache__",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checkout {
    pub root: PathBuf,
    pub common: PathBuf,
    pub branch: Option<String>,
    pub linked: bool,
}

pub fn checkout(path: &Path) -> Option<Checkout> {
    checkout_canonical(&crate::platform::canonicalize(path).ok()?)
}

pub(crate) fn checkout_canonical(path: &Path) -> Option<Checkout> {
    path.ancestors()
        .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())
        .and_then(exact)
}

/// Resolve `root` itself as a checkout. A `.git` directory is a main checkout.
/// A `.git` file must point into `<common>/worktrees/<name>`, and that record's
/// `gitdir` must point back at `<root>/.git`. Symlinked `.git`, oversized or
/// malformed pointers and disagreeing `commondir` records are rejected.
/// `root` must be canonical.
fn exact(root: &Path) -> Option<Checkout> {
    let dotgit = root.join(".git");
    let meta = fs::symlink_metadata(&dotgit).ok()?;
    if meta.is_dir() {
        let head = small_file(&dotgit.join("HEAD"))?;
        return Some(Checkout {
            root: root.to_path_buf(),
            common: dotgit,
            branch: branch(&head),
            linked: false,
        });
    }
    if !meta.is_file() {
        return None;
    }
    let text = small_file(&dotgit)?;
    let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    let gitdir = crate::platform::canonicalize(resolve(&dotgit, target)).ok()?;
    let worktrees = gitdir.parent()?;
    if worktrees.file_name()? != OsStr::new("worktrees") {
        return None;
    }
    let common = worktrees.parent()?;
    let back = small_file(&gitdir.join("gitdir"))?;
    if crate::platform::canonicalize(resolve(&gitdir.join("gitdir"), back.trim_end())).ok()?
        != dotgit
    {
        return None;
    }
    if let Some(text) = small_file(&gitdir.join("commondir"))
        && crate::platform::canonicalize(resolve(&gitdir.join("commondir"), text.trim_end()))
            .ok()?
            != common
    {
        return None;
    }
    let head = small_file(&gitdir.join("HEAD"))?;
    Some(Checkout {
        root: root.to_path_buf(),
        common: common.to_path_buf(),
        branch: branch(&head),
        linked: true,
    })
}

pub fn scan(base: &Path, home: &Path, depth: usize) -> Result<BTreeSet<PathBuf>> {
    let base = crate::platform::canonicalize(base)
        .with_context(|| format!("opening {}", base.display()))?;
    ensure!(base.is_dir(), "not a directory: {}", base.display());
    let mut roots = BTreeSet::new();
    let mut commons = BTreeSet::new();
    let mut processed = BTreeSet::new();
    let mut walked = BTreeSet::from([base.clone()]);
    commons.extend(checkout_canonical(&base).map(|c| c.common));
    walk(&base, home, depth, &mut roots, &mut commons, &mut walked);
    // Track actual visits, not just path prefixes: worktrees may be
    // nested in an otherwise skipped hidden or generated directory.
    while let Some(common) = commons.pop_first() {
        if !processed.insert(common.clone()) {
            continue;
        }
        let main = common
            .parent()
            .filter(|_| common.file_name() == Some(OsStr::new(".git")))
            .filter(|main| exact(main).is_some_and(|c| c.common == common))
            .map(Path::to_path_buf);
        for tree in main.into_iter().chain(worktrees(&common)) {
            if tree.starts_with(home) || walked.contains(&tree) {
                continue;
            }
            walk(&tree, home, depth, &mut roots, &mut commons, &mut walked);
            walked.insert(tree);
        }
    }
    Ok(roots)
}

fn walk(
    tree: &Path,
    home: &Path,
    depth: usize,
    roots: &mut BTreeSet<PathBuf>,
    commons: &mut BTreeSet<PathBuf>,
    walked: &mut BTreeSet<PathBuf>,
) {
    for entry in WalkDir::new(tree)
        .max_depth(depth)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| keep(e, home))
        .flatten()
    {
        let dir = entry.path();
        if entry.depth() > 0
            && let Some(found) = exact(dir)
        {
            walked.insert(found.root);
            commons.insert(found.common);
        }
        add(roots, dir);
    }
}

fn add(roots: &mut BTreeSet<PathBuf>, dir: &Path) {
    if !dir
        .join("package.json")
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
    {
        return;
    }
    let root = root_for(dir).unwrap_or_else(|_| dir.to_path_buf());
    if root.to_str().is_some() {
        roots.insert(root);
    }
}

fn keep(entry: &walkdir::DirEntry, home: &Path) -> bool {
    if entry.path() == home || !entry.file_type().is_dir() {
        return false;
    }
    // walkdir does not follow links, but Windows reports a junction as a
    // directory; a reparse point is an escape hatch, not a subtree.
    #[cfg(windows)]
    if entry.depth() > 0
        && !fs::symlink_metadata(entry.path()).is_ok_and(|m| crate::platform::directory(&m))
    {
        return false;
    }
    if entry.depth() == 0 {
        return true;
    }
    // Case-insensitive filesystems may report the home directory itself.
    if cfg!(windows)
        && entry
            .path()
            .as_os_str()
            .eq_ignore_ascii_case(home.as_os_str())
    {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    (!name.starts_with('.') || name == ".worktrees") && !GENERATED.contains(&name.as_ref())
}

pub fn abandoned(roots: &[PathBuf]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for root in roots {
        let Some(found) = checkout(root) else {
            continue;
        };
        if !seen.insert(found.common.clone()) {
            continue;
        }
        for (meta, dotgit) in records(&found.common) {
            if meta.join("locked").try_exists()? {
                continue;
            }
            if let Some(dir) = dotgit.parent()
                && matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == ErrorKind::NotFound)
            {
                println!(
                    "abandoned worktree {dir:?} (Git metadata retained in {:?})",
                    found.common
                );
            }
        }
    }
    Ok(())
}

/// Worktree records of `common` as (metadata dir, claimed `<checkout>/.git`).
/// Relative pointers (`worktree.useRelativePaths`) are allowed; callers that
/// trust a record must validate it with `exact`.
fn records(common: &Path) -> Vec<(PathBuf, PathBuf)> {
    let dir = common.join("worktrees");
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .take(MAX_WORKTREES)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let meta = e.path();
            let pointer = meta.join("gitdir");
            let path = resolve(&pointer, small_file(&pointer)?.trim_end());
            (path.file_name()? == OsStr::new(".git")).then_some((meta, path))
        })
        .collect()
}

fn worktrees(common: &Path) -> Vec<PathBuf> {
    records(common)
        .into_iter()
        .filter_map(|(_, dotgit)| {
            let root = crate::platform::canonicalize(dotgit.parent()?).ok()?;
            exact(&root)
                .filter(|c| c.linked && c.common == common)
                .map(|c| c.root)
        })
        .collect()
}

fn small_file(path: &Path) -> Option<String> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_METADATA {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn resolve(file: &Path, target: &str) -> PathBuf {
    match file.parent() {
        Some(dir) => dir.join(target),
        None => PathBuf::from(target),
    }
}

fn branch(head: &str) -> Option<String> {
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(dir: &Path, body: &str) -> Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("package.json"), body)?;
        Ok(())
    }

    fn link(main: &Path, worktree: &Path, name: &str, back: Option<&Path>) -> Result<()> {
        let common = main.join(".git");
        let meta = common.join("worktrees").join(name);
        fs::create_dir_all(&meta)?;
        fs::write(common.join("HEAD"), "ref: refs/heads/main\n")?;
        fs::write(meta.join("HEAD"), "ref: refs/heads/feature\n")?;
        fs::write(meta.join("commondir"), "../..\n")?;
        let back = back.map_or_else(|| worktree.join(".git"), Path::to_path_buf);
        fs::write(meta.join("gitdir"), format!("{}\n", back.display()))?;
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", meta.display()),
        )?;
        Ok(())
    }

    #[test]
    fn discovers_valid_external_worktree_from_either_checkout() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = crate::platform::canonicalize(tmp.path())?;
        let main = root.join("scan/repo");
        let linked = root.join("elsewhere/feature");
        manifest(&main.join("ui"), "{}")?;
        manifest(&linked.join("packages/ui"), "{}")?;
        manifest(&linked, "{}")?;
        // Relative back-pointer, as written with `worktree.useRelativePaths`.
        link(
            &main,
            &linked,
            "feature",
            Some(Path::new("../../../../../elsewhere/feature/.git")),
        )?;

        let expected = Checkout {
            root: linked.clone(),
            common: main.join(".git"),
            branch: Some("feature".into()),
            linked: true,
        };
        assert_eq!(checkout(&linked), Some(expected.clone()));
        assert_eq!(checkout(&linked.join("packages/ui")), Some(expected));
        assert_eq!(
            checkout(&main.join("ui")).map(|c| (c.root, c.linked, c.branch)),
            Some((main.clone(), false, Some("main".into())))
        );

        let all = BTreeSet::from([main.join("ui"), linked.clone(), linked.join("packages/ui")]);
        let home = root.join("home");
        assert_eq!(scan(&root.join("scan"), &home, 4)?, all);
        assert_eq!(scan(&linked, &home, 4)?, all);
        Ok(())
    }

    #[test]
    fn keeps_nested_package_roots_and_prunes_generated_trees() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = crate::platform::canonicalize(tmp.path())?;
        manifest(&root.join("solo"), "{}")?;
        manifest(&root.join("solo/inner"), "{}")?;
        manifest(&root.join("solo/node_modules/dep"), "{}")?;
        manifest(&root.join("solo/dist/pkg"), "{}")?;
        manifest(&root.join("home/cache"), "{}")?;
        assert_eq!(
            scan(&root, &root.join("home"), 4)?,
            BTreeSet::from([root.join("solo"), root.join("solo/inner")])
        );
        Ok(())
    }

    #[test]
    fn rejects_untrusted_and_broken_worktree_pointers() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = crate::platform::canonicalize(tmp.path())?;
        let main = root.join("repo");
        let other = root.join("other");
        manifest(&main, "{}")?;
        manifest(&other, "{}")?;

        let liar = root.join("outside/liar");
        manifest(&liar, "{}")?;
        link(&main, &liar, "liar", Some(&other.join(".git")))?;

        let broken = root.join("outside/broken");
        manifest(&broken, "{}")?;
        fs::write(
            broken.join(".git"),
            format!(
                "gitdir: {}\n",
                main.join(".git/worktrees/missing").display()
            ),
        )?;

        #[cfg(unix)]
        let sneaky = {
            let sneaky = root.join("outside/sneaky");
            manifest(&sneaky, "{}")?;
            std::os::unix::fs::symlink(main.join(".git/worktrees/liar"), sneaky.join(".git"))?;
            sneaky
        };

        let meta = main.join(".git/worktrees/escape");
        fs::create_dir_all(&meta)?;
        fs::write(meta.join("gitdir"), "../../../../outside/../other/.git\n")?;

        for dir in [&liar, &broken] {
            assert!(exact(dir).is_none(), "{} must be rejected", dir.display());
        }
        #[cfg(unix)]
        assert!(exact(&sneaky).is_none(), "symlinked .git must be rejected");
        assert_eq!(worktrees(&main.join(".git")), Vec::<PathBuf>::new());
        assert_eq!(
            scan(&main, &root.join("home"), 4)?,
            BTreeSet::from([main.clone()])
        );
        Ok(())
    }
}
