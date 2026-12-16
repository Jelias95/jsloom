use super::{Packages, graph};
use std::{
    collections::{BTreeSet, HashMap},
    env, fs,
    path::PathBuf,
};

fn directory() -> Option<PathBuf> {
    if crate::node::managed_only() {
        return None;
    }
    let path = if let Some(path) = env::var_os("YARN_CACHE_FOLDER") {
        PathBuf::from(path)
    } else if cfg!(windows) {
        PathBuf::from(env::var_os("LOCALAPPDATA")?).join("Yarn/Cache")
    } else if cfg!(target_os = "macos") {
        PathBuf::from(env::var_os("HOME")?).join("Library/Caches/Yarn")
    } else if let Some(cache) = env::var_os("XDG_CACHE_HOME") {
        PathBuf::from(cache).join("yarn")
    } else {
        PathBuf::from(env::var_os("HOME")?).join(".cache/yarn")
    };
    path.is_absolute().then(|| path.join("v6"))
}

fn slug(name: &str, version: &str) -> String {
    let mut key = String::with_capacity(5 + name.len() + version.len());
    key.push_str("npm");
    for part in name.split(|c: char| !(c == '@' || c.is_ascii_lowercase() || c.is_ascii_digit())) {
        if !part.is_empty() {
            key.push('-');
            key.push_str(part);
        }
    }
    key.push('-');
    key.push_str(version);
    key
}

pub(super) fn archives<'a>(
    packages: &'a Packages,
    active: &BTreeSet<&str>,
) -> HashMap<&'a str, PathBuf> {
    let mut paths = HashMap::new();
    let Some(entries) = directory().and_then(|dir| fs::read_dir(dir).ok()) else {
        return paths;
    };
    let mut wanted = HashMap::<_, Vec<_>>::new();
    for &path in active {
        let record = &packages[path];
        if record["link"] == true {
            continue;
        }
        let Some(name) = record["name"].as_str().or_else(|| graph::name(path).ok()) else {
            continue;
        };
        if graph::valid_name(name)
            && let (Ok(version), Some(url)) = (graph::version(record), record["resolved"].as_str())
        {
            let candidates = wanted.entry(slug(name, version)).or_default();
            if !candidates.contains(&(name, url)) {
                candidates.push((name, url));
            }
        }
    }
    for entry in entries.flatten() {
        let file = entry.file_name();
        let Some((slug, hash)) = file
            .to_str()
            .and_then(|s| s.strip_suffix("-integrity"))
            .and_then(|s| s.rsplit_once('-'))
        else {
            continue;
        };
        if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Some(candidates) = wanted.get_mut(slug) else {
            continue;
        };
        candidates.retain(|&(name, url)| {
            let archive = entry
                .path()
                .join("node_modules")
                .join(name)
                .join(".yarn-tarball.tgz");
            if !archive.symlink_metadata().is_ok_and(|m| m.is_file()) {
                return true;
            }
            paths.insert(url, archive);
            false
        });
        if candidates.is_empty() {
            wanted.remove(slug);
            if wanted.is_empty() {
                break;
            }
        }
    }
    paths
}
