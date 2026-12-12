use super::{Packages, fetch, graph};
use anyhow::{Context, Result, ensure};
use node_semver::Version;
use serde_json::{Value, json};
use std::{collections::VecDeque, fs, path::Path, process::ExitCode};

fn metadata(name: &str) -> Result<Value> {
    ensure!(graph::valid_name(name), "invalid registry name");
    let file = tempfile::NamedTempFile::new()?;
    fetch(
        &format!("https://registry.npmjs.org/{}", name.replace('/', "%2f")),
        file.path(),
    )?;
    Ok(serde_json::from_slice(&fs::read(file.path())?)?)
}

fn select(name: &str, spec: &str) -> Result<Value> {
    let range = graph::range(spec)?;
    let mut data = metadata(name)?;
    let versions = data["versions"]
        .as_object()
        .context("missing registry versions")?;
    let version = versions
        .keys()
        .filter_map(|s| Version::parse(s).ok())
        .filter(|v| !v.is_prerelease() && range.satisfies(v))
        .max()
        .with_context(|| format!("no stable release satisfies {name}@{spec}"))?
        .to_string();
    let info = &mut data["versions"][&version];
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
        if let Some(value) = info.get_mut(field) {
            record[field] = value.take();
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
                && graph::satisfies(spec, existing)?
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

pub fn update(manifest: &Value, previous: &Packages) -> Result<Packages> {
    tree(manifest, |path, name, spec| {
        if let Some((_, locked)) = graph::lookup(previous, path, name)
            && graph::satisfies(spec, locked)?
        {
            return Ok(locked.clone());
        }
        select(name, spec)
    })
}

pub fn outdated(root: &Path) -> Result<ExitCode> {
    let lock = super::load(root)?;
    let mut status = ExitCode::SUCCESS;
    for name in graph::dependencies(&lock.packages[""], true)?.keys() {
        let Some((_, record)) = graph::lookup(&lock.packages, "", name) else {
            continue;
        };
        let current = graph::version(record)?;
        let data = metadata(name)?;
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
