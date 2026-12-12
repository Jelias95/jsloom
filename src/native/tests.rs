use super::*;
use serde_json::json;

fn package(name: &str, version: &str) -> Value {
    json!({"version":version,"resolved":store::url(name,version),"integrity":format!("sha256-{}=","A".repeat(43))})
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
    mac["os"] = json!(["darwin"]);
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
fn publication_failure_restores_earlier_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let stage = tempfile::tempdir_in(root.path())?;
    fs::write(root.path().join(MANIFEST), "original")?;
    fs::write(stage.path().join(MANIFEST), "new")?;
    assert!(install::publish(root.path(), stage.path(), &[MANIFEST, LOCK]).is_err());
    assert_eq!(fs::read_to_string(root.path().join(MANIFEST))?, "original");
    Ok(())
}
