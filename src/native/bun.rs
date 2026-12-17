use super::{Packages, graph, store};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

fn location(mut key: &str) -> Result<String> {
    let mut path = String::with_capacity(key.len() + 13);
    loop {
        let start = if key.starts_with('@') {
            key.find('/').context("missing scoped Bun package name")? + 1
        } else {
            0
        };
        let end = key[start..].find('/').map_or(key.len(), |i| i + start);
        let name = &key[..end];
        ensure!(
            graph::valid_name(name),
            "invalid Bun package segment {name:?}"
        );
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str("node_modules/");
        path.push_str(name);
        ensure!(path.len() <= 4096, "Bun package path too long");
        if end == key.len() {
            return Ok(path);
        }
        key = &key[end + 1..];
    }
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

pub(super) fn import(bytes: &[u8]) -> Result<Packages> {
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
    for (key, tuple) in lock["packages"]
        .as_object_mut()
        .context("invalid Bun packages")?
    {
        let path = location(key)?;
        let name = graph::name(&path)?;
        ensure!(
            tuple.as_array().is_some_and(|a| a.len() == 4),
            "invalid Bun record {name}"
        );
        let identity = tuple[0].take();
        let identity = identity.as_str().context("invalid Bun package identity")?;
        let (real, version) = graph::split_spec(identity)
            .with_context(|| format!("invalid Bun package identity for {name}"))?;
        ensure!(
            node_semver::Version::parse(version)?.to_string() == version,
            "unsupported Bun version for {name}"
        );
        ensure!(
            tuple[1] == "" && tuple[2].is_object() && tuple[2].get("name").is_none(),
            "unsupported Bun package {name}"
        );
        let mut record = tuple[2].take();
        bun_peers(&mut record)?;
        record["resolved"] = store::url(real, version).into();
        record["version"] = version.into();
        record["integrity"] = tuple[3].take();
        if real != name {
            record["name"] = real.into();
        }
        packages.insert(path, record);
    }
    Ok(packages)
}
