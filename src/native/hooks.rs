use super::{Packages, graph};
use crate::{manager, node::Node};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::Path,
};

struct Build {
    selector: String,
    scripts: Vec<(&'static str, String)>,
}

#[derive(Default)]
pub(super) struct Plan(BTreeMap<String, Build>);

impl Plan {
    pub fn collect(&mut self, path: &str, data: &Value) -> Result<()> {
        let mut scripts = Vec::new();
        for event in ["preinstall", "install", "postinstall"] {
            if let Some(body) = data["scripts"].get(event) {
                scripts.push((
                    event,
                    body.as_str()
                        .context("invalid lifecycle script")?
                        .to_owned(),
                ));
            }
        }
        if !scripts.is_empty() {
            let selector = if path.is_empty() {
                "root".to_owned()
            } else {
                format!(
                    "{}@{}",
                    data["name"].as_str().context("missing package name")?,
                    graph::version(data)?
                )
            };
            self.0.insert(path.into(), Build { selector, scripts });
        }
        Ok(())
    }

    pub fn required(&self) -> BTreeSet<&str> {
        self.0.values().map(|b| b.selector.as_str()).collect()
    }

    pub fn authorize(&self, allowed: &[String], hardlink: bool, offline: bool) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let missing = self
            .required()
            .into_iter()
            .filter(|id| !allowed.iter().any(|item| item == id))
            .map(|id| format!("--allow-build {id}"))
            .collect::<Vec<_>>();
        ensure!(
            missing.is_empty(),
            "install scripts blocked; review scripts before trusting them with {}",
            missing.join(" ")
        );
        ensure!(
            !hardlink,
            "install scripts cannot run against shared hardlinks"
        );
        ensure!(
            !offline,
            "install scripts may access the network; remove --offline to run them"
        );
        Ok(())
    }

    pub fn dependencies(
        &self,
        home: &Path,
        node: &Node,
        root: &Path,
        stage: &Path,
        packages: &Packages,
        active: &BTreeSet<&str>,
    ) -> Result<()> {
        if !self.0.keys().any(|k| !k.is_empty()) {
            return Ok(());
        }
        for path in order(packages, active)? {
            if let Some(build) = self.0.get(path) {
                build.run(home, node, root, stage, path, &packages[path])?;
            }
        }
        Ok(())
    }

    pub fn root(&self, home: &Path, node: &Node, root: &Path, data: &Value) -> Result<()> {
        if let Some(build) = self.0.get("") {
            let before = crate::project::Project::find(root, None)?.stamp("", super::NAME)?;
            build.run(home, node, root, root, "", data)?;
            ensure!(
                crate::project::Project::find(root, None)?.stamp("", super::NAME)? == before,
                "installation inputs changed during root hooks"
            );
        }
        Ok(())
    }
}

// Postorder without recursion: a back-edge in a dependency cycle is already visited.
fn order<'a>(packages: &'a Packages, active: &BTreeSet<&'a str>) -> Result<Vec<&'a str>> {
    let mut done = BTreeSet::new();
    let mut sorted = Vec::with_capacity(active.len());
    let mut stack = Vec::new();
    for &start in active {
        stack.push((start, false));
        while let Some((path, expanded)) = stack.pop() {
            if expanded {
                sorted.push(path);
                continue;
            }
            if !done.insert(path) {
                continue;
            }
            stack.push((path, true));
            let record = &packages[path];
            let peers = record["peerDependencies"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.keys().map(String::as_str));
            for dep in graph::dependencies(record, false)?.into_keys().chain(peers) {
                if let Some((next, _)) = graph::lookup(packages, path, dep)
                    && active.contains(next)
                {
                    stack.push((next, false));
                }
            }
        }
    }
    Ok(sorted)
}

impl Build {
    fn run(
        &self,
        home: &Path,
        node: &Node,
        root: &Path,
        stage: &Path,
        path: &str,
        data: &Value,
    ) -> Result<()> {
        let cwd = stage.join(path);
        let mut bins = vec![cwd.join("node_modules/.bin")];
        let mut parent = path;
        while !parent.is_empty() {
            parent = graph::parent(parent);
            bins.push(stage.join(parent).join("node_modules/.bin"));
        }
        let inherited = env::var_os("PATH").unwrap_or_default();
        bins.push(node.bin.clone());
        let search = env::join_paths(bins.into_iter().chain(env::split_paths(&inherited)))?;
        for (event, script) in &self.scripts {
            eprintln!("jsl: {} {event}", self.selector);
            #[cfg(unix)]
            let mut cmd = {
                let mut cmd = manager::command(home, node, &node.bin, "/bin/sh")?;
                cmd.args(["-c", script]);
                cmd
            };
            #[cfg(windows)]
            let mut cmd = {
                use std::os::windows::process::CommandExt;
                let shell = env::var("ComSpec").context("missing ComSpec")?;
                let mut cmd = manager::command(home, node, &node.bin, &shell)?;
                cmd.args(["/d", "/s", "/c"])
                    .raw_arg(format!("\"{script}\""));
                cmd
            };
            let status = cmd
                .current_dir(&cwd)
                .env("PATH", &search)
                .env("JSLOOM_INSTALL_ROOT", root)
                .env("INIT_CWD", root)
                .env("npm_package_json", cwd.join("package.json"))
                .env(
                    "npm_package_name",
                    data["name"].as_str().unwrap_or(if path.is_empty() {
                        ""
                    } else {
                        graph::name(path)?
                    }),
                )
                .env(
                    "npm_package_version",
                    data["version"].as_str().unwrap_or(""),
                )
                .env("npm_lifecycle_event", event)
                .env("npm_lifecycle_script", script)
                .status()?;
            ensure!(
                status.success(),
                "{} {event} failed ({status})",
                self.selector
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hooks_follow_transitive_dependencies_and_deduplicate_cycles() -> Result<()> {
        let packages = Packages::from([
            (
                "node_modules/app".into(),
                json!({"dependencies":{"middle":"1"}}),
            ),
            (
                "node_modules/middle".into(),
                json!({"peerDependencies":{"runtime":"1"}}),
            ),
            (
                "node_modules/runtime".into(),
                json!({"dependencies":{"middle":"1"}}),
            ),
        ]);
        let active = packages.keys().map(String::as_str).collect();
        assert_eq!(
            order(&packages, &active)?,
            [
                "node_modules/runtime",
                "node_modules/middle",
                "node_modules/app"
            ]
        );
        Ok(())
    }
}
