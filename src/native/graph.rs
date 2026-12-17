use super::{Packages, store};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub const GROUPS: [&str; 3] = ["dependencies", "devDependencies", "optionalDependencies"];
const PEERS: &str = "peerDependencies";

pub fn valid_name(name: &str) -> bool {
    fn part(text: &str) -> bool {
        #[cfg(windows)]
        let portable = crate::platform::valid_component(text.as_ref());
        #[cfg(unix)]
        let portable = true;
        portable
            && !text.is_empty()
            && !text.starts_with(['.', '-'])
            && text != "node_modules"
            && text
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-~".contains(&c))
    }
    name.len() <= 214
        && match name.strip_prefix('@') {
            Some(scoped) => scoped
                .split_once('/')
                .is_some_and(|(org, name)| part(org) && part(name)),
            None => part(name),
        }
}

pub fn name(path: &str) -> Result<&str> {
    let (_, last) = path
        .rsplit_once("node_modules/")
        .context("invalid package path")?;
    ensure!(valid_name(last), "invalid package path {path:?}");
    Ok(last)
}

pub fn child(path: &str, name: &str) -> String {
    if path.is_empty() {
        format!("node_modules/{name}")
    } else {
        format!("{path}/node_modules/{name}")
    }
}

pub(super) fn parent(path: &str) -> &str {
    path.rsplit_once("/node_modules/")
        .map_or("", |(dir, _)| dir)
}

pub fn lookup<'a>(
    packages: &'a Packages,
    mut from: &str,
    dep: &str,
) -> Option<(&'a str, &'a Value)> {
    loop {
        if let Some((key, value)) = packages.get_key_value(&child(from, dep)) {
            return Some((key, value));
        }
        if from.is_empty() {
            return None;
        }
        from = parent(from);
    }
}

pub fn root_record(manifest: &Value) -> Result<Value> {
    ensure!(manifest.is_object(), "invalid package.json");
    for field in [
        "workspaces",
        "overrides",
        "resolutions",
        "pnpm",
        "bundledDependencies",
        "bundleDependencies",
        "packageExtensions",
    ] {
        ensure!(
            manifest.get(field).is_none(),
            "native mode cannot preserve {field}; use compatibility mode"
        );
    }
    let mut record = Map::new();
    for key in GROUPS.into_iter().chain([
        PEERS,
        "peerDependenciesMeta",
        "name",
        "version",
        "license",
        "engines",
        "bin",
    ]) {
        if let Some(value) = manifest.get(key) {
            record.insert(key.into(), value.clone());
        }
    }
    Ok(Value::Object(record))
}

pub fn dependencies(record: &Value, root: bool) -> Result<BTreeMap<&str, &str>> {
    let mut result = BTreeMap::new();
    for section in GROUPS {
        if !root && section == "devDependencies" {
            continue;
        }
        if let Some(values) = record.get(section) {
            for (key, spec) in values
                .as_object()
                .with_context(|| format!("invalid {section}"))?
            {
                ensure!(valid_name(key), "invalid dependency name {key:?}");
                result.insert(
                    key.as_str(),
                    spec.as_str()
                        .context("expected a string dependency specifier")?,
                );
            }
        }
    }
    Ok(result)
}

pub fn range(spec: &str) -> Result<node_semver::Range> {
    ensure!(spec.len() <= 512, "dependency specifier too long");
    crate::node::validate_range(spec)
        .with_context(|| format!("unsupported package range {spec:?}"))?;
    Ok(node_semver::Range::parse(spec)?)
}

pub(super) fn split_spec(text: &str) -> Result<(&str, &str)> {
    let at = if let Some(scoped) = text.strip_prefix('@') {
        scoped.find('@').map(|i| i + 1)
    } else {
        text.find('@')
    };
    let (name, spec) = match at {
        Some(i) => (&text[..i], &text[i + 1..]),
        None => (text, "*"),
    };
    ensure!(
        valid_name(name) && !spec.is_empty(),
        "invalid package specifier {text:?}"
    );
    Ok((name, spec))
}

pub(super) fn request<'a>(name: &'a str, spec: &'a str) -> Result<(&'a str, &'a str)> {
    let Some(alias) = spec.strip_prefix("npm:") else {
        return Ok((name, spec));
    };
    ensure!(
        !alias.is_empty() && spec.len() <= 768,
        "invalid npm alias {spec:?}"
    );
    let (real, range) = split_spec(alias).with_context(|| format!("invalid npm alias {spec:?}"))?;
    ensure!(!range.starts_with("npm:"), "invalid npm alias {spec:?}");
    Ok((real, range))
}

pub(super) fn exact_spec(name: &str, spec: &str, version: &str) -> Result<String> {
    let (real, _) = request(name, spec)?;
    Ok(if real == name {
        version.into()
    } else {
        format!("npm:{real}@{version}")
    })
}

pub(super) fn matches(name: &str, spec: &str, record: &Value) -> Result<bool> {
    let (real, range) = request(name, spec)?;
    if real != record["name"].as_str().unwrap_or(name) {
        return Ok(false);
    }
    satisfies(range, record)
}

