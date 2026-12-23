use super::*;
use serde_json::json;

fn package(name: &str, version: &str) -> Value {
    json!({"version":version,"resolved":store::url(name,version),"integrity":format!("sha256-{}=","A".repeat(43))})
}

#[test]
fn locked_package_must_satisfy_every_bound_of_one_alternative() -> Result<()> {
    let locked = package("example", "2.3.1");
    assert!(!graph::satisfies(">2 <3 || 1", &locked)?);
    assert!(graph::satisfies(">2 <3 || ^2.3", &locked)?);
    Ok(())
}

#[test]
fn bun_preserves_scoped_nested_versions_and_rejects_ambiguous_paths() -> Result<()> {
    let sri = format!("sha256-{}=", "A".repeat(43));
    let root = json!({"dependencies":{"@org/tool":"1", "@org/lib":"1"}});
    let mut raw = json!({
        "lockfileVersion": 2,
        "workspaces": {"": root},
        "packages": {
            "@org/tool": ["@org/tool@1.0.0", "", {"dependencies":{"@org/lib":"2"}}, sri],
            "@org/lib": ["@org/lib@1.0.0", "", {}, sri],
            "@org/tool/@org/lib": ["@org/lib@2.0.0", "", {}, sri]
        }
    });
    let packages = bun::import(&encode(&raw)?)?;
    graph::validate(&root, &packages)?;
    let (_, nested) = graph::lookup(&packages, "node_modules/@org/tool", "@org/lib").unwrap();
    assert_eq!(nested["version"], "2.0.0");
    let entry = raw["packages"]
        .as_object_mut()
        .unwrap()
        .remove("@org/tool/@org/lib")
        .unwrap();
    for key in ["@org/tool//lib", "@org/tool/../@org/lib", "@bad"] {
        raw["packages"][key] = entry.clone();
        assert!(bun::import(&encode(&raw)?).is_err(), "{key}");
        raw["packages"].as_object_mut().unwrap().remove(key);
    }
    raw["packages"]["@org/tool/alias"] = entry;
    let packages = bun::import(&encode(&raw)?)?;
    assert!(graph::validate(&root, &packages).is_err());
    raw["packages"]["@org/tool"][2]["dependencies"] = json!({"alias":"npm:@org/lib@2"});
    let packages = bun::import(&encode(&raw)?)?;
    graph::validate(&root, &packages)?;
    let (_, alias) = graph::lookup(&packages, "node_modules/@org/tool", "alias").unwrap();
    assert_eq!(alias["name"], "@org/lib");
    Ok(())
}

#[test]
fn scoped_nested_versions_follow_the_nearest_ancestor() -> Result<()> {
    let manifest = json!({"dependencies":{"@org/app":"*","lib":"1"}});
    let mut app = package("@org/app", "1.0.0");
    app["dependencies"] = json!({"lib":"2"});
    let mut packages = Packages::from([
        (String::new(), manifest.clone()),
        ("node_modules/@org/app".into(), app),
        ("node_modules/lib".into(), package("lib", "1.0.0")),
        (
            "node_modules/@org/app/node_modules/lib".into(),
            package("lib", "2.0.0"),
        ),
    ]);
    let active = graph::validate(&manifest, &packages)?;
    assert!(
        active.contains("node_modules/lib")
            && active.contains("node_modules/@org/app/node_modules/lib")
    );
    let yaml = pnpm::export(&packages)?;
    let roundtrip = pnpm::import(&yaml, &manifest)?;
    assert_eq!(
        roundtrip["node_modules/@org/app/node_modules/lib"]["version"],
        "2.0.0"
    );
    packages.remove("node_modules/@org/app/node_modules/lib");
    assert!(graph::validate(&manifest, &packages).is_err());
    Ok(())
}

#[test]
fn optional_platform_subtrees_stay_locked_but_are_not_installed() -> Result<()> {
    let manifest = json!({"dependencies":{"shared":"*"},"optionalDependencies":{"mac":"*"}});
    let mut mac = package("mac", "1.0.0");
    mac["os"] = json!([format!("!{}", crate::platform::NPM_OS)]);
    mac["dependencies"] = json!({"shared":"*","helper":"*"});
    let packages = Packages::from([
        (String::new(), manifest.clone()),
        ("node_modules/mac".into(), mac),
        ("node_modules/shared".into(), package("shared", "1.0.0")),
        ("node_modules/helper".into(), package("helper", "1.0.0")),
    ]);
    assert_eq!(
        graph::validate(&manifest, &packages)?
            .into_iter()
            .collect::<Vec<_>>(),
        ["node_modules/shared"]
    );
    assert!(graph::validate(&json!({"dependencies":{"shared":"*"}}), &packages).is_err());
    Ok(())
}

