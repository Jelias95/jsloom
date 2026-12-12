use super::{LOCK, MANIFEST, NAME, encode, graph, manifest, read_lock, resolve, store};
use crate::{cli::Action, project::Project, registry::Registry};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde_json::Value;
use std::{fs, path::Path};
fn edit(data: &mut Value, action: &Action) -> Result<bool> {
    let (items, section) = match action {
        Action::Add { dev, packages } => (
            packages,
            Some(if *dev {
                "devDependencies"
            } else {
                "dependencies"
            }),
        ),
        Action::Remove { packages } => (packages, None),
        _ => return Ok(false),
    };
    for item in items {
        let (name, spec) = item
            .rsplit_once('@')
            .filter(|(n, _)| !n.is_empty())
            .unwrap_or((item, "*"));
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

pub(super) fn publish(root: &Path, stage: &Path, files: &[&str]) -> Result<()> {
    let new_tree = !root.join("node_modules").try_exists()?;
    let swap = |name: &str| {
        renameat_with(
            CWD,
            stage.join(name),
            CWD,
            root.join(name),
            RenameFlags::EXCHANGE,
        )
    };
    for (i, name) in files.iter().enumerate() {
        let result = if *name == "node_modules" && new_tree {
            renameat_with(
                CWD,
                stage.join(name),
                CWD,
                root.join(name),
                RenameFlags::NOREPLACE,
            )
        } else {
            swap(name)
        };
        if let Err(e) = result {
            for file in files[..i].iter().rev() {
                swap(file).context("failed to restore original inputs")?;
            }
            bail!("publishing {name}: {e}");
        }
    }
    Ok(())
}

pub(super) fn unmanaged(root: &Path, db: &Registry) -> Result<bool> {
    let nm = root.join("node_modules");
    Ok(nm.is_symlink() || (nm.try_exists()? && (!nm.is_dir() || db.stamp(root)?.is_none())))
}

pub fn sync(home: &Path, project: &Project, action: &Action, db: &Registry) -> Result<()> {
    let root = &project.root;
    let original = project.stamp("", NAME)?;
    let mut data = manifest(root)?;
    let mut lock = read_lock(root)?;
    let previous = lock.packages.get("").context("missing root record")?;
    graph::dependencies(&data, true)?;
    let changed = edit(&mut data, action)?;
    let resolve = changed || !graph::same_inputs(&data, previous);
    let (locked, offline, hardlink) = match action {
        Action::Sync {
            locked,
            offline,
            hardlink,
        } => (*locked || *offline, *offline, *hardlink),
        _ => (false, false, false),
    };
    ensure!(
        !locked || !resolve,
        "nv.lock is stale; run nv sync without --locked to update"
    );
    if resolve {
        graph::validate(previous, &lock.packages)?;
        lock.packages = resolve::update(&data, &lock.packages)?;
        if let Action::Add { packages, dev } = action {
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
        "nv: syncing {} with nv ({} packages)",
        root.display(),
        active.len()
    );
    let temp = tempfile::tempdir_in(root)?;
    let stage = temp.path();
    store::materialize(home, &lock.packages, &active, stage, offline, hardlink)?;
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
    if resolve {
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
    publish(root, stage, &files)
}
