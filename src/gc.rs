use crate::node;
use crate::registry::Registry;
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const IDLE: Duration = Duration::from_secs(30 * 86_400);
const LAUNCHER_LIMIT: u64 = 256 * 1024;

pub fn collect(home: &Path, db: &Registry, apply: bool) -> Result<()> {
    collect_at(home, db, apply, SystemTime::now())
}

fn collect_at(home: &Path, db: &Registry, apply: bool, now: SystemTime) -> Result<()> {
    let items = db.inventory()?;
    let mut node_specs = HashSet::new();
    let mut installed_nodes = HashSet::new();
    let mut manager_specs = HashSet::new();
    let mut bun_live = false;
    for item in &items {
        if matches!(
            fs::symlink_metadata(&item.root),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound
        ) {
            continue;
        }
        if item.runtime == "node" && !item.node.is_empty() {
            node_specs.insert(item.node.clone());
        }
        if !item.manager.is_empty() {
            manager_specs.insert(item.manager.clone());
        }
        if item.runtime == "node"
            && let Some(version) = &item.installed_node
        {
            installed_nodes.insert(version.clone());
        }
        if let Some(spec) = &item.installed_manager {
            manager_specs.insert(spec.clone());
        }
        let manager = item.manager.as_str();
        bun_live |= manager.starts_with("bun@")
            || item
                .installed_manager
                .as_deref()
                .is_some_and(|spec| spec.starts_with("bun@"));
    }
    let kept = db.kept_runtimes()?;
    bun_live |= kept.iter().any(|path| name_prefix(path, "bun"));
    let launchers = launcher_text(home)?;

    let mut runtimes = collect_node(
        home,
        &node_specs,
        &installed_nodes,
        &kept,
        &launchers,
        now,
        apply,
    )?;
    runtimes += collect_provisioned(home, "bun", &manager_specs, &kept, &launchers, now, apply)?;
    runtimes += collect_provisioned(home, "deno", &manager_specs, &kept, &launchers, now, apply)?;
    let cached = prune_cache(home, now, apply, !bun_live)?;
    let verb = if apply {
        "removed"
    } else {
        "removable with --apply"
    };
    println!(
        "gc: {runtimes} runtime(s) and {cached} cache entr{} {verb}",
        if cached == 1 { "y" } else { "ies" }
    );
    Ok(())
}

