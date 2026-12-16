use crate::{manager::Manager, native, node, platform, project, registry::Registry};
use anyhow::{Context, Result, ensure};
use std::{fs::File, io::Write, path::Path};

pub fn install(home: &Path, db: &Registry, spec: &str) -> Result<()> {
    if let Some(version) = spec.strip_prefix("node@") {
        let node = node::ensure_managed(home, version)?;
        db.keep_runtime(platform::node_root(&node.bin)?)?;
        println!("node@{} {}", node.version, node.bin.display());
    } else {
        let node = node::ensure(home, "lts/*")?;
        let pm = Manager::ensure(home, &node, spec)?;
        if matches!(pm.name.as_str(), "deno" | "bun") {
            db.keep_runtime(pm.bin.ancestors().nth(2).context("missing runtime root")?)?;
        }
        println!("{} {}", pm.id, pm.bin.display());
    }
    Ok(())
}

pub fn pin(home: &Path, db: &Registry, cwd: &Path, spec: &str) -> Result<()> {
    let version = spec
        .strip_prefix("node@")
        .context("expected node@<version>")?;
    let root = project::pin_root(cwd)?;
    let node = node::ensure(home, version)?;
    let mut temp = tempfile::NamedTempFile::new_in(&root)?;
    writeln!(temp, "{}", node.version)?;
    temp.persist(root.join(".node-version"))?;
    println!("Pinned node@{} in {}", node.version, root.display());
    if node.bin.starts_with(home.join("runtimes/node")) {
        db.keep_runtime(platform::node_root(&node.bin)?)?;
    }
    Ok(())
}

pub fn init(home: &Path, cwd: &Path, preferred: Option<&str>) -> Result<()> {
    let path = cwd.join("package.json");
    ensure!(!path.exists(), "package.json already exists");
    let name = cwd
        .file_name()
        .context("expected a project directory")?
        .to_string_lossy()
        .to_lowercase()
        .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-");
    let mut data = serde_json::json!({"name":name,"private":true,"version":"0.1.0","type":"module","scripts":{}});
    if preferred == Some(native::NAME) {
        return native::init(cwd, &data);
    }
    let spec = crate::manager::default_spec(preferred.unwrap_or("pnpm"), true);
    let node = node::ensure(home, "lts/*")?;
    let pm = Manager::ensure(home, &node, spec)?;
    data["packageManager"] = pm.id.as_str().into();
    writeln!(
        File::create_new(path)?,
        "{}",
        serde_json::to_string_pretty(&data)?
    )?;
    println!("Initialized {} ({})", cwd.display(), pm.id);
    Ok(())
}
