use super::{Node, Spec, accepts, complete};
use node_semver::Version;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn directory(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn candidates() -> Vec<PathBuf> {
    let app = directory("APPDATA");
    let fnm = directory("FNM_DIR").or_else(|| app.as_ref().map(|p| p.join("fnm")));
    let nvm = directory("NVM_HOME").or_else(|| app.as_ref().map(|p| p.join("nvm")));
    let mut paths = Vec::new();
    for (root, nested) in [(fnm.map(|p| p.join("node-versions")), true), (nvm, false)] {
        let Some(entries) = root.and_then(|dir| fs::read_dir(dir).ok()) else {
            continue;
        };
        for entry in entries.take(4096).flatten() {
            if Version::parse(entry.file_name().to_string_lossy()).is_err()
                || !entry
                    .metadata()
                    .is_ok_and(|m| crate::platform::directory(&m))
            {
                continue;
            }
            paths.push(if nested {
                entry.path().join("installation")
            } else {
                entry.path()
            });
        }
    }
    if let Some(root) = directory("ProgramFiles") {
        paths.push(root.join("nodejs"));
    }
    paths
}

// Windows Node archives don't ship node_version.h. Probe only complete installs
// under known roots, never PATH, and cache by executable identity and write time.
// Read-only callers reuse the cache instead of running `node.exe`.
fn inspect(home: &Path, bin: &Path, probe: bool) -> Option<(Version, Option<String>)> {
    if !bin
        .symlink_metadata()
        .is_ok_and(|m| crate::platform::directory(&m))
        || !complete(bin)
    {
        return None;
    }
    let exe = bin.join("node.exe");
    let meta = exe.symlink_metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let (volume, id) = crate::registry::identity(&exe, &meta)?;
    let time = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let cache = home
        .join("cache/node/external")
        .join(format!("{volume}-{id}-{time}"));
    let read = |bytes: &[u8]| {
        let (value, lts): (String, Option<String>) = serde_json::from_slice(bytes).ok()?;
        Some((Version::parse(value).ok()?, lts))
    };
    if let Ok(bytes) = fs::read(&cache)
        && let Some(info) = read(&bytes)
    {
        return Some(info);
    }
    if !probe {
        return None;
    }
    let output = Command::new(exe)
        .current_dir(bin)
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .args([
            "-p",
            "JSON.stringify([process.versions.node,process.release.lts||null])",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let info = read(&output.stdout)?;
    if fs::create_dir_all(cache.parent()?).is_ok() {
        let _ = fs::write(cache, output.stdout);
    }
    Some(info)
}

pub(super) fn resolve_versioned(home: &Path, spec: &Spec, probe: bool) -> Option<(Version, Node)> {
    candidates()
        .into_iter()
        .filter_map(|bin| {
            let (version, lts) = inspect(home, &bin, probe)?;
            accepts(spec, &version, lts.as_deref()).then_some((version, bin))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(version, bin)| {
            let node = Node {
                version: version.to_string(),
                bin,
            };
            (version, node)
        })
}
