use super::{Packages, fetch, graph};
use anyhow::{Context, Result, ensure};
use node_semver::Version;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::Path,
    process::ExitCode,
};

fn metadata(name: &str) -> Result<Value> {
    ensure!(graph::valid_name(name), "invalid registry name");
    let file = tempfile::NamedTempFile::new()?;
    fetch(
        &format!("https://registry.npmjs.org/{}", name.replace('/', "%2f")),
        file.path(),
    )?;
    Ok(serde_json::from_slice(&fs::read(file.path())?)?)
}

type Peers = BTreeMap<String, BTreeSet<String>>;

fn select(name: &str, constraints: &[node_semver::Range], data: &Value) -> Result<Value> {
    let versions = data["versions"]
        .as_object()
        .context("missing registry versions")?;
    let version = versions
        .keys()
        .filter_map(|s| Version::parse(s).ok())
        .filter(|v| !v.is_prerelease() && constraints.iter().all(|range| range.satisfies(v)))
        .max()
        .context("no common stable version")?
        .to_string();
    let info = &data["versions"][&version];
    ensure!(
        info["name"] == name && info["version"] == version,
        "registry identity mismatch for {name}"
    );
    let mut record = json!({"version":version,"resolved":info["dist"]["tarball"],"integrity":info["dist"]["integrity"]});
    for field in [
        "dependencies",
        "optionalDependencies",
        "peerDependencies",
        "peerDependenciesMeta",
        "os",
        "cpu",
        "libc",
        "engines",
        "hasInstallScript",
        "bin",
    ] {
        if let Some(value) = info.get(field) {
            record[field] = value.clone();
        }
    }
    Ok(record)
}

pub fn tree<F>(manifest: &Value, mut resolve: F) -> Result<Packages>
where
    F: FnMut(&str, &str, &str) -> Result<Value>,
{
    let mut packages = Packages::from([(String::new(), graph::root_record(manifest)?)]);
    let mut queue = VecDeque::from([String::new()]);
    while let Some(path) = queue.pop_front() {
        let record = &packages[&path];
        let mut additions = Vec::new();
        for (name, spec) in graph::dependencies(record, path.is_empty())? {
            if let Some((_, existing)) = graph::lookup(&packages, &path, name)
                && graph::matches(name, spec, existing)?
            {
                continue;
            }
            let key = graph::child(&path, name);
            ensure!(
                key.len() < 4096 && packages.len() + additions.len() < 50000,
                "excessive dependency graph"
            );
            additions.push((key, resolve(&path, name, spec)?));
        }
        for (key, record) in additions {
            queue.push_back(key.clone());
            packages.insert(key, record);
        }
    }
    Ok(packages)
}

fn peer_constraints(packages: &Packages) -> Result<Peers> {
    let mut required = Peers::new();
    let mut optional = Vec::new();
    for (path, record) in packages {
        let Some(peers) = record.get("peerDependencies") else {
            continue;
        };
        for (name, spec) in peers.as_object().context("invalid peers")? {
            ensure!(graph::valid_name(name), "invalid peer name");
            let spec = spec.as_str().context("invalid peer range")?;
            if let Some((location, host)) = graph::lookup(packages, graph::parent(path), name)
                && !graph::parent(location).is_empty()
            {
                ensure!(
                    graph::matches(name, spec, host)?,
                    "incompatible nested peer {name}@{spec} for {path}"
                );
                continue;
            }
            if record["peerDependenciesMeta"][name]["optional"] == true {
                optional.push((name, spec));
            } else {
                required
                    .entry(name.clone())
                    .or_default()
                    .insert(spec.into());
            }
        }
    }
    let direct = graph::dependencies(&packages[""], true)?;
    for (name, spec) in optional {
        if required.contains_key(name) || direct.contains_key(name.as_str()) {
            required
                .entry(name.clone())
                .or_default()
                .insert(spec.into());
        }
    }
    Ok(required)
}

pub(super) fn solve(
    dir: &Path,
    manifest: &Value,
    previous: &Packages,
    mut fetch: impl FnMut(&str) -> Result<Value>,
) -> Result<Packages> {
    let mut registry = BTreeMap::new();
    let root = graph::root_record(manifest)?;
    let direct = graph::dependencies(&root, true)?;
    let mut peers = Peers::new();
    let mut visited = BTreeSet::new();
    loop {
        ensure!(
            visited.len() < 32 && visited.insert(peers.clone()),
            "peer constraints do not converge; pin the host explicitly"
        );
        let mut effective = root.clone();
        for name in peers.keys().filter(|n| !direct.contains_key(n.as_str())) {
            effective["dependencies"][name] = "*".into();
        }
        let mut packages = tree(&effective, |path, name, spec| {
            if spec.starts_with("file:") {
                ensure!(
                    path.is_empty(),
                    "transitive file: dependencies are not allowed"
                );
                return super::local::record(dir, name, spec);
            }
            let (real, range) = graph::request(name, spec)?;
            let mut constraints = vec![graph::range(range)?];
            if path.is_empty()
                && let Some(ranges) = peers.get(name)
            {
                for peer in ranges {
                    constraints.push(graph::range(peer)?);
                }
            }
            if let Some((_, locked)) = graph::lookup(previous, path, name)
                && locked["link"] != true
                && locked["name"].as_str().unwrap_or(name) == real
            {
                let version = Version::parse(graph::version(locked)?)?;
                if constraints.iter().all(|r| r.satisfies(&version)) {
                    return Ok(locked.clone());
                }
            }
            let ranges = peers.get(name).filter(|_| path.is_empty());
            let key = (name.to_owned(), spec.to_owned(), ranges.cloned());
            let record = match registry.entry(key) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let mut selected =
                        select(real, &constraints, &fetch(real)?).with_context(|| {
                            let requested = std::iter::once(spec)
                                .chain(ranges.into_iter().flatten().map(String::as_str))
                                .collect::<Vec<_>>()
                                .join(" and ");
                            format!("resolving {name} for {requested}")
                        })?;
                    if real != name {
                        selected["name"] = real.into();
                    }
                    entry.insert(selected)
                }
            };
            Ok(record.clone())
        })?;
        // Auto-installed peers must not become explicit manifest dependencies.
        packages.insert(String::new(), root.clone());
        let next = peer_constraints(&packages)?;
        if next == peers {
            return Ok(packages);
        }
        peers = next;
    }
}

pub fn update(dir: &Path, manifest: &Value, previous: &Packages) -> Result<Packages> {
    solve(dir, manifest, previous, metadata)
}

pub fn outdated(root: &Path) -> Result<ExitCode> {
    let lock = super::load(root)?;
    let mut status = ExitCode::SUCCESS;
    for name in graph::dependencies(&lock.packages[""], true)?.keys() {
        let Some((_, record)) = graph::lookup(&lock.packages, "", name) else {
            continue;
        };
        if record["link"] == true {
            continue;
        }
        let current = graph::version(record)?;
        let data = metadata(record["name"].as_str().unwrap_or(name))?;
        let latest = data["dist-tags"]["latest"]
            .as_str()
            .context("missing latest tag")?;
        if Version::parse(latest)? > Version::parse(current)? {
            println!("{name} {current} -> {latest}");
            status = ExitCode::FAILURE;
        }
    }
    Ok(status)
}
