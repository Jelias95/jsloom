use super::{Packages, graph, resolve};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeSet;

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
                pinned[group][name] = dep["version"].clone();
            }
        }
    }
    let mut used = BTreeSet::new();
    let mut packages = resolve::tree(&pinned, |_, name, version| {
        ensure!(
            node_semver::Version::parse(version)?.to_string() == version,
            "unsupported pnpm snapshot {name}@{version}"
        );
        let id = format!("{name}@{version}");
        let pkg = &lock["packages"][&id];
        let snapshot = &lock["snapshots"][&id];
        ensure!(
            snapshot.is_object() && pkg.is_object(),
            "missing pnpm snapshot {id}"
        );
        ensure!(
            pkg.get("peerDependencies").is_none()
                && pkg["requiresBuild"] != true
                && pkg["resolution"].as_object().is_some_and(|m| m.len() == 1),
            "unsupported pnpm resolution {id}"
        );
        used.insert(id);
        let mut record = json!({"version":version,"resolved":super::store::url(name,version),"integrity":pkg["resolution"]["integrity"]});
        for (from, keys) in [
            (pkg, &["os", "cpu", "libc", "engines"][..]),
            (snapshot, &["dependencies", "optionalDependencies"][..]),
        ] {
            for key in keys {
                if let Some(value) = from.get(key) {
                    record[key] = value.clone();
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
