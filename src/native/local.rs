use super::{MANIFEST, Packages, graph, read};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};

pub fn target(root: &Path, spec: &str) -> Result<PathBuf> {
    let relative = spec
        .strip_prefix("file:")
        .context("expected file: directory")?;
    let mut path = root.to_path_buf();
    let mut entered = false;
    for part in Path::new(relative).components() {
        match part {
            Component::ParentDir if !entered => ensure!(path.pop(), "invalid local path"),
            Component::CurDir => (),
            Component::Normal(name) if name != "node_modules" && name != ".git" => {
                entered = true;
                path.push(name);
                ensure!(
                    crate::platform::directory(
                        &path
                            .symlink_metadata()
                            .with_context(|| format!("opening {spec}"))?
                    ),
                    "{spec} must be a directory without symlink redirects"
                );
            }
            _ => anyhow::bail!("use a relative file: directory without embedded traversal: {spec}"),
        }
    }
    ensure!(
        entered && !root.starts_with(&path),
        "cannot link a project to itself or an ancestor"
    );
    Ok(path)
}

pub(super) fn record(root: &Path, name: &str, spec: &str) -> Result<Value> {
    let bytes = read(&target(root, spec)?, MANIFEST)?;
    let data: Value = serde_json::from_slice(&bytes)?;
    ensure!(data["name"] == name, "{spec} does not provide {name}");
    let version = graph::version(&data)?;
    node_semver::Version::parse(version)?;
    Ok(
        json!({"name":name, "version":version, "link":true, "resolved":&spec[5..],
        "manifestSha256":format!("{:x}", Sha256::digest(bytes))}),
    )
}

pub(super) fn add_spec(root: &Path, item: &str) -> Result<(String, String)> {
    let spec = if item.starts_with("file:") {
        item.to_owned()
    } else {
        format!("file:{item}")
    };
    let manifest: Value = serde_json::from_slice(&read(&target(root, &spec)?, MANIFEST)?)?;
    let name = manifest["name"]
        .as_str()
        .context("missing local package name")?;
    Ok((name.to_owned(), spec))
}

pub(super) fn import(root: &Path, manifest: &Value, packages: &mut Packages) -> Result<()> {
    for (name, spec) in graph::dependencies(manifest, true)? {
        let Some(relative) = spec.strip_prefix("file:") else {
            continue;
        };
        let key = graph::child("", name);
        let link = packages.get(&key).context("missing npm link")?;
        let resolved = link["resolved"].as_str().context("missing npm link path")?;
        let relative = relative.trim_start_matches("./").trim_end_matches('/');
        ensure!(
            link["link"] == true && resolved == relative,
            "npm link mismatch for {name}"
        );
        let entry = record(root, name, spec)?;
        let linked = packages
            .remove(relative)
            .context("missing npm local package metadata")?;
        ensure!(
            linked["version"] == entry["version"] && linked.get("name").is_none_or(|n| n == name),
            "stale npm link for {name}"
        );
        let prefix = format!("{relative}/node_modules/");
        packages.retain(|path, _| !path.starts_with(&prefix));
        packages.insert(key, entry);
    }
    Ok(())
}

pub(super) fn export(root: &Path, packages: &mut Packages) -> Result<()> {
    let links: Vec<_> = graph::dependencies(&packages[""], true)?
        .into_iter()
        .filter(|(_, spec)| spec.starts_with("file:"))
        .map(|(name, spec)| (name.to_owned(), spec.to_owned()))
        .collect();
    for (name, spec) in links {
        let key = graph::child("", &name);
        ensure!(
            record(root, &name, &spec)? == packages[&key],
            "stale local package {name}; run jsl sync"
        );
        let relative = spec[5..].trim_start_matches("./").trim_end_matches('/');
        let data: Value = serde_json::from_slice(&read(&target(root, &spec)?, MANIFEST)?)?;
        let mut entry = json!({});
        for field in [
            "name",
            "version",
            "license",
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
            "peerDependenciesMeta",
            "bin",
            "engines",
        ] {
            if let Some(value) = data.get(field) {
                entry[field] = value.clone();
            }
        }
        ensure!(
            packages.insert(relative.into(), entry).is_none(),
            "conflicting local export path"
        );
        packages.insert(key, json!({"link": true, "resolved": relative}));
    }
    Ok(())
}

pub fn specs(data: &Value) -> Vec<(String, String)> {
    graph::GROUPS
        .iter()
        .filter_map(|k| data[*k].as_object())
        .flat_map(|group| group.iter())
        .filter_map(|(name, v)| {
            let spec = v.as_str()?;
            (spec.starts_with("file:") && graph::valid_name(name))
                .then(|| (name.clone(), spec.to_owned()))
        })
        .collect()
}

pub fn stamp(hash: &mut Sha256, root: &Path, name: &str, spec: &str) {
    hash.update([0]);
    match target(root, spec).and_then(|path| {
        let link = root.join("node_modules").join(name);
        #[cfg(unix)]
        let matches = link.read_link().is_ok_and(|p| p == path);
        #[cfg(windows)]
        let matches = junction::exists(&link).unwrap_or(false)
            && crate::platform::canonicalize(&link).is_ok_and(|p| p == path);
        hash.update([u8::from(matches)]);
        read(&path, MANIFEST)
    }) {
        Ok(data) => hash.update(Sha256::digest(data)),
        Err(_) => hash.update(b"missing local manifest"),
    }
}