fn name_prefix(path: &Path, name: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(&format!("{name}-")))
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b || (cfg!(windows) && a.as_os_str().eq_ignore_ascii_case(b.as_os_str())) {
        return true;
    }
    match (
        crate::platform::canonicalize(a),
        crate::platform::canonicalize(b),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Resolve `<home>/parts...` only when every component is a real directory.
/// The caller's `home` is already canonicalized.
/// A symlinked `runtimes`, `cache` or similar would otherwise redirect
/// deletion outside JSLOOM_HOME.
fn safe_dir(home: &Path, parts: &[&str]) -> Option<PathBuf> {
    let mut path = home.to_path_buf();
    real_dir(&path)?;
    for part in parts {
        path.push(part);
        real_dir(&path)?;
    }
    Some(path)
}

fn launcher_text(home: &Path) -> Result<Vec<String>> {
    let mut text = Vec::new();
    let Some(dir) = safe_dir(home, &["bin"]) else {
        return Ok(text);
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(text);
    };
    for entry in entries.flatten() {
        let Some(meta) = fs::symlink_metadata(entry.path()).ok() else {
            continue;
        };
        if !meta.is_file() || meta.len() > LAUNCHER_LIMIT {
            continue;
        }
        if let Ok(bytes) = fs::read(entry.path()) {
            text.push(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    Ok(text)
}

fn referenced_by_launcher(path: &Path, launchers: &[String]) -> bool {
    let Some(path) = path.to_str() else {
        return true;
    };
    // Unix launchers quote with single quotes; Windows `.cmd` shims often use
    // double quotes or escaped separators. Compare canonical separators and
    // ignore case, which is how Windows paths resolve.
    let plain = strip_case(path.replace('\\', "/"));
    let quoted = plain.replace('\'', "'\\''");
    launchers.iter().any(|text| {
        let text = strip_case(text.replace('\\', "/"));
        text.contains(&plain) || text.contains(&quoted)
    })
}

fn strip_case(text: String) -> String {
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn real_dir(path: &Path) -> Option<fs::Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    crate::platform::directory(&meta).then_some(meta)
}

/// Links and Windows reparse points are neither followed nor deleted.
fn link(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.is_dir() && !crate::platform::directory(meta))
}

/// Never descend through a link, which would count or delete foreign trees.
/// Unreadable entries stay in the walk so the caller fails closed.
fn descendable(entry: &walkdir::DirEntry) -> bool {
    !entry
        .path()
        .symlink_metadata()
        .is_ok_and(|meta| link(&meta))
}

/// The Node install layout differs: Unix keeps `bin/node` and `bin/npm`,
/// Windows ships a prefix directory with `node.exe` and `npm.cmd`.
fn node_binaries(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        dir.join("bin/node").is_file() && dir.join("bin/npm").is_file()
    }
    #[cfg(windows)]
    {
        dir.join("node.exe").is_file()
            && dir.join("npm.cmd").is_file()
            && dir.join("node_modules/npm/bin/npm-cli.js").is_file()
    }
}

fn idle_time(time: SystemTime, now: SystemTime) -> bool {
    now.duration_since(time).is_ok_and(|age| age >= IDLE)
}

fn idle(meta: &fs::Metadata, now: SystemTime) -> bool {
    match (meta.modified().ok(), meta.accessed().ok()) {
        (Some(modified), Some(accessed)) => idle_time(modified, now) && idle_time(accessed, now),
        _ => false,
    }
}

fn modified_before(meta: &fs::Metadata, now: SystemTime) -> bool {
    meta.modified()
        .is_ok_and(|modified| idle_time(modified, now))
}

fn node_version(dir: &Path) -> Option<(String, Option<String>)> {
    let marker = dir.join(".jsloom.json");
    let meta = fs::symlink_metadata(&marker).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&fs::read(marker).ok()?).ok()?;
    let version = value.get("version")?.as_str()?.to_owned();
    if node_semver::Version::parse(&version).is_err() || !node_binaries(dir) {
        return None;
    }
    let lts = value.get("lts").and_then(|v| v.as_str()).map(str::to_owned);
    Some((version, lts))
}

fn node_spec_matches(spec: &str, version: &str, lts: Option<&str>) -> bool {
    // An unparseable spec is no reason to delete something.
    node::matches(spec, version, lts).unwrap_or(true)
}

/// A provisioned runtime's directory label must resolve to its installed
/// version. Anything unresolved or mismatched is left untouched.
fn label_matches(label: &str, version: &str) -> bool {
    node::matches(label, version, None).unwrap_or(false)
}

fn collect_node(
    home: &Path,
    specs: &HashSet<String>,
    installed: &HashSet<String>,
    kept: &HashSet<PathBuf>,
    launchers: &[String],
    now: SystemTime,
    apply: bool,
) -> Result<usize> {
    let Some(root) = safe_dir(home, &["runtimes", "node"]) else {
        return Ok(0);
    };
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(0);
    };
    let mut runtimes: Vec<(PathBuf, String, Option<String>, node_semver::Version)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if real_dir(&path).is_none() {
            continue;
        }
        let Some((version, lts)) = node_version(&path) else {
            continue;
        };
        if path.file_name().and_then(|n| n.to_str()) != Some(version.as_str()) {
            continue;
        }
        let Ok(parsed) = node_semver::Version::parse(&version) else {
            continue;
        };
        runtimes.push((path, version, lts, parsed));
    }
    let mut selected = HashSet::new();
    for spec in specs {
        if let Some((path, _, _, _)) = runtimes
            .iter()
            .filter(|(_, version, lts, _)| node_spec_matches(spec, version, lts.as_deref()))
            .max_by_key(|r| &r.3)
        {
            selected.insert(path.clone());
        }
    }
    // The default `lts/*` install is the newest LTS; with no LTS present the
    // newest stable runtime stays as the fallback.
    let newest = runtimes
        .iter()
        .filter(|(_, _, lts, _)| lts.is_some())
        .max_by_key(|r| &r.3)
        .or_else(|| runtimes.iter().max_by_key(|r| &r.3))
        .map(|(path, _, _, _)| path.clone());

    let mut removed = 0;
    for (path, version, _, _) in runtimes {
        if selected.contains(&path)
            || installed.contains(&version)
            || Some(&path) == newest.as_ref()
            || kept.iter().any(|k| same_path(k, &path))
            || referenced_by_launcher(&path, launchers)
        {
            continue;
        }
        if !tree_idle(&path, now) {
            continue;
        }
        if remove_node(&path, &version, apply)? {
            removed += 1;
        }
    }
    Ok(removed)
}