pub fn satisfies(spec: &str, record: &Value) -> Result<bool> {
    if let Some(relative) = spec.strip_prefix("file:") {
        return Ok(record["link"] == true && record["resolved"] == relative);
    }
    Ok(range(spec)?.satisfies(&node_semver::Version::parse(version(record)?)?))
}

pub fn version(record: &Value) -> Result<&str> {
    record["version"].as_str().context("missing locked version")
}

fn supported(record: &Value, libc: &str) -> Result<bool> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    for (key, target) in [
        ("os", crate::platform::NPM_OS),
        ("cpu", arch),
        ("libc", libc),
    ] {
        if target.is_empty() {
            continue;
        }
        let Some(field) = record.get(key) else {
            continue;
        };
        let values = field.as_array().context("invalid platform constraint")?;
        if values
            .iter()
            .any(|v| v.as_str().and_then(|s| s.strip_prefix('!')) == Some(target))
            || (!values.iter().any(|v| v == target || v == "any")
                && values
                    .iter()
                    .any(|v| !v.as_str().is_some_and(|s| s.starts_with('!'))))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn same_inputs(left: &Value, right: &Value) -> bool {
    let empty = |v: &Value| v.is_null() || v.as_object().is_some_and(serde_json::Map::is_empty);
    GROUPS
        .into_iter()
        .chain([PEERS, "peerDependenciesMeta"])
        .all(|key| left[key] == right[key] || (empty(&left[key]) && empty(&right[key])))
}

pub fn validate<'a>(manifest: &Value, packages: &'a Packages) -> Result<BTreeSet<&'a str>> {
    validate_for(manifest, packages, crate::platform::libc())
}

pub fn validate_for<'a>(
    manifest: &Value,
    packages: &'a Packages,
    libc: &str,
) -> Result<BTreeSet<&'a str>> {
    let root = root_record(manifest)?;
    let locked = packages.get("").context("missing root package")?;
    ensure!(
        locked.is_object() && same_inputs(&root, locked),
        "dependencies out of sync with lockfile; update it before migration"
    );
    let direct = dependencies(&root, true)?;
    for (path, record) in packages.iter().filter(|(p, _)| !p.is_empty()) {
        let package = name(path)?;
        let dir = parent(path);
        ensure!(
            path.len() <= 4096 && child(dir, package) == *path && packages.contains_key(dir),
            "invalid package path {path:?}"
        );
        ensure!(
            packages[dir]["link"] != true,
            "cannot install inside a linked package"
        );
        if record["link"] == true {
            ensure!(
                dir.is_empty()
                    && record["name"] == package
                    && direct.get(package).is_some_and(|spec| spec
                        .strip_prefix("file:")
                        .is_some_and(|path| record["resolved"] == path)),
                "unmatched local link: {path}"
            );
            continue;
        }
        let real = record["name"].as_str().unwrap_or(package);
        ensure!(
            valid_name(real) && record["inBundle"] != true,
            "invalid package name or bundle: {path}"
        );
        store::source(real, record).with_context(|| format!("invalid artifact for {path}"))?;
    }
    let mut active = BTreeSet::new();
    let mut reachable = BTreeSet::new();
    let mut pending = VecDeque::from([("", true)]);
    while let Some((path, live)) = pending.pop_front() {
        let new = reachable.insert(path);
        if live {
            if !active.insert(path) {
                continue;
            }
        } else if !new {
            continue;
        }
        let record = &packages[path];
        let mut edges = dependencies(record, path.is_empty())?;
        if let Some(peers) = record.get(PEERS) {
            for (key, range) in peers.as_object().context("invalid peers")? {
                ensure!(valid_name(key), "invalid peer name");
                ensure!(
                    path.is_empty() || !packages.contains_key(&child(path, key)),
                    "peer {key} must be visible from the parent of {path}"
                );
                if record["peerDependenciesMeta"][key]["optional"] == true
                    && lookup(packages, path, key).is_none()
                {
                    continue;
                }
                let spec = range.as_str().context("invalid peer specifier")?;
                if let Some(existing) = edges.insert(key, spec) {
                    let (_, target) =
                        lookup(packages, path, key).context("missing peer dependency")?;
                    ensure!(matches(key, existing, target)?, "peer conflict for {key}");
                }
            }
        }
        for (dep, spec) in edges {
            ensure!(
                path.is_empty() || !spec.starts_with("file:"),
                "transitive file: dependency {dep} is not allowed"
            );
            let Some((next, target)) = lookup(packages, path, dep) else {
                bail!("missing {dep}@{spec} required by {path:?}")
            };
            let actual = version(target)?;
            ensure!(
                matches(dep, spec, target)?,
                "{dep}@{actual} does not satisfy {spec} for {path:?}"
            );
            let enabled = live && supported(target, libc)?;
            ensure!(
                !live || enabled || record["optionalDependencies"].get(dep).is_some(),
                "unsupported platform for {next}"
            );
            pending.push_back((next, enabled));
        }
    }
    ensure!(
        reachable.len() == packages.len(),
        "orphaned lockfile entries; regenerate the source lockfile"
    );
    active.remove("");
    Ok(active)
}
