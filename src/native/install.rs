use super::{LOCK, MANIFEST, NAME, encode, graph, manifest, read_lock, resolve, store};
use crate::{cli::Action, project::Project, registry::Registry};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{fs, path::Path};

fn edit(root: &Path, data: &mut Value, action: &Action) -> Result<bool> {
    let (items, section) = match action {
        Action::Add { dev, packages, .. } => (
            packages,
            Some(if *dev {
                "devDependencies"
            } else {
                "dependencies"
            }),
        ),
        Action::Remove { packages, .. } => (packages, None),
        _ => return Ok(false),
    };
    for item in items {
        let local;
        let (name, spec) = if section.is_some()
            && (item.starts_with("file:") || item.starts_with("./") || item.starts_with("../"))
        {
            local = super::local::add_spec(root, item)?;
            (local.0.as_str(), local.1.as_str())
        } else if let Some((name, _)) = item
            .split_once("@npm:")
            .or_else(|| item.split_once("@file:"))
        {
            (name, &item[name.len() + 1..])
        } else {
            item.rsplit_once('@')
                .filter(|(n, _)| !n.is_empty())
                .unwrap_or((item, "*"))
        };
        ensure!(
            graph::valid_name(name) && !spec.is_empty(),
            "expected package[@range], got {item:?}"
        );
        let mut removed = false;
        for group in graph::GROUPS {
            if let Some(map) = data.get_mut(group).and_then(Value::as_object_mut) {
                removed |= map.remove(name).is_some();
            }
        }
        if let Some(group) = section {
            data[group][name] = spec.into();
        } else {
            ensure!(removed && name == item, "no direct dependency {item:?}");
        }
    }
    Ok(true)
}

pub(super) fn unmanaged(root: &Path, db: &Registry) -> Result<bool> {
    let nm = root.join("node_modules");
    Ok(nm.is_symlink() || (nm.try_exists()? && (!nm.is_dir() || db.stamp(root)?.is_none())))
}

pub fn sync(
    home: &Path,
    node: &crate::node::Node,
    project: &Project,
    action: &Action,
    db: &Registry,
    record: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let root = &project.root;
    let original = project.stamp("", NAME)?;
    let mut data = manifest(root)?;
    let mut lock = read_lock(root)?;
    let previous = lock.packages.get("").context("missing root record")?;
    graph::dependencies(&data, true)?;
    let changed = edit(root, &mut data, action)?;
    let resolve = changed || !graph::same_inputs(&data, previous);
    let mut relock = resolve;
    let (locked, offline, hardlink) = match action {
        Action::Sync {
            locked,
            offline,
            hardlink,
            ..
        } => (*locked || *offline, *offline, *hardlink),
        _ => (false, false, false),
    };
    ensure!(
        !locked || !resolve,
        "jsloom.lock is stale; run jsl sync without --locked to update"
    );
    if resolve {
        graph::validate(previous, &lock.packages)?;
        lock.packages = resolve::update(root, &data, &lock.packages)?;
        if let Action::Add { packages, dev, .. } = action {
            let group = if *dev {
                "devDependencies"
            } else {
                "dependencies"
            };
            for name in packages.iter().filter(|s| graph::valid_name(s)) {
                let (_, record) =
                    graph::lookup(&lock.packages, "", name).context("missing direct dependency")?;
                let spec = Value::String(format!("^{}", graph::version(record)?));
                data[group][name] = spec.clone();
                lock.packages.get_mut("").context("missing lock root")?[group][name] = spec;
            }
        }
    } else {
        for (name, spec) in graph::dependencies(&data, true)? {
            if spec.starts_with("file:") {
                let entry = super::local::record(root, name, spec)?;
                let locked_entry = lock
                    .packages
                    .get_mut(&graph::child("", name))
                    .context("missing local link")?;
                if entry != *locked_entry {
                    ensure!(
                        !locked,
                        "local manifest changed for {name}; run jsl sync without --locked"
                    );
                    ensure!(
                        locked_entry["link"] == true
                            && locked_entry["resolved"] == entry["resolved"],
                        "local link mismatch for {name}"
                    );
                    *locked_entry = entry;
                    relock = true;
                }
            }
        }
    }
    let active = graph::validate(&data, &lock.packages)?;
    let verify_tree = || -> Result<()> {
        ensure!(
            !unmanaged(root, db)?,
            "unmanaged or replaced node_modules: move it aside before native sync"
        );
        Ok(())
    };
    verify_tree()?;
    eprintln!(
        "jsl: syncing {} with JSLoom ({} packages)",
        root.display(),
        active.len()
    );
    let temp = tempfile::Builder::new()
        .prefix(".jsloom-stage-")
        .tempdir_in(root)?;
    let stage = temp.path();
    let mut builds = store::materialize(
        home,
        root,
        &lock.packages,
        &active,
        stage,
        store::Options {
            offline,
            hardlink,
            reuse: false,
        },
    )?;
    builds.collect("", &data)?;
    builds.authorize(action.builds(), hardlink, offline)?;
    builds.dependencies(home, node, root, stage, &lock.packages, &active)?;
    let mut files = Vec::new();
    ensure!(
        project.stamp("", NAME)? == original,
        "project changed during install; retry"
    );
    verify_tree()?;
    if changed {
        fs::write(stage.join(MANIFEST), encode(&data)?)?;
        files.push(MANIFEST);
    }
    if relock {
        fs::write(stage.join(LOCK), encode(&lock)?)?;
        files.push(LOCK);
    }
    for file in &files {
        fs::set_permissions(
            stage.join(file),
            fs::metadata(root.join(file))?.permissions(),
        )?;
    }
    files.push("node_modules");
    super::publication::publish(
        root,
        temp,
        &files,
        db,
        || builds.root(home, node, root, &data),
        record,
    )
}