fn remove_node(path: &Path, version: &str, apply: bool) -> Result<bool> {
    if !apply {
        println!(
            "would remove runtime {} (node/{version}, {})",
            path.display(),
            crate::registry::tree_size(path)
        );
        return Ok(true);
    }
    let valid = real_dir(path).is_some()
        && path.file_name().and_then(|n| n.to_str()) == Some(version)
        && node_version(path).is_some_and(|(current, _)| current == version);
    if !valid {
        return Ok(false);
    }
    fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?;
    println!("removed runtime {}", path.display());
    Ok(true)
}

fn provisioned_version(dir: &Path, name: &str) -> Option<String> {
    let bin = dir.join("node_modules/.bin");
    if crate::manager::executable(&bin, name)
        .symlink_metadata()
        .is_err()
    {
        return None;
    }
    let marker = bin.join(".jsloom-version");
    let meta = fs::symlink_metadata(&marker).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let version = fs::read_to_string(marker).ok()?.trim().to_owned();
    (!version.is_empty()
        && version.len() < 80
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b)))
    .then_some(version)
}

fn collect_provisioned(
    home: &Path,
    name: &str,
    specs: &HashSet<String>,
    kept: &HashSet<PathBuf>,
    launchers: &[String],
    now: SystemTime,
    apply: bool,
) -> Result<usize> {
    let Some(root) = safe_dir(home, &["runtimes"]) else {
        return Ok(0);
    };
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(0);
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = file.strip_prefix(&format!("{name}-")) else {
            continue;
        };
        // Provisioned directories are `<name>-<label>-<sha256>`, where the
        // label is the requested pin (either a major or an exact version).
        let Some((label, hash)) = rest.rsplit_once('-') else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if real_dir(&path).is_none() {
            continue;
        }
        let Some(version) = provisioned_version(&path, name) else {
            continue;
        };
        if !label_matches(label, &version) {
            continue;
        }
        let referenced = specs.iter().any(|spec| {
            spec.strip_prefix(&format!("{name}@"))
                .is_some_and(|range| node_spec_matches(range, &version, None))
        });
        if referenced
            || kept.iter().any(|k| same_path(k, &path))
            || referenced_by_launcher(&path, launchers)
        {
            continue;
        }
        if !tree_idle(&path, now) {
            continue;
        }
        if remove_provisioned(&path, name, &version, apply)? {
            removed += 1;
        }
    }
    Ok(removed)
}

fn remove_provisioned(path: &Path, name: &str, version: &str, apply: bool) -> Result<bool> {
    if !apply {
        println!(
            "would remove runtime {} ({name}@{version}, {})",
            path.display(),
            crate::registry::tree_size(path)
        );
        return Ok(true);
    }
    let valid = real_dir(path).is_some()
        && provisioned_version(path, name).is_some_and(|current| current == version);
    if !valid {
        return Ok(false);
    }
    fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?;
    println!("removed runtime {}", path.display());
    Ok(true)
}

fn prune_cache(home: &Path, now: SystemTime, apply: bool, bun_safe: bool) -> Result<usize> {
    let mut removed = prune_npm(home, now, apply)?;
    removed += prune_npx(home, now, apply)?;
    if bun_safe {
        removed += prune_bun(home, now, apply)?;
    } else if safe_dir(home, &["cache", "bun"]).is_some() {
        println!("keeping Bun cache: a Bun project or runtime still uses it");
    }
    Ok(removed)
}

fn tree_idle(root: &Path, now: SystemTime) -> bool {
    if real_dir(root).is_none() {
        return false;
    }
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(descendable)
    {
        let Ok(entry) = entry else { return false };
        let Ok(meta) = entry.path().symlink_metadata() else {
            return false;
        };
        // Reading the directory or our own metadata during a preview can
        // update its atime. Don't let that make preview and apply disagree.
        if link(&meta) {
            continue;
        }
        // Our own markers are read during classification, so only their
        // mtime counts. Directory atimes are refreshed by the walk itself.
        let marker = matches!(
            entry.file_name().to_str(),
            Some(".jsloom.json" | ".jsloom-version")
        );
        let idle = if meta.is_dir() || marker {
            modified_before(&meta, now)
        } else {
            idle(&meta, now)
        };
        if !idle {
            return false;
        }
    }
    true
}

