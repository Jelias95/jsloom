mod metadata;
use super::{Packages, graph};
use anyhow::{Context, Result, ensure};
use metadata::Registry;
use node_semver::Version;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::ExitCode,
};

#[derive(serde::Deserialize)]
struct Metadata<'a> {
    #[serde(borrow)]
    versions: BTreeMap<&'a str, &'a serde_json::value::RawValue>,
}

type Peers = BTreeMap<String, BTreeSet<String>>;

fn select(
    name: &str,
    constraints: &[crate::requirement::Requirement],
    data: &Metadata<'_>,
) -> Result<Value> {
    let version = data
        .versions
        .keys()
        .filter_map(|s| Version::parse(s).ok())
        .filter(|v| !v.is_prerelease() && constraints.iter().all(|range| range.satisfies(v)))
        .max()
        .context("no common stable version")?
        .to_string();
    let raw = data
        .versions
        .get(version.as_str())
        .context("missing selected version")?;
    let mut info: Value = serde_json::from_str(raw.get())?;
    ensure!(
        info["name"] == name && info["version"] == version,
        "registry identity mismatch for {name}"
    );
    let dist = info
        .get("dist")
        .and_then(Value::as_object)
        .context("missing distribution metadata")?;
    let url = dist
        .get("tarball")
        .and_then(Value::as_str)
        .context("missing registry tarball URL")?;
    let mut record = json!({"version":version,"resolved":crate::download::mirror::canonical(url)?,"integrity":dist.get("integrity")});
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
        if let Some(value) = info.get_mut(field) {
            record[field] = value.take();
        }
    }
    Ok(record)
}

struct Edge<'a> {
    path: &'a str,
    name: &'a str,
    spec: &'a str,
    key: String,
    record: Value,
}

pub fn tree<F>(manifest: &Value, mut resolve: F) -> Result<Packages>
where
    F: FnMut(&str, &str, &str) -> Result<Value>,
{
    walk(manifest, |edges| {
        for edge in edges {
            edge.record = resolve(edge.path, edge.name, edge.spec)?;
        }
        Ok(())
    })
}

fn walk(
    manifest: &Value,
    mut resolve: impl FnMut(&mut [Edge<'_>]) -> Result<()>,
) -> Result<Packages> {
    let mut packages = Packages::from([(String::new(), graph::root_record(manifest)?)]);
    let mut frontier = vec![String::new()];
    while !frontier.is_empty() {
        let mut edges = Vec::new();
        for path in &frontier {
            for (name, spec) in graph::dependencies(&packages[path], path.is_empty())? {
                if let Some((_, existing)) = graph::lookup(&packages, path, name)
                    && graph::matches(name, spec, existing)?
                {
                    continue;
                }
                let key = graph::child(path, name);
                ensure!(
                    key.len() < 4096 && packages.len() + edges.len() < 50000,
                    "excessive dependency graph"
                );
                edges.push(Edge {
                    path,
                    name,
                    spec,
                    key,
                    record: Value::Null,
                });
            }
        }
        resolve(&mut edges)?;
        let additions: Vec<_> = edges.into_iter().map(|e| (e.key, e.record)).collect();
        frontier.clear();
        for (key, record) in additions {
            frontier.push(key.clone());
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
    mut fetch: impl FnMut(&Path, &[&str]) -> Result<()>,
) -> Result<Packages> {
    let mut registry = Registry::default();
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
        for (name, ranges) in peers
            .iter()
            .filter(|(n, _)| !direct.contains_key(n.as_str()))
        {
            let spec = ranges.iter().next().context("empty peer constraints")?;
            effective["dependencies"][name] = spec.as_str().into();
        }
        let mut packages = walk(&effective, |edges| {
            let mut pending = BTreeMap::<_, Vec<_>>::new();
            for edge in edges {
                let (path, name, spec) = (edge.path, edge.name, edge.spec);
                if spec.starts_with("file:") {
                    ensure!(
                        path.is_empty(),
                        "transitive file: dependencies are not allowed"
                    );
                    edge.record = super::local::record(dir, name, spec)?;
                    continue;
                }
                let (real, range) = graph::request(name, spec)?;
                let mut constraints = vec![graph::range(range)?];
                if path.is_empty()
                    && let Some(ranges) = peers.get(name)
                {
                    for peer in ranges {
                        let (target, constraint) = graph::request(name, peer)?;
                        ensure!(target == real, "incompatible peer identity for {name}");
                        if peer != spec {
                            constraints.push(graph::range(constraint)?);
                        }
                    }
                }
                if let Some((_, locked)) = graph::lookup(previous, path, name)
                    && locked["link"] != true
                    && locked["name"].as_str().unwrap_or(name) == real
                {
                    let version = Version::parse(graph::version(locked)?)?;
                    if constraints.iter().all(|r| r.satisfies(&version)) {
                        edge.record = locked.clone();
                        continue;
                    }
                }
                pending.entry(real).or_default().push((edge, constraints));
            }
            registry.load(pending.keys().copied(), &mut fetch)?;
            for (real, requests) in pending {
                let bytes = registry.read(real)?;
                let data: Metadata<'_> = serde_json::from_slice(&bytes)
                    .with_context(|| format!("invalid metadata for {real}"))?;
                for (edge, constraints) in requests {
                    let (name, spec) = (edge.name, edge.spec);
                    let mut selected = select(real, &constraints, &data).with_context(|| {
                        let ranges = peers.get(name).filter(|_| edge.path.is_empty());
                        let requested = std::iter::once(spec)
                            .chain(ranges.into_iter().flatten().map(String::as_str))
                            .collect::<Vec<_>>()
                            .join(" and ");
                        format!("resolving {name} for {requested}")
                    })?;
                    if real != name {
                        selected["name"] = real.into();
                    }
                    edge.record = selected;
                }
            }
            Ok(())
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
    solve(dir, manifest, previous, metadata::fetch)
}

pub fn outdated(root: &Path) -> Result<ExitCode> {
    let lock = super::load(root)?;
    let mut status = ExitCode::SUCCESS;
    let mut checks = Vec::new();
    for name in graph::dependencies(&lock.packages[""], true)?.keys() {
        let Some((_, record)) = graph::lookup(&lock.packages, "", name) else {
            continue;
        };
        if record["link"] == true {
            continue;
        }
        let current = graph::version(record)?;
        checks.push((*name, current, record["name"].as_str().unwrap_or(name)));
    }
    let mut registry = Registry::default();
    registry.load(checks.iter().map(|&(_, _, real)| real), metadata::fetch)?;
    #[derive(serde::Deserialize)]
    struct Tags {
        #[serde(rename = "dist-tags")]
        tags: Latest,
    }
    #[derive(serde::Deserialize)]
    struct Latest {
        latest: String,
    }
    for (name, current, real) in checks {
        let latest = serde_json::from_slice::<Tags>(&registry.read(real)?)?
            .tags
            .latest;
        if Version::parse(&latest)? > Version::parse(current)? {
            println!("{name} {current} -> {latest}");
            status = ExitCode::FAILURE;
        }
    }
    Ok(status)
}
