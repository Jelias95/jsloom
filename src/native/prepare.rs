use super::{LOCK, Lock, NAME, graph, hooks, manifest, migrate, publication, read_lock, store};
use crate::{project::Project, registry::Registry, session::ProjectGuard};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, env, path::Path, process::ExitCode};

#[derive(Serialize, Deserialize)]
pub(crate) struct Receipt {
    key: String,
    packages: usize,
    hardlink: bool,
    target: String,
}

impl Receipt {
    pub fn report(&self, root: &Path, state: &str, machine: bool) -> Result<()> {
        if machine {
            crate::json(&serde_json::json!({
                "root": root, "state": state, "packages": self.packages,
                "key": self.key, "hardlink": self.hardlink
            }))
        } else {
            println!("{}: {state} ({} packages)", root.display(), self.packages);
            Ok(())
        }
    }
}

pub struct Preparation<'a> {
    pub home: &'a Path,
    pub project: &'a Project,
    pub runtime: &'a str,
    pub libc: &'static str,
    pub manager: &'a str,
    pub offline: bool,
    pub hardlink: bool,
}

fn inputs(root: &Path) -> Result<Value> {
    let data = manifest(root)?;
    ensure!(
        data.get("patchedDependencies").is_none()
            && data.get("trustedDependencies").is_none()
            && !root.join(".pnp.cjs").exists()
            && !root.join(".pnp.js").exists(),
        "manager-specific install settings require jsl sync"
    );
    ensure!(
        env::var("NODE_ENV").as_deref() != Ok("production")
            && [
                "npm_config_production",
                "npm_config_omit",
                "YARN_NODE_LINKER"
            ]
            .iter()
            .all(|k| env::var_os(k).is_none()),
        "prepare requires a full development install without manager overrides"
    );
    let mut hooks = hooks::Plan::default();
    hooks.collect("", &data)?;
    hooks.authorize(&[], false, false)?;
    Ok(data)
}

fn lock(project: &Project, data: &Value) -> Result<Lock> {
    let lock = if project.manager == NAME {
        read_lock(&project.root)?
    } else {
        migrate::import(&project.root, data)?
    };
    ensure!(
        lock.packages.values().all(|v| v["link"] != true),
        "local links require jsl sync"
    );
    Ok(lock)
}

pub(crate) fn compatible(project: &Project, db: &Registry) -> Result<usize> {
    let root = &project.root;
    db.require_idle(root)?;
    publication::require_owned(root, db)?;
    let data = inputs(root)?;
    let lock = lock(project, &data)?;
    let active = graph::validate(&data, &lock.packages)?;
    for path in &active {
        ensure!(
            lock.packages[*path]["hasInstallScript"] != true,
            "{path} declares install scripts; review before using jsl sync"
        );
    }
    Ok(active.len())
}

pub fn preview(project: &Project, db: &Registry, machine: bool) -> Result<ExitCode> {
    let root = &project.root;
    let result = compatible(project, db);
    if machine {
        crate::json(&serde_json::json!({
            "root": root, "manager": project.manager, "dry_run": true,
            "state": if result.is_ok() { "compatible" } else { "blocked" },
            "packages": result.as_ref().ok(),
            "reason": result.as_ref().err().map(|err| format!("{err:#}")),
        }))?;
    } else {
        match &result {
            Ok(count) => println!(
                "{}: compatible lock ({count} packages); run jsl prepare to verify archives",
                root.display()
            ),
            Err(err) => eprintln!("{}: preparation blocked: {err:#}", root.display()),
        }
    }
    Ok(if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

impl Preparation<'_> {
    fn install(&self, lock: &Lock, active: &BTreeSet<&str>, target: &Path) -> Result<()> {
        let options = store::Options {
            offline: self.offline,
            hardlink: self.hardlink,
            reuse: true,
        };
        let builds = store::materialize(
            self.home,
            &self.project.root,
            &lock.packages,
            active,
            target,
            options,
        )?;
        builds.authorize(&[], self.hardlink, self.offline)
    }

    pub fn snapshot(&self) -> Result<()> {
        let data = inputs(&self.project.root)?;
        let lock = lock(self.project, &data)?;
        let active = graph::validate_for(&data, &lock.packages, self.libc)?;
        std::fs::create_dir(self.project.root.join("node_modules"))?;
        self.install(&lock, &active, &self.project.root)
    }

    pub fn checkout(&self, db: &Registry, guard: &ProjectGuard) -> Result<(Receipt, &'static str)> {
        let root = &self.project.root;
        let stamp = || {
            self.project
                .stamp_for(self.runtime, self.manager, self.libc)
        };
        let original = stamp()?;
        let data = inputs(root)?;
        let target = format!(
            "{}-{}-{}",
            crate::platform::NPM_OS,
            env::consts::ARCH,
            self.libc
        );
        let saved = db
            .prepared(root)?
            .and_then(|raw| serde_json::from_str::<Receipt>(&raw).ok());
        let saved_key = match saved {
            Some(receipt)
                if receipt.target == target
                    && receipt.hardlink == self.hardlink
                    && db.current(root, &original)? =>
            {
                let file = if self.project.manager == NAME {
                    LOCK
                } else {
                    migrate::source(root)?
                };
                ensure!(
                    root.join(file).symlink_metadata()?.is_file(),
                    "{file} must be a regular file"
                );
                return Ok((receipt, "current"));
            }
            other => other.map(|receipt| receipt.key),
        };
        let lock = lock(self.project, &data)?;
        let active = graph::validate_for(&data, &lock.packages, self.libc)?;
        let mut hash = Sha256::new();
        serde_json::to_writer(
            &mut hash,
            &(
                1,
                &target,
                self.runtime,
                self.manager,
                self.hardlink,
                &lock.packages,
            ),
        )?;
        let key = format!("{:x}", hash.finalize());
        let receipt = Receipt {
            key,
            packages: active.len(),
            hardlink: self.hardlink,
            target,
        };
        let record = || {
            db.record_prepared(
                root,
                self.runtime,
                self.manager,
                &original,
                Some(&serde_json::to_string(&receipt)?),
            )
        };
        let check = || -> Result<()> {
            ensure!(
                stamp()? == original,
                "project changed during preparation; retry"
            );
            Ok(())
        };
        guard.exclusive(root)?;
        if saved_key.is_some_and(|key| key == receipt.key)
            && root.join("node_modules").is_dir()
            && !publication::unmanaged(root, db)?
        {
            check()?;
            record()?;
            return Ok((receipt, "current"));
        }
        publication::prepare_modules(
            root,
            db,
            |stage| self.install(&lock, &active, stage),
            check,
            record,
        )?;
        Ok((receipt, "prepared"))
    }
}
