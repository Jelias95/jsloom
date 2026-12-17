use super::{Packages, graph, resolve};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

type Snapshots<'a> = BTreeMap<&'a str, &'a str>;

fn base(reference: &str) -> &str {
    reference
        .split_once('(')
        .map_or(reference, |(base, _)| base)
}

fn exact<'a>(snapshots: &Snapshots<'_>, name: &str, reference: &'a str) -> Result<&'a str> {
    let version = base(reference);
    let id = format!("{name}@{version}");
    ensure!(
        snapshots
            .get(id.as_str())
            .is_some_and(|full| full[id.len()..] == reference[version.len()..]),
        "missing or mismatched pnpm snapshot {name}@{reference}"
    );
    Ok(version)
}

fn dependency(snapshots: &Snapshots<'_>, name: &str, reference: &str) -> Result<Value> {
    if base(reference).contains('@') {
        let (real, version) = graph::split_spec(reference)?;
        let version = exact(snapshots, real, version)?;
        return Ok(format!("npm:{real}@{version}").into());
    }
    Ok(exact(snapshots, name, reference)?.into())
}

// A peer can itself be peer-qualified, e.g. (react-dom@18.3.1(react@18.3.1)).
fn context(id: &str) -> Result<BTreeMap<&str, &str>> {
    let mut peers = BTreeMap::new();
    let mut rest = &id[base(id).len()..];
    while !rest.is_empty() {
        let body = rest
            .strip_prefix('(')
            .context("invalid pnpm peer context")?;
        let mut depth = 0;
        let end = body
            .find(|c| {
                match c {
                    '(' => depth += 1,
                    ')' if depth == 0 => return true,
                    ')' => depth -= 1,
                    _ => (),
                }
                false
            })
            .context("unterminated pnpm peer context")?;
        let peer = &body[..end];
        let (name, _) = base(peer).rsplit_once('@').context("invalid pnpm peer")?;
        ensure!(
            graph::valid_name(name) && peers.insert(name, &peer[name.len() + 1..]).is_none(),
            "invalid or duplicate pnpm peer for {id}"
        );
        rest = &body[end + 1..];
    }
    Ok(peers)
}

fn validate_context(packages: &Packages, snapshots: &Snapshots<'_>, lock: &Value) -> Result<()> {
    for (path, record) in packages.iter().filter(|(p, _)| !p.is_empty()) {
        let name = record["name"].as_str().unwrap_or(graph::name(path)?);
        let id = format!("{name}@{}", graph::version(record)?);
        let full = snapshots
            .get(id.as_str())
            .context("unknown pnpm snapshot")?;
        let snapshot = &lock["snapshots"][*full];
        let mut peers = context(full)?;
        let mut check = |name: &str, direct: bool| -> Result<()> {
            let pinned = peers.remove(name);
            if direct {
                let dependency = snapshot["dependencies"]
                    .get(name)
                    .or_else(|| snapshot["optionalDependencies"].get(name));
                ensure!(
                    dependency.and_then(Value::as_str) == pinned,
                    "inconsistent pnpm peer edge {name} in {full}"
                );
            }
            let host = graph::lookup(packages, graph::parent(path), name);
            let matches = match (host, pinned) {
                (Some((_, host)), Some(reference)) => {
                    graph::version(host)? == exact(snapshots, name, reference)?
                }
                (None, None) => !direct || record["peerDependenciesMeta"][name]["optional"] == true,
                _ => false,
            };
            ensure!(matches, "cannot preserve pnpm peer {name} for {full}");
            Ok(())
        };
        if let Some(declared) = record.get("peerDependencies") {
            for name in declared.as_object().context("invalid pnpm peers")?.keys() {
                check(name, true)?;
            }
        }
        if let Some(transitive) = snapshot.get("transitivePeerDependencies") {
            for name in transitive
                .as_array()
                .context("invalid transitive pnpm peers")?
            {
                check(
                    name.as_str().context("invalid transitive pnpm peer")?,
                    false,
                )?;
            }
        }
        ensure!(peers.is_empty(), "unmapped pnpm peer context for {full}");
    }
    Ok(())
}

