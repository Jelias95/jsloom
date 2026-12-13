use super::{LOCK, Lock, NAME, graph, hooks, manifest, migrate, publication, read_lock, store};
use crate::{project::Project, registry::Registry, session::ProjectGuard};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, env, path::Path};

#[derive(Serialize, Deserialize)]
struct Receipt {
    key: String,
    packages: usize,
    hardlink: bool,
    target: String,
}

impl Receipt {
    fn report(&self, root: &Path, state: &str, machine: bool) -> Result<()> {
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
    pub manager: &'a str,
    pub offline: bool,
    pub hardlink: bool,
}

impl Preparation<'_> {
    fn inputs(&self) -> Result<Value> {
        let root = &self.project.root;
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
        hooks.authorize(&[], self.hardlink, self.offline)?;
        Ok(data)
    }

    fn lock(&self, data: &Value) -> Result<Lock> {
        if self.project.manager == NAME {
            read_lock(&self.project.root)
        } else {
            migrate::import(&self.project.root, data)
        }
    }

    fn install(&self, lock: &Lock, active: &BTreeSet<&str>, target: &Path) -> Result<()> {
        ensure!(
            lock.packages.values().all(|v| v["link"] != true),
            "local links require jsl sync"
        );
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
        let data = self.inputs()?;
        let lock = self.lock(&data)?;
        let active = graph::validate(&data, &lock.packages)?;
        std::fs::create_dir(self.project.root.join("node_modules"))?;
        self.install(&lock, &active, &self.project.root)
    }

    pub fn checkout(&self, db: &Registry, guard: &ProjectGuard, machine: bool) -> Result<()> {
        let root = &self.project.root;
        let stamp = || self.project.stamp(self.runtime, self.manager);
        let original = stamp()?;
        let data = self.inputs()?;
        let target = format!(
            "{}-{}-{}",
            crate::platform::NPM_OS,
            env::consts::ARCH,
            crate::platform::libc()
        );
        let saved = db
            .prepared(root)?
            .and_then(|raw| serde_json::from_str::<Receipt>(&raw).ok());
        if let Some(receipt) = &saved
            && receipt.target == target
            && receipt.hardlink == self.hardlink
            && db.current(root, &original)?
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
            return receipt.report(root, "current", machine);
        }
        let lock = self.lock(&data)?;
        let active = graph::validate(&data, &lock.packages)?;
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
        if saved.is_some_and(|r| r.key == receipt.key)
            && root.join("node_modules").is_dir()
            && !publication::unmanaged(root, db)?
        {
            check()?;
            record()?;
            return receipt.report(root, "current", machine);
        }
        publication::prepare_modules(
            root,
            db,
            |stage| self.install(&lock, &active, stage),
            check,
            record,
        )?;
        receipt.report(root, "prepared", machine)
    }
}
