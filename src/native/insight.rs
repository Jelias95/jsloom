pub(crate) mod sbom;
use super::{LOCK, MANIFEST, Packages, graph, migrate, read, read_lock};
use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeSet, path::Path};

#[derive(Serialize)]
pub(crate) struct Package {
    pub name: String,
    pub version: String,
    location: String,
    #[serde(skip)]
    parent: Option<usize>,
}

impl Package {
    pub(crate) fn path(&self, packages: &[Self]) -> Vec<String> {
        let mut chain = Vec::new();
        let mut current = Some(self);
        while let Some(package) = current {
            chain.push(format!("{}@{}", package.name, package.version));
            current = package.parent.map(|index| &packages[index]);
        }
        chain.reverse();
        chain
    }
}

#[derive(Serialize)]
struct Edge<'a> {
    from: &'a str,
    alias: &'a str,
    section: &'static str,
    to: &'a str,
}

fn load(root: &Path) -> Result<(Value, Packages)> {
    let manifest: Value = serde_json::from_slice(&read(root, MANIFEST)?)?;
    let lock = if root.join(LOCK).try_exists()? {
        read_lock(root)?
    } else {
        migrate::import(root, &manifest)?
    };
    graph::validate(&manifest, &lock.packages)?;
    Ok((manifest, lock.packages))
}

// Keep a predecessor per physical location, not per name: nested copies can
// resolve the same dependency differently. Expand paths only for reported hits.
fn walk<'a>(
    packages: &'a Packages,
    production: bool,
    mut edge: impl FnMut(Edge<'a>),
) -> Result<Vec<Package>> {
    let mut visited = BTreeSet::new();
    let mut queue = vec![""];
    let mut nodes = Vec::new();
    let mut next: usize = 0;
    while next < queue.len() {
        let from = queue[next];
        let parent = next.checked_sub(1);
        next += 1;
        let record = &packages[from];
        for section in graph::GROUPS.into_iter().chain(["peerDependencies"]) {
            if section == "devDependencies" && (production || !from.is_empty()) {
                continue;
            }
            let Some(deps) = record[section].as_object() else {
                continue;
            };
            for alias in deps.keys() {
                let Some((to, target)) = graph::lookup(packages, from, alias) else {
                    ensure!(
                        section == "peerDependencies"
                            && record["peerDependenciesMeta"][alias]["optional"] == true,
                        "missing dependency {alias}"
                    );
                    continue;
                };
                ensure!(
                    target["link"] != true,
                    "cannot fully inspect local link {alias}"
                );
                edge(Edge {
                    from,
                    alias,
                    section,
                    to,
                });
                if visited.insert(to) {
                    nodes.push(Package {
                        name: target["name"]
                            .as_str()
                            .unwrap_or(graph::name(to)?)
                            .to_owned(),
                        version: graph::version(target)?.to_owned(),
                        location: to.to_owned(),
                        parent,
                    });
                    queue.push(to);
                }
            }
        }
    }
    Ok(nodes)
}

pub(crate) fn inventory(root: &Path, production: bool) -> Result<Vec<Package>> {
    walk(&load(root)?.1, production, |_| {})
}

pub(crate) fn inspect(root: &Path, name: Option<&str>, production: bool, json: bool) -> Result<()> {
    let (_, packages) = load(root)?;
    let mut edges = Vec::new();
    let nodes = walk(&packages, production, |e| edges.push(e))?;
    if let Some(query) = name {
        let mut matches = Vec::new();
        for node in &nodes {
            if query == node.name || query == graph::name(&node.location)? {
                matches.push((node, node.path(&nodes)));
            }
        }
        ensure!(
            !matches.is_empty(),
            "no locked dependency named {query:?} in this selection"
        );
        if json {
            #[derive(Serialize)]
            struct Explanation<'a> {
                #[serde(flatten)]
                package: &'a Package,
                path: &'a [String],
            }
            return crate::json(
                &matches
                    .iter()
                    .map(|(package, path)| Explanation { package, path })
                    .collect::<Vec<_>>(),
            );
        }
        for (package, path) in matches {
            println!("{}  [{}]", path.join(" -> "), package.location);
        }
    } else if json {
        #[derive(Serialize)]
        struct Tree<'a> {
            root: &'a Path,
            packages: Vec<Package>,
            edges: Vec<Edge<'a>>,
        }
        return crate::json(&Tree {
            root,
            packages: nodes,
            edges,
        });
    } else {
        println!("{} ({} packages)", root.display(), nodes.len());
        for edge in edges {
            let source = if edge.from.is_empty() {
                "root"
            } else {
                edge.from
            };
            println!(
                "  {source} --{}:{}--> {}@{}",
                edge.section,
                edge.alias,
                edge.to,
                graph::version(&packages[edge.to])?
            );
        }
    }
    Ok(())
}
