use super::{NAME, graph, hooks, install, manifest, migrate, publication, read_lock, store};
use crate::{project::Project, registry::Registry, session::ProjectGuard};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{env, path::Path};

pub struct Preparation<'a> {
    pub home: &'a Path,
    pub project: &'a Project,
    pub runtime: &'a str,
    pub manager: &'a str,
    pub offline: bool,
    pub hardlink: bool,
}

impl Preparation<'_> {
    pub fn apply(&self, checkout: Option<(&Registry, &ProjectGuard)>, machine: bool) -> Result<()> {
        let root = &self.project.root;
        let stamp = || self.project.stamp(self.runtime, self.manager);
        let original = stamp()?;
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
        let lock = if self.project.manager == NAME {
            read_lock(root)?
        } else {
            migrate::import(root, &data)?
        };
        let active = graph::validate(&data, &lock.packages)?;
        ensure!(
            lock.packages.values().all(|v| v["link"] != true),
            "local links require jsl sync"
        );
        let options = store::Options {
            offline: self.offline,
            hardlink: self.hardlink,
            reuse: true,
        };
        let stage = |target: &Path| -> Result<()> {
            let builds =
                store::materialize(self.home, root, &lock.packages, &active, target, options)?;
            builds.authorize(&[], self.hardlink, self.offline)
        };
        let Some((db, guard)) = checkout else {
            return stage(root);
        };
        let mut hash = Sha256::new();
        serde_json::to_writer(
            &mut hash,
            &(
                1,
                env::consts::ARCH,
                env::consts::OS,
                self.runtime,
                self.manager,
                self.hardlink,
                &lock.packages,
            ),
        )?;
        let key = format!("{:x}", hash.finalize());
        let report = |state: &str| -> Result<()> {
            if machine {
                crate::json(
                    &serde_json::json!({"root":root,"state":state,"packages":active.len(),"key":key,"hardlink":self.hardlink}),
                )
            } else {
                println!("{}: {state} ({} packages)", root.display(), active.len());
                Ok(())
            }
        };
        let check = || -> Result<()> {
            ensure!(
                !install::unmanaged(root, db)?,
                "unmanaged or replaced node_modules; move it aside before preparing"
            );
            ensure!(
                stamp()? == original,
                "project changed during preparation; retry"
            );
            Ok(())
        };
        check()?;
        let record = || db.record_prepared(root, self.runtime, self.manager, &original, Some(&key));
        if root.join("node_modules").is_dir() && db.prepared(root)?.as_ref() == Some(&key) {
            if !db.current(root, &original)? {
                guard.exclusive(root)?;
                record()?;
            }
            return report("current");
        }
        guard.exclusive(root)?;
        let temp = tempfile::Builder::new()
            .prefix(".jsloom-stage-")
            .tempdir_in(root)?;
        stage(temp.path())?;
        check()?;
        publication::publish(root, temp, &["node_modules"], db, || Ok(()), record)?;
        report("prepared")
    }
}