pub fn import(bytes: &[u8], manifest: &Value) -> Result<Packages> {
    let lock: Value = serde_yaml_ng::from_slice(bytes)?;
    ensure!(
        lock["lockfileVersion"] == "9.0",
        "expected pnpm lockfile v9"
    );
    for key in [
        "patchedDependencies",
        "overrides",
        "catalogs",
        "packageExtensionsChecksum",
        "pnpmfileChecksum",
    ] {
        ensure!(lock.get(key).is_none(), "cannot translate pnpm {key}");
    }
    let importers = lock["importers"]
        .as_object()
        .context("missing lockfile importers")?;
    ensure!(
        importers.len() == 1 && importers.contains_key("."),
        "pnpm workspace migration is not supported"
    );
    let importer = &importers["."];
    let mut snapshots = Snapshots::new();
    if let Some(entries) = lock["snapshots"].as_object() {
        for full in entries.keys() {
            ensure!(
                snapshots.insert(base(full), full).is_none(),
                "multiple pnpm peer contexts for {}; use jsl sync",
                base(full)
            );
        }
    }
    let mut hosts = BTreeMap::new();
    let mut pinned = graph::root_record(manifest)?;
    for group in graph::GROUPS {
        let count = |v: &Value| v.as_object().map_or(0, serde_json::Map::len);
        ensure!(
            count(&importer[group]) == count(&manifest[group]),
            "{group} out of sync with pnpm lock"
        );
        if let Some(edges) = manifest[group].as_object() {
            for (name, spec) in edges {
                let dep = &importer[group][name];
                ensure!(
                    dep["specifier"] == *spec,
                    "{name} out of sync with pnpm lock"
                );
                let reference = dep["version"].as_str().context("missing pnpm version")?;
                pinned[group][name] = dependency(&snapshots, name, reference)?;
                for (peer, reference) in context(reference)? {
                    let version = exact(&snapshots, peer, reference)?;
                    ensure!(
                        hosts
                            .insert(peer, version)
                            .is_none_or(|other| other == version),
                        "conflicting root pnpm peer {peer}"
                    );
                }
            }
        }
    }
    if lock["settings"]["autoInstallPeers"] == true {
        for (name, version) in hosts {
            if graph::GROUPS
                .iter()
                .all(|group| pinned[*group].get(name).is_none())
            {
                pinned["dependencies"][name] = version.into();
            }
        }
    }
    let mut used = BTreeSet::new();
    let mut packages = resolve::tree(&pinned, |_, alias, spec| {
        let (name, version) = graph::request(alias, spec)?;
        ensure!(
            node_semver::Version::parse(version)?.to_string() == version,
            "unsupported pnpm snapshot {name}@{version}"
        );
        let id = format!("{name}@{version}");
        let pkg = &lock["packages"][&id];
        let full = snapshots
            .get(id.as_str())
            .context("unknown pnpm snapshot")?;
        let snapshot = &lock["snapshots"][*full];
        ensure!(
            snapshot.is_object() && pkg.is_object(),
            "missing pnpm snapshot {id}"
        );
        ensure!(
            pkg["requiresBuild"] != true
                && pkg["resolution"].as_object().is_some_and(|m| m.len() == 1),
            "unsupported pnpm resolution {id}"
        );
        used.insert(id);
        let mut record = json!({"version":version,"resolved":super::store::url(name,version),"integrity":pkg["resolution"]["integrity"]});
        if name != alias {
            record["name"] = name.into();
        }
        for key in [
            "os",
            "cpu",
            "libc",
            "engines",
            "peerDependencies",
            "peerDependenciesMeta",
        ] {
            if let Some(value) = pkg.get(key) {
                record[key] = value.clone();
            }
        }
        for group in ["dependencies", "optionalDependencies"] {
            if let Some(edges) = snapshot.get(group) {
                for (dep, reference) in edges.as_object().context("invalid pnpm dependencies")? {
                    record[group][dep] = dependency(
                        &snapshots,
                        dep,
                        reference.as_str().context("invalid pnpm reference")?,
                    )?;
                }
            }
        }
        Ok(record)
    })?;
    for field in ["packages", "snapshots"] {
        ensure!(
            lock[field].as_object().map_or(0, serde_json::Map::len) == used.len(),
            "unmapped pnpm {field} entries"
        );
    }
    packages.insert(String::new(), graph::root_record(manifest)?);
    validate_context(&packages, &snapshots, &lock)?;
    Ok(packages)
}

pub fn export(packages: &Packages) -> Result<Vec<u8>> {
    let mut lock = json!({"lockfileVersion":"9.0","settings":{"autoInstallPeers":true,"excludeLinksFromLockfile":false},"importers":{".":{}},"packages":{},"snapshots":{}});
    for (path, record) in packages {
        ensure!(
            record.get("peerDependencies").is_none(),
            "cannot translate peer contexts into pnpm snapshots"
        );
        let mut snapshot = json!({});
        for group in graph::GROUPS {
            if !path.is_empty() && group == "devDependencies" {
                continue;
            }
            if let Some(deps) = record[group].as_object() {
                for (name, spec) in deps {
                    let (_, target) =
                        graph::lookup(packages, path, name).context("missing package")?;
                    let v = graph::version(target)?;
                    snapshot[group][name] = if path.is_empty() {
                        json!({"specifier":spec,"version":v})
                    } else {
                        json!(v)
                    };
                }
            }
        }
        if path.is_empty() {
            lock["importers"]["."] = snapshot;
            continue;
        }
        let id = format!("{}@{}", graph::name(path)?, graph::version(record)?);
        let mut pkg = json!({"resolution":{"integrity":record["integrity"]}});
        for field in ["os", "cpu", "libc", "engines"] {
            if let Some(v) = record.get(field) {
                pkg[field] = v.clone();
            }
        }
        if record.get("bin").is_some() {
            pkg["hasBin"] = true.into();
        }
        ensure!(
            lock["snapshots"].get(&id).is_none()
                || (lock["snapshots"][&id] == snapshot && lock["packages"][&id] == pkg),
            "ambiguous pnpm snapshot {id}"
        );
        lock["packages"][&id] = pkg;
        lock["snapshots"][&id] = snapshot;
    }
    Ok(serde_yaml_ng::to_string(&lock)?.into_bytes())
}
