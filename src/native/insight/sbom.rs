use super::super::{graph, hex};
use super::{load, walk};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    path::Path,
};

const ROOT: &str = "root";

fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"._-~".contains(&byte) {
            out.push(byte as char);
        } else {
            write!(out, "%{byte:02X}").unwrap();
        }
    }
    out
}

fn purl(name: &str, version: &str) -> String {
    let path = match name.strip_prefix('@').and_then(|s| s.split_once('/')) {
        Some((scope, leaf)) => format!("%40{}/{}", encode(scope), encode(leaf)),
        None => encode(name),
    };
    format!("pkg:npm/{path}@{}", encode(version))
}

fn hash(record: &Value) -> Result<(&'static str, String)> {
    let integrity = record["integrity"]
        .as_str()
        .context("missing SRI integrity")?;
    let (algorithm, encoded) = integrity.split_once('-').context("missing SRI integrity")?;
    let digest = STANDARD.decode(encoded)?;
    let (algorithm, len) = match algorithm {
        "sha512" => ("SHA-512", 64),
        "sha256" => ("SHA-256", 32),
        _ => bail!("expected sha512 or sha256 integrity"),
    };
    ensure!(digest.len() == len, "expected sha512 or sha256 integrity");
    Ok((algorithm, hex(&digest)))
}

fn root_component(manifest: &Value) -> Value {
    let manifest_name = manifest["name"].as_str().filter(|s| !s.is_empty());
    let name = manifest_name.unwrap_or(ROOT);
    let mut component = json!({
        "type": "application",
        "bom-ref": ROOT,
        "name": name,
    });
    if let Some(version) = manifest["version"].as_str().filter(|s| !s.is_empty()) {
        component["version"] = json!(version);
        if manifest_name.is_some_and(graph::valid_name) {
            component["purl"] = json!(purl(name, version));
        }
    }
    if let Some(license) = manifest["license"].as_str().filter(|s| !s.is_empty()) {
        component["licenses"] = json!([{"license": {"name": license}}]);
    }
    component
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Bill<'a> {
    bom_format: &'static str,
    spec_version: &'static str,
    version: u8,
    metadata: Value,
    components: Vec<Component<'a>>,
    dependencies: Vec<Dependency<'a>>,
}

#[derive(Serialize)]
struct Component<'a> {
    r#type: &'static str,
    #[serde(rename = "bom-ref")]
    reference: &'a str,
    name: &'a str,
    version: &'a str,
    purl: String,
    hashes: [Hash; 1],
}

#[derive(Serialize)]
struct Hash {
    alg: &'static str,
    content: String,
}

#[derive(Serialize)]
struct Dependency<'a> {
    r#ref: &'a str,
    #[serde(rename = "dependsOn")]
    targets: BTreeSet<&'a str>,
}

pub(crate) fn write(root: &Path, production: bool) -> Result<()> {
    let (manifest, packages) = load(root)?;
    let mut dependencies: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    dependencies.insert(ROOT, BTreeSet::new());
    let mut nodes = walk(&packages, production, |edge| {
        let from = if edge.from.is_empty() {
            ROOT
        } else {
            edge.from
        };
        dependencies.entry(from).or_default().insert(edge.to);
        dependencies.entry(edge.to).or_default();
    })?;
    nodes.sort_unstable_by(|a, b| a.location.cmp(&b.location));
    let mut components = Vec::with_capacity(nodes.len());
    for node in &nodes {
        let (alg, content) = hash(&packages[&node.location])?;
        components.push(Component {
            r#type: "library",
            reference: &node.location,
            name: &node.name,
            version: &node.version,
            purl: purl(&node.name, &node.version),
            hashes: [Hash { alg, content }],
        });
    }
    crate::json(&Bill {
        bom_format: "CycloneDX",
        spec_version: "1.6",
        version: 1,
        metadata: json!({"component": root_component(&manifest)}),
        components,
        dependencies: dependencies
            .into_iter()
            .map(|(r#ref, targets)| Dependency { r#ref, targets })
            .collect(),
    })
}