/// `_cacache` content and index entries are regenerable by npm. Only files
/// whose mtime and atime are both idle are pruned; symlinks and anything
/// outside the known subtrees are untouched.
fn prune_npm(home: &Path, now: SystemTime, apply: bool) -> Result<usize> {
    let Some(root) = safe_dir(home, &["cache", "npm", "_cacache"]) else {
        return Ok(0);
    };
    let mut count = 0;
    let mut bytes = 0u64;
    for area in ["content-v2", "index-v5", "tmp"] {
        let dir = root.join(area);
        if real_dir(&dir).is_none() {
            continue;
        }
        for entry in walkdir::WalkDir::new(&dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(descendable)
        {
            let Ok(entry) = entry else { continue };
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            if idle(&meta, now) {
                if apply {
                    fs::remove_file(entry.path())
                        .with_context(|| format!("removing {}", entry.path().display()))?;
                }
                count += 1;
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    if count > 0 {
        let verb = if apply { "pruned" } else { "would prune" };
        println!(
            "{verb} {count} idle npm cache file(s) from {} ({bytes} bytes)",
            root.display()
        );
    }
    Ok(count)
}

/// `_npx` holds per-package install trees, each regenerable on demand.
fn prune_npx(home: &Path, now: SystemTime, apply: bool) -> Result<usize> {
    let Some(root) = safe_dir(home, &["cache", "npm", "_npx"]) else {
        return Ok(0);
    };
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(0);
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if real_dir(&path).is_none() || !tree_idle(&path, now) {
            continue;
        }
        let size = crate::registry::tree_size(&path);
        if apply {
            fs::remove_dir_all(&path).with_context(|| format!("removing {}", path.display()))?;
            println!("removed npx install {} ({size})", path.display());
        } else {
            println!("would remove npx install {} ({size})", path.display());
        }
        removed += 1;
    }
    Ok(removed)
}

/// Bun's install cache is regenerable downloads, but it is only pruned when
/// no project or kept runtime uses Bun. Every entry must be entirely idle.
fn prune_bun(home: &Path, now: SystemTime, apply: bool) -> Result<usize> {
    let Some(root) = safe_dir(home, &["cache", "bun"]) else {
        return Ok(0);
    };
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(0);
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if real_dir(&path).is_none() || !tree_idle(&path, now) {
            continue;
        }
        let size = crate::registry::tree_size(&path);
        if apply {
            fs::remove_dir_all(&path).with_context(|| format!("removing {}", path.display()))?;
            println!("removed Bun cache entry {} ({size})", path.display());
        } else {
            println!("would remove Bun cache entry {} ({size})", path.display());
        }
        removed += 1;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Registry;

    fn future() -> SystemTime {
        SystemTime::now() + Duration::from_secs(365 * 86_400)
    }

    fn node_runtime(home: &Path, version: &str, lts: Option<&str>) {
        let dir = home.join("runtimes/node").join(version);
        #[cfg(unix)]
        {
            fs::create_dir_all(dir.join("bin")).unwrap();
            fs::write(dir.join("bin/node"), b"#!/bin/sh\n").unwrap();
            fs::write(dir.join("bin/npm"), b"#!/bin/sh\n").unwrap();
        }
        #[cfg(windows)]
        {
            fs::create_dir_all(dir.join("node_modules/npm/bin")).unwrap();
            fs::write(dir.join("node.exe"), b"MZ").unwrap();
            fs::write(dir.join("npm.cmd"), b"@echo off\r\n").unwrap();
            fs::write(dir.join("node_modules/npm/bin/npm-cli.js"), b"").unwrap();
        }
        fs::write(
            dir.join(".jsloom.json"),
            serde_json::json!({ "version": version, "lts": lts }).to_string(),
        )
        .unwrap();
    }

    fn project(home: &Path, name: &str, node_version: Option<&str>) -> PathBuf {
        let root = home.join("projects").join(name);
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::write(root.join("package.json"), "{}").unwrap();
        if let Some(version) = node_version {
            fs::write(root.join(".node-version"), version).unwrap();
        }
        root
    }

    #[test]
    fn keeps_highest_installed_match_per_range_and_last_sync() -> Result<()> {
        let home = tempfile::tempdir()?;
        let project = project(home.path(), "app", Some("22"));
        node_runtime(home.path(), "20.11.0", Some("Iron"));
        node_runtime(home.path(), "22.1.0", Some("Jod"));
        node_runtime(home.path(), "22.9.0", Some("Jod"));
        node_runtime(home.path(), "24.2.0", Some("Jod"));
        node_runtime(home.path(), "23.0.0", None);

        let db = Registry::open(home.path())?;
        db.record(&project, "20.11.0", "npm", "stamp")?;
        collect_at(home.path(), &db, true, future())?;

        // "22" protects only its highest match; the last-synced exact
        // version and the newest LTS also stay.
        assert!(home.path().join("runtimes/node/22.9.0").is_dir());
        assert!(!home.path().join("runtimes/node/22.1.0").exists());
        assert!(home.path().join("runtimes/node/20.11.0").is_dir());
        assert!(home.path().join("runtimes/node/24.2.0").is_dir());
        assert!(!home.path().join("runtimes/node/23.0.0").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preview_deletes_nothing_and_hazards_are_ignored() -> Result<()> {
        let home = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        node_runtime(home.path(), "20.11.0", None);
        node_runtime(home.path(), "22.1.0", Some("Jod"));
        // No JSLoom metadata: foreign state, never collected.
        let foreign = home.path().join("runtimes/node/21.0.0");
        fs::create_dir_all(foreign.join("bin"))?;
        fs::write(foreign.join("bin/node"), b"x")?;
        // A planted runtime symlink must not be followed.
        std::os::unix::fs::symlink(outside.path(), home.path().join("runtimes/node/19.0.0"))?;
        let db = Registry::open(home.path())?;

        collect_at(home.path(), &db, false, future())?;
        assert!(home.path().join("runtimes/node/20.11.0").is_dir());

        collect_at(home.path(), &db, true, future())?;
        assert!(!home.path().join("runtimes/node/20.11.0").exists());
        assert!(foreign.join("bin/node").is_file());
        assert!(outside.path().is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_runtimes_root_is_not_followed() -> Result<()> {
        let home = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let dir = outside.path().join("20.11.0");
        fs::create_dir_all(dir.join("bin"))?;
        fs::write(dir.join("bin/node"), b"x")?;
        fs::write(dir.join("bin/npm"), b"x")?;
        fs::write(
            dir.join(".jsloom.json"),
            r#"{"version":"20.11.0","lts":null}"#,
        )?;
        std::os::unix::fs::symlink(outside.path(), home.path().join("runtimes"))?;
        let db = Registry::open(home.path())?;
        collect_at(home.path(), &db, true, future())?;
        assert!(dir.join("bin/node").is_file());
        Ok(())
    }

    #[test]
    fn newest_lts_survives_without_projects_and_future_mtime_is_not_idle() -> Result<()> {
        let home = tempfile::tempdir()?;
        node_runtime(home.path(), "20.11.0", Some("Iron"));
        node_runtime(home.path(), "22.1.0", Some("Jod"));
        node_runtime(home.path(), "23.0.0", None);
        let db = Registry::open(home.path())?;
        // Freshly created trees are only idle relative to a later `now`.
        collect_at(home.path(), &db, true, SystemTime::now())?;
        assert!(home.path().join("runtimes/node/20.11.0").is_dir());

        collect_at(home.path(), &db, true, future())?;
        assert!(!home.path().join("runtimes/node/20.11.0").exists());
        assert!(home.path().join("runtimes/node/22.1.0").is_dir());
        assert!(!home.path().join("runtimes/node/23.0.0").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn launchers_and_kept_runtimes_are_protected() -> Result<()> {
        let home = tempfile::tempdir()?;
        let tooled = home.path().join("runtimes/node/18.19.0");
        node_runtime(home.path(), "18.19.0", None);
        node_runtime(home.path(), "20.11.0", None);
        let pinned = home.path().join("runtimes/node/17.9.0");
        node_runtime(home.path(), "17.9.0", None);
        fs::create_dir_all(home.path().join("bin"))?;
        fs::write(
            home.path().join("bin/tool"),
            format!(
                "#!/bin/sh\nexport PATH={}:\"$PATH\"\n",
                tooled.join("bin").display()
            ),
        )?;
        let db = Registry::open(home.path())?;
        db.keep_runtime(&crate::platform::canonicalize(&pinned)?)?;
        collect_at(home.path(), &db, true, future())?;
        assert!(tooled.is_dir());
        assert!(pinned.is_dir());
        Ok(())
    }

    #[test]
    fn provisioned_runtimes_need_matching_labels() -> Result<()> {
        let home = tempfile::tempdir()?;
        let make = |label: &str, version: &str, hash: char| -> PathBuf {
            let dir = home
                .path()
                .join("runtimes")
                .join(format!("bun-{label}-{}", hash.to_string().repeat(64)));
            let bin = dir.join("node_modules/.bin");
            fs::create_dir_all(&bin).unwrap();
            let shim = if cfg!(windows) { "bun.exe" } else { "bun" };
            fs::write(bin.join(shim), b"x").unwrap();
            fs::write(bin.join(".jsloom-version"), version).unwrap();
            dir
        };
        let used = make("1", "1.4.5", 'a');
        let unused = make("2", "2.0.0", 'b');
        let unresolved = make("nightly", "3.1.0", 'c');
        let mismatched = make("4", "4.0.0", 'd');
        fs::write(
            mismatched.join("node_modules/.bin/.jsloom-version"),
            "9.9.9",
        )?;

        let db = Registry::open(home.path())?;
        db.keep_runtime(&crate::platform::canonicalize(&used)?)?;
        collect_at(home.path(), &db, true, future())?;
        assert!(used.is_dir());
        assert!(!unused.exists());
        // Labels that do not resolve to the installed version are never removed.
        assert!(unresolved.is_dir());
        assert!(mismatched.is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prunes_idle_npm_cache_but_keeps_recent_and_symlinks() -> Result<()> {
        let home = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let content = home.path().join("cache/npm/_cacache/content-v2/sha512/ab");
        fs::create_dir_all(&content)?;
        fs::write(content.join("old"), b"old")?;
        let outside_file = outside.path().join("keep");
        fs::write(&outside_file, b"keep")?;
        std::os::unix::fs::symlink(&outside_file, content.join("link"))?;
        let npx = home.path().join("cache/npm/_npx/abc/node_modules");
        fs::create_dir_all(&npx)?;
        fs::write(npx.join("package.json"), b"{}")?;

        prune_npm(home.path(), SystemTime::now(), true)?;
        assert!(content.join("old").is_file());
        prune_npx(home.path(), SystemTime::now(), true)?;
        assert!(npx.is_dir());

        collect_at(home.path(), &Registry::open(home.path())?, true, future())?;
        assert!(!content.join("old").exists());
        assert!(!npx.exists());
        assert!(fs::symlink_metadata(content.join("link")).is_ok());
        assert!(outside_file.is_file());
        Ok(())
    }

    #[test]
    fn bun_cache_is_kept_while_bun_is_in_use() -> Result<()> {
        let home = tempfile::tempdir()?;
        let bun = home.path().join("cache/bun/@scope/pkg");
        fs::create_dir_all(&bun)?;
        fs::write(bun.join("blob"), b"blob")?;
        let project = project(home.path(), "app", None);
        fs::write(
            project.join("package.json"),
            r#"{"packageManager":"bun@1.2.0"}"#,
        )?;
        let db = Registry::open(home.path())?;
        db.record(&project, "22.1.0", "bun@1.2.0", "stamp")?;
        collect_at(home.path(), &db, true, future())?;
        assert!(bun.is_dir());

        let other = tempfile::tempdir()?;
        let bun = other.path().join("cache/bun/pkg");
        fs::create_dir_all(&bun)?;
        fs::write(bun.join("blob"), b"blob")?;
        collect_at(other.path(), &Registry::open(other.path())?, true, future())?;
        assert!(!bun.exists());
        Ok(())
    }

    #[test]
    fn standalone_projects_do_not_keep_node_specs_alive() -> Result<()> {
        let home = tempfile::tempdir()?;
        node_runtime(home.path(), "20.11.0", None);
        node_runtime(home.path(), "22.9.0", Some("Jod"));
        let project = project(home.path(), "standalone", None);
        fs::write(
            project.join("package.json"),
            r#"{"packageManager":"bun@1.2.0"}"#,
        )?;

        let db = Registry::open(home.path())?;
        db.record(&project, "none", "bun@1.2.0", "stamp")?;
        collect_at(home.path(), &db, true, future())?;
        assert!(!home.path().join("runtimes/node/20.11.0").exists());
        assert!(home.path().join("runtimes/node/22.9.0").is_dir());
        Ok(())
    }
}
