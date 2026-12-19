use super::{Packages, graph, resolve, store};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

fn token(text: &str) -> Result<String> {
    if text.starts_with('"') {
        return Ok(serde_json::from_str(text)?);
    }
    ensure!(
        !text.is_empty() && !text.contains(char::is_whitespace),
        "invalid Yarn token"
    );
    Ok(text.into())
}

fn parse(text: &str) -> Result<BTreeMap<String, Value>> {
    ensure!(
        text.lines().any(|line| line == "# yarn lockfile v1"),
        "only Yarn Classic v1 is supported"
    );
    let mut records = BTreeMap::new();
    let mut lines = text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .peekable();
    while let Some(header) = lines.next() {
        let selectors = header.strip_suffix(':').context("expected Yarn selector")?;
        let mut record = json!({});
        let mut group = None;
        while let Some(line) = lines.next_if(|s| s.starts_with("  ")) {
            let body = &line[2..];
            if let Some(dep) = body.strip_prefix("  ") {
                let (name, spec) = dep.split_once(' ').context("invalid Yarn dependency")?;
                let section = group.context("missing Yarn dependency group")?;
                let key = token(name)?;
                ensure!(
                    record[section].get(&key).is_none(),
                    "duplicate dependency {key}"
                );
                record[section][key] = token(spec)?.into();
            } else if let Some(section) = body.strip_suffix(':') {
                ensure!(
                    matches!(section, "dependencies" | "optionalDependencies"),
                    "unsupported Yarn field {section}"
                );
                group = Some(section);
            } else {
                group = None;
                let (key, value) = body.split_once(' ').context("invalid Yarn record")?;
                ensure!(
                    matches!(key, "version" | "resolved" | "integrity")
                        && record.get(key).is_none(),
                    "unexpected Yarn field {key}"
                );
                record[key] = token(value)?.into();
            }
        }
        for selector in selectors.split(", ") {
            let selector = token(selector)?;
            let (name, spec) = graph::split_spec(&selector)?;
            let (real, range) = graph::request(name, spec)?;
            ensure!(
                graph::satisfies(range, &record)?,
                "invalid Yarn resolution for {selector}"
            );
            let url = store::url(real, graph::version(&record)?);
            let raw = record["resolved"]
                .as_str()
                .context("missing Yarn URL")?
                .split('#')
                .next()
                .unwrap();
            ensure!(
                crate::download::mirror::canonical(raw)? == url
                    || raw == url.replace("registry.npmjs.org/", "registry.yarnpkg.com/"),
                "non-registry Yarn source for {selector}"
            );
            let mut resolved = record.clone();
            resolved["resolved"] = url.into();
            if name != real {
                resolved["name"] = real.into();
            }
            ensure!(
                records.insert(selector, resolved).is_none(),
                "duplicate Yarn selector"
            );
        }
    }
    Ok(records)
}

pub fn import(bytes: &[u8], manifest: &Value) -> Result<Packages> {
    let records = parse(std::str::from_utf8(bytes)?)?;
    let mut pinned = BTreeMap::new();
    let mut used = BTreeSet::new();
    let mut pin = |record: &mut Value| -> Result<()> {
        for group in graph::GROUPS {
            if let Some(edges) = record.get_mut(group).and_then(Value::as_object_mut) {
                for (name, spec) in edges {
                    let range = spec.as_str().context("invalid Yarn range")?;
                    let selector = format!("{name}@{range}");
                    let resolved = records
                        .get(&selector)
                        .with_context(|| format!("missing Yarn selector {selector}"))?;
                    *spec = graph::exact_spec(name, range, graph::version(resolved)?)?.into();
                    used.insert(selector);
                }
            }
        }
        Ok(())
    };
    let mut root = graph::root_record(manifest)?;
    pin(&mut root)?;
    for (selector, record) in &records {
        let (name, spec) = graph::split_spec(selector)?;
        let exact_spec = graph::exact_spec(name, spec, graph::version(record)?)?;
        let key = format!("{name}@{exact_spec}");
        let mut exact = record.clone();
        pin(&mut exact)?;
        match pinned.entry(key) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(exact);
            }
            std::collections::btree_map::Entry::Occupied(slot) => ensure!(
                slot.get() == &exact,
                "conflicting Yarn resolutions for {selector}"
            ),
        }
    }
    ensure!(records.len() == used.len(), "unused Yarn selectors");
    let mut packages = resolve::tree(&root, |_, name, version| {
        pinned
            .get(&format!("{name}@{version}"))
            .cloned()
            .context("missing Yarn entry")
    })?;
    packages.insert(String::new(), graph::root_record(manifest)?);
    Ok(packages)
}

pub fn export(packages: &Packages) -> Result<Vec<u8>> {
    let mut entries = BTreeMap::new();
    for (path, record) in packages {
        ensure!(
            record.get("peerDependencies").is_none(),
            "cannot encode peer constraints in Yarn Classic"
        );
        for (name, spec) in graph::dependencies(record, path.is_empty())? {
            let (_, target) = graph::lookup(packages, path, name).context("missing Yarn target")?;
            let selector = format!("{name}@{spec}");
            if let Some(other) = entries.insert(selector, target) {
                ensure!(other == target, "ambiguous Yarn resolution for {name}");
            }
        }
    }
    let mut out = String::from("# yarn lockfile v1\n");
    for (selector, record) in entries {
        writeln!(out, "\n{}:", serde_json::to_string(&selector)?)?;
        for field in ["version", "resolved", "integrity"] {
            writeln!(out, "  {field} {}", record[field])?;
        }
        for group in ["dependencies", "optionalDependencies"] {
            if let Some(edges) = record[group].as_object().filter(|m| !m.is_empty()) {
                writeln!(out, "  {group}:")?;
                for (name, spec) in edges {
                    writeln!(out, "    {} {spec}", serde_json::to_string(name)?)?;
                }
            }
        }
    }
    Ok(out.into_bytes())
}
