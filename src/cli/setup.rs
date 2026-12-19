use crate::{
    manager::{self, Manager},
    native, node, platform, project,
    registry::Registry,
};
use anyhow::{Context, Result, ensure};
use std::{fs::File, io::Write, path::Path, process::Command};

pub fn install(home: &Path, db: &Registry, spec: &str) -> Result<()> {
    if let Some(version) = spec.strip_prefix("node@") {
        let node = node::ensure_managed(home, version)?;
        db.keep_runtime(platform::node_root(&node.bin)?)?;
        println!("node@{} {}", node.version, node.bin.display());
    } else {
        let pm = if matches!(spec.split('@').next(), Some("deno" | "bun")) {
            let pm = Manager::managed_runtime(home, spec)?;
            db.keep_runtime(pm.bin.ancestors().nth(2).context("missing runtime root")?)?;
            pm
        } else {
            let node = node::ensure(home, "lts/*")?;
            Manager::ensure(home, &node, spec)?
        };
        println!("{} {}", pm.id, pm.bin.display());
    }
    Ok(())
}

pub fn pin(home: &Path, db: &Registry, cwd: &Path, spec: &str) -> Result<()> {
    let (name, request) = spec.split_once('@').context("expected runtime@version")?;
    let (root, version) = match name {
        "node" => {
            let root = project::pin_root(cwd)?;
            let node = node::ensure(home, request)?;
            if node.bin.starts_with(home.join("runtimes/node")) {
                db.keep_runtime(platform::node_root(&node.bin)?)?;
            }
            (root, node.version)
        }
        "bun" | "deno" => {
            let project = project::Project::find(cwd, None)?;
            ensure!(
                project.manager.split('@').next() == Some(name),
                "not a {name} project"
            );
            let pm = Manager::runtime(home, spec, true)?;
            let (_, version) = pm.id.split_once('@').context("missing runtime version")?;
            if name == "bun" {
                project::check_bun_pin(&project.root, version)?;
            }
            (project.root, version.to_owned())
        }
        _ => anyhow::bail!("expected node, bun or deno"),
    };
    let _guard = crate::session::exclusive(home, &root)?;
    let mut temp = tempfile::NamedTempFile::new_in(&root)?;
    writeln!(temp, "{version}")?;
    temp.persist(root.join(format!(".{name}-version")))?;
    println!("Pinned {name}@{version} in {}", root.display());
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub enum Init<'a> {
    #[default]
    Native,
    Node(&'a str),
    Bun,
    Deno,
}

pub fn init_manager<'a>(
    runtime: Option<&'a str>,
    preferred: Option<&'a str>,
    native: bool,
) -> Result<Init<'a>> {
    let plan = match (runtime, preferred) {
        (Some("node"), Some("deno")) => anyhow::bail!("Deno isn't a Node package manager"),
        (None, Some("bun")) | (Some("bun"), None | Some("bun")) => Init::Bun,
        (None, Some("deno")) | (Some("deno"), None | Some("deno")) => Init::Deno,
        (None | Some("node"), None | Some(native::NAME)) => Init::default(),
        (None | Some("node"), Some(manager)) => Init::Node(manager),
        _ => anyhow::bail!("conflicting runtime and manager"),
    };
    ensure!(!native || plan == Init::Native, "conflicting managers");
    Ok(plan)
}

pub fn init(home: &Path, cwd: &Path, plan: Init<'_>) -> Result<()> {
    let (manager, generated): (_, &[&str]) = match plan {
        Init::Native => (native::NAME, &[]),
        Init::Deno => ("deno", &["main.ts"]),
        Init::Bun => ("bun", &["tsconfig.json", "node_modules"]),
        Init::Node(name) => (name, &[]),
    };
    let conflicts = ["package.json", "deno.json", "deno.jsonc", "deno.lock"]
        .into_iter()
        .chain(generated.iter().copied())
        .chain(project::LOCKS.iter().map(|(name, _)| *name));
    for file in conflicts {
        let path = cwd.join(file);
        ensure!(
            !path.try_exists()? && !path.is_symlink(),
            "{file} already exists"
        );
    }
    let spec = manager::default_spec(manager, true);
    if matches!(plan, Init::Bun | Init::Deno) {
        let spec = project::runtime_spec(cwd, manager)?;
        let pm = Manager::runtime(home, &spec, true)?;
        let mut cmd = Command::new(manager::executable(&pm.bin, manager));
        crate::download::configure(&mut cmd)?;
        cmd.current_dir(cwd).arg("init");
        if manager == "deno" {
            cmd.arg("--empty");
        } else {
            cmd.args(["--minimal", "--yes"]);
        }
        return manager::check(cmd.status()?, "project initialization");
    }
    let path = cwd.join("package.json");
    let name = cwd
        .file_name()
        .context("expected a project directory")?
        .to_string_lossy()
        .to_lowercase()
        .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-");
    let mut data = serde_json::json!({"name":name,"private":true,"version":"0.1.0","type":"module","scripts":{}});
    if manager == native::NAME {
        return native::init(cwd, &data);
    }
    let node = node::ensure(home, "lts/*")?;
    let pm = if manager == "bun" {
        data["engines"]["node"] = node.version.into();
        Manager::runtime(home, spec, true)?
    } else {
        Manager::ensure(home, &node, spec)?
    };
    data["packageManager"] = pm.id.as_str().into();
    writeln!(
        File::create_new(path)?,
        "{}",
        serde_json::to_string_pretty(&data)?
    )?;
    println!("Initialized {} ({})", cwd.display(), pm.id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Init, init_manager};

    #[test]
    fn initialization_never_silently_switches_ecosystems() {
        for (runtime, expected) in [("bun", Init::Bun), ("deno", Init::Deno)] {
            assert!(init_manager(Some(runtime), None, true).is_err());
            assert!(init_manager(Some(runtime), Some("npm"), false).is_err());
            assert_eq!(
                init_manager(Some(runtime), Some(runtime), false).unwrap(),
                expected
            );
        }
        assert!(init_manager(Some("node"), Some("deno"), false).is_err());
        assert_eq!(init_manager(Some("bun"), None, false).unwrap(), Init::Bun);
        assert_eq!(init_manager(None, Some("deno"), false).unwrap(), Init::Deno);
        assert_eq!(init_manager(None, None, true).unwrap(), Init::Native);
        assert_eq!(
            init_manager(Some("node"), Some("bun"), false).unwrap(),
            Init::Node("bun")
        );
        assert!(init_manager(None, Some("pnpm"), true).is_err());
        assert_eq!(
            init_manager(Some("node"), Some("pnpm"), false).unwrap(),
            Init::Node("pnpm")
        );
    }
}