#[test]
fn host_constraints_handle_exclusions_wildcards_and_optional_packages() -> Result<()> {
    let host = crate::platform::NPM_OS;
    let root = json!({"optionalDependencies":{"addon":"1"}});
    let mut addon = package("addon", "1.0.0");
    for (os, enabled) in [
        (json!(["any"]), true),
        (json!([host]), true),
        (json!(["!other"]), true),
        (json!(["other"]), false),
        (json!([host, format!("!{host}")]), false),
    ] {
        addon["os"] = os;
        let packages = Packages::from([
            (String::new(), root.clone()),
            ("node_modules/addon".into(), addon.clone()),
        ]);
        assert_eq!(
            graph::validate(&root, &packages)?.contains("node_modules/addon"),
            enabled,
            "{addon}"
        );
    }
    addon["os"] = json!([host]);
    addon["libc"] = json!([format!("!{}", crate::platform::libc())]);
    let packages = Packages::from([
        (String::new(), root.clone()),
        ("node_modules/addon".into(), addon),
    ]);
    assert_eq!(
        graph::validate(&root, &packages)?.contains("node_modules/addon"),
        !cfg!(target_os = "linux")
    );
    Ok(())
}

#[test]
fn only_root_dev_tools_are_installed_and_empty_groups_are_optional() -> Result<()> {
    let root = json!({"devDependencies":{"tool":"1"}});
    let mut tool = package("tool", "1.0.0");
    tool["devDependencies"] = json!({"private-build-tool":"1"});
    let packages = Packages::from([(String::new(), root), ("node_modules/tool".into(), tool)]);
    let manifest = json!({"dependencies":{}, "devDependencies":{"tool":"1"}});
    assert!(graph::validate(&manifest, &packages)?.contains("node_modules/tool"));
    assert!(graph::validate(&json!({}), &packages).is_err());
    Ok(())
}

#[test]
fn link_requests_require_both_link_identity_and_exact_destination() -> Result<()> {
    let link = json!({"link": true, "resolved":"../library"});
    assert!(graph::matches("library", "file:../library", &link)?);
    assert!(!graph::matches("library", "file:../other", &link)?);
    assert!(!graph::matches(
        "library",
        "file:../library",
        &json!({"resolved":"../library"})
    )?);
    Ok(())
}

#[test]
fn bun_optional_peer_may_be_missing_but_not_declared_required() -> Result<()> {
    let root = json!({"dependencies":{"plugin":"1"}});
    let mut raw = json!({
        "lockfileVersion":2,"workspaces":{"":root},
        "packages":{"plugin":["plugin@1.0.0","",{
            "peerDependencies":{"host":"1"},"optionalPeers":["host"]
        },package("plugin","1.0.0")["integrity"]]}
    });
    let packages = bun::import(&encode(&raw)?)?;
    assert!(graph::validate(&root, &packages)?.contains("node_modules/plugin"));
    raw["packages"]["plugin"][2]["peerDependenciesMeta"]["host"]["optional"] = false.into();
    assert!(bun::import(&encode(&raw)?).is_err());
    Ok(())
}

#[test]
fn optional_peers_may_be_absent_but_not_incompatible() -> Result<()> {
    let manifest = json!({"dependencies":{"plugin":"1"}});
    let mut plugin = package("plugin", "1.0.0");
    plugin["peerDependencies"] = json!({"host":"^2"});
    plugin["peerDependenciesMeta"] = json!({"host":{"optional":true}});
    let mut packages = Packages::from([
        (String::new(), manifest.clone()),
        ("node_modules/plugin".into(), plugin),
    ]);
    assert_eq!(graph::validate(&manifest, &packages)?.len(), 1);
    packages.insert("node_modules/host".into(), package("host", "1.0.0"));
    assert!(graph::validate(&manifest, &packages).is_err());
    Ok(())
}

#[test]
fn registry_paths_and_integrity_must_both_match() {
    for invalid in [
        "../a",
        "@scope/a/b",
        "@../a",
        "a\\b",
        ".bin",
        "node_modules",
        "@org/..",
    ] {
        assert!(!graph::valid_name(invalid));
    }
    let mut record = package("right", "1.0.0");
    assert!(store::source("wrong", &record).is_err());
    record["integrity"] = "sha512-YQ==".into();
    assert!(store::source("right", &record).is_err());
}

#[test]
fn compatible_peers_share_the_highest_common_host_and_reuse_the_lock() -> Result<()> {
    let manifest = json!({"dependencies":{"left":"1","right":"1"}});
    let mut previous = Packages::new();
    for (name, spec) in [("left", ">=1 <3"), ("right", ">=2")] {
        let mut plugin = package(name, "1.0.0");
        plugin["peerDependencies"] = json!({"host":spec});
        previous.insert(graph::child("", name), plugin);
    }
    let mut fetches = 0;
    let solved = resolve::solve(Path::new("."), &manifest, &previous, |dir, names| {
        fetches += names.len();
        let name = names[0];
        let mut versions = json!({});
        for version in ["1.0.0", "2.1.0", "2.0.0", "3.0.0"] {
            let locked = package(name, version);
            versions[version] = json!({"name":name,"version":version,"dist":{"tarball":locked["resolved"],"integrity":locked["integrity"]}});
        }
        fs::write(dir.join("0"), encode(&json!({"versions":versions}))?)?;
        Ok(())
    })?;
    assert_eq!(solved["node_modules/host"]["version"], "2.1.0");
    assert_eq!(fetches, 1);
    assert_eq!(solved[""], manifest);
    assert!(graph::validate(&manifest, &solved)?.contains("node_modules/host"));
    let replay = resolve::solve(Path::new("."), &manifest, &solved, |_, _| {
        anyhow::bail!("unexpected registry request")
    })?;
    assert_eq!(encode(&replay)?, encode(&solved)?);
    Ok(())
}
