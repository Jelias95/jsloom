use super::{LOCK, Lock, Origin, Packages, graph, load, pnpm, read, write_new};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

fn npm(bytes: &[u8]) -> Result<Packages> {
    let mut lock: Value = serde_json::from_slice(bytes)?;
    ensure!(
        matches!(lock["lockfileVersion"].as_u64(), Some(2 | 3)),
        "expected npm lockfile v2 or v3"
    );
    Ok(serde_json::from_value(
        lock.get_mut("packages")
            .context("missing npm packages")?
            .take(),
    )?)
}

fn bun_peers(record: &mut Value) -> Result<()> {
    let fields = record.as_object_mut().context("invalid Bun metadata")?;
    let Some(peers) = fields.remove("optionalPeers") else {
        return Ok(());
    };
    for peer in peers.as_array().context("invalid Bun optionalPeers")? {
        let name = peer.as_str().context("invalid optional peer name")?;
        ensure!(
            record["peerDependencies"][name].is_string(),
            "undeclared optional peer {name}"
        );
        if record["peerDependenciesMeta"][name]["optional"] == true {
            continue;
        }
        ensure!(
            record
                .get("peerDependenciesMeta")
                .is_none_or(Value::is_object)
                && record["peerDependenciesMeta"].get(name).is_none(),
            "conflicting optional peer metadata for {name}"
        );
        record["peerDependenciesMeta"][name] = json!({"optional":true});
    }
    Ok(())
}

fn bun(bytes: &[u8]) -> Result<Packages> {
    let mut lock: Value = serde_yaml_ng::from_slice(bytes)?;
    ensure!(
        matches!(lock["lockfileVersion"].as_u64(), Some(1 | 2))
            && lock["workspaces"].as_object().is_some_and(|m| m.len() == 1),
        "unsupported Bun lock or workspace"
    );
    for field in [
        "overrides",
        "patchedDependencies",
        "trustedDependencies",
        "resolutions",
    ] {
        ensure!(lock.get(field).is_none(), "unsupported Bun {field}");
    }
    let mut root = lock["workspaces"]
        .get_mut("")
        .context("missing Bun root")?
        .take();
    bun_peers(&mut root)?;
    let mut packages = Packages::from([(String::new(), root)]);
    for (name, tuple) in lock["packages"]
        .as_object_mut()
        .context("invalid Bun packages")?
    {
        ensure!(
            tuple.as_array().is_some_and(|a| a.len() == 4),
            "invalid Bun record {name}"
        );
        let version = tuple[0]
            .as_str()
            .and_then(|s| s.strip_prefix(name.as_str()))
            .and_then(|s| s.strip_prefix('@'))
            .context("unsupported nested or aliased Bun package")?
            .to_owned();
        ensure!(
            graph::valid_name(name) && tuple[1] == "" && tuple[2].is_object(),
            "unsupported Bun package {name}"
        );
        let mut record = tuple[2].take();
        bun_peers(&mut record)?;
        record["resolved"] = super::store::url(name, &version).into();
        record["version"] = version.into();
        record["integrity"] = tuple[3].take();
        packages.insert(graph::child("", name), record);
    }
    Ok(packages)
}

fn import(root: &Path, manifest: &Value) -> Result<Lock> {
    let mut files = crate::project::LOCKS
        .iter()
        .map(|(file, _)| *file)
        .filter(|f| *f != LOCK && root.join(f).exists());
    let source = files
        .next()
        .context("no existing lockfile; lock this project first")?;
    ensure!(
        files.next().is_none(),
        "multiple original lockfiles; choose one before migration"
    );
    let bytes = read(root, source)?;
    let packages = match source {
        "package-lock.json" | "npm-shrinkwrap.json" => npm(&bytes)?,
        "pnpm-lock.yaml" => pnpm::import(&bytes, manifest)?,
        "bun.lock" => bun(&bytes)?,
        "yarn.lock" => super::yarn::import(&bytes, manifest)?,
        _ => bail!("cannot safely translate {source}; keep using compatibility mode"),
    };
    let origin = Origin {
        file: source.to_owned(),
        sha256: format!("{:x}", Sha256::digest(&bytes)),
    };
    Ok(Lock {
        format: 1,
        origin: Some(origin),
        packages,
    })
}

pub fn migrate(
    root: &Path,
    db: &crate::Registry,
    dry_run: bool,
    rollback: bool,
    machine: bool,
    verify_home: Option<&Path>,
) -> Result<()> {
    let path = root.join(LOCK);
    ensure!(
        path.try_exists()? == rollback,
        if rollback {
            "no migration to roll back"
        } else {
            "nv.lock already exists"
        }
    );
    let manifest = super::manifest(root)?;
    let original = import(root, &manifest)?;
    let origin = original.origin.as_ref().unwrap();
    let active = graph::validate(&manifest, &original.packages)?;
    if let Some(home) = verify_home {
        let stage = tempfile::tempdir()?;
        super::store::materialize(
            home,
            &original.packages,
            &active,
            stage.path(),
            false,
            false,
        )?;
        ensure!(
            super::manifest(root)? == manifest
                && format!("{:x}", Sha256::digest(read(root, &origin.file)?)) == origin.sha256,
            "migration inputs changed during verification"
        );
    }
    let move_modules = !rollback && super::install::unmanaged(root, db)?;
    let (from, to) = if rollback {
        let current = super::read_lock(root)?;
        ensure!(
            current == original,
            "migration has changed; refusing to discard native edits"
        );
        if !dry_run {
            fs::remove_file(path)?;
        }
        (LOCK, origin.file.as_str())
    } else {
        if !dry_run {
            write_new(&path, &super::encode(&original)?)?;
        }
        (origin.file.as_str(), LOCK)
    };
    let count = original.packages.len() - 1;
    if machine {
        crate::json(
            &json!({"root":root,"dry_run":dry_run,"from":from,"to":to,"packages":count,"active_packages":active.len(),"verified":verify_home.is_some(),"source_sha256":origin.sha256,"move_node_modules":move_modules}),
        )?;
    } else {
        println!(
            "{} {from} -> {to} ({count} packages); {}",
            if dry_run { "Preview:" } else { "Selected:" },
            if dry_run {
                "no project changes"
            } else {
                "run nv sync to prepare dependencies"
            }
        );
        if verify_home.is_some() {
            println!(
                "Verified {} active packages without running scripts.",
                active.len()
            );
        }
        if move_modules {
            println!(
                "Move unmanaged node_modules aside before native sync; nv will not replace it."
            );
        }
    }
    Ok(())
}

pub fn export(root: &Path, manager: &str, dry_run: bool, destination: &Path) -> Result<()> {
    let lock = load(root)?;
    let (file, bytes) = match manager {
        "npm" => (
            "package-lock.json",
            super::encode(&json!({"lockfileVersion":3,"requires":true,"packages":lock.packages}))?,
        ),
        "pnpm" => ("pnpm-lock.yaml", pnpm::export(&lock.packages)?),
        "yarn" => ("yarn.lock", super::yarn::export(&lock.packages)?),
        _ => bail!("choose --manager npm, pnpm or yarn for export"),
    };
    ensure!(destination.is_dir(), "output directory must exist");
    let path = destination.join(file);
    ensure!(
        !path.try_exists()? && !path.is_symlink(),
        "{file} already exists; refusing to overwrite it"
    );
    if !dry_run {
        write_new(&path, &bytes)?;
    }
    let file = path.display();
    println!(
        "{} {file} ({} packages)",
        if dry_run { "Would write" } else { "Wrote" },
        lock.packages.len() - 1
    );
    Ok(())
}
