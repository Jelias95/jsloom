use crate::{
    manager::{self, Manager},
    node,
    project::{self, Project},
};
use anyhow::{Context, Result, ensure};
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::{env, fs, path::Path, process::Command};

const NAMES: &[&str] = &["node", "npm", "npx", "pnpm", "yarn", "bun", "deno"];

pub fn invoked_as() -> Option<&'static str> {
    let arg = env::args_os().next()?;
    let file = Path::new(&arg).file_name()?;
    #[cfg(windows)]
    let file = Path::new(file).file_stem()?;
    NAMES.iter().copied().find(|name| file == *name)
}

pub fn env_script(home: &Path, off: bool) -> Result<()> {
    let shims = home.join("shims");
    if !off {
        fs::create_dir_all(&shims)?;
        ensure!(
            fs::symlink_metadata(&shims)?.is_dir(),
            "invalid shim directory"
        );
        let exe = env::current_exe()?;
        #[cfg(windows)]
        for name in NAMES {
            let temp = tempfile::tempdir_in(&shims)?;
            let file = format!("{name}.exe");
            let new = temp.path().join(&file);
            if fs::hard_link(&exe, &new).is_err() {
                fs::copy(&exe, &new)?;
            }
            fs::rename(new, shims.join(file))?;
        }
        #[cfg(unix)]
        for name in NAMES {
            let link = shims.join(name);
            if fs::read_link(&link).as_ref().ok() == Some(&exe) {
                continue;
            }
            if link.is_symlink() {
                let temp = tempfile::tempdir_in(&shims)?;
                let new = temp.path().join(name);
                symlink(&exe, &new)?;
                fs::rename(new, &link)?;
            } else {
                symlink(&exe, &link).with_context(|| format!("creating {}", link.display()))?;
            }
        }
    }
    let original = env::var_os("PATH").context("missing PATH")?;
    let rest = env::split_paths(&original).filter(|p| p != &shims);
    let path = env::join_paths((!off).then_some(&shims).into_iter().cloned().chain(rest))?;
    #[cfg(windows)]
    println!(
        "$env:Path = '{}'",
        path.to_str()
            .context("PATH must be Unicode")?
            .replace('\'', "''")
    );
    #[cfg(unix)]
    println!(
        "export PATH='{}'",
        path.to_str()
            .context("PATH must be UTF-8")?
            .replace('\'', "'\\''")
    );
    Ok(())
}

pub fn selection(cwd: &Path, preferred: Option<&str>) -> Result<(String, Option<String>)> {
    if project::nearest(cwd).is_some() {
        let p = Project::find(cwd, preferred)?;
        let node = if p.node == "none" {
            "lts/*".into()
        } else {
            p.node
        };
        return Ok((node, Some(p.manager)));
    }
    for dir in cwd.ancestors() {
        if let Some(spec) = project::node_spec(dir, &serde_json::Value::Null)? {
            return Ok((spec, None));
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    Ok(("lts/*".into(), None))
}

pub fn dispatch(home: &Path, name: &str) -> Result<Command> {
    let cwd = env::current_dir()?;
    let (spec, project_manager) = selection(&cwd, None)?;
    let requested = if name == "npx" { "npm" } else { name };
    let pin = project_manager
        .as_deref()
        .filter(|pin| pin.split('@').next() == Some(requested))
        .unwrap_or_else(|| manager::default_spec(requested, false));
    if matches!(name, "bun" | "deno") {
        let pm = Manager::runtime(home, pin, true)?;
        let mut cmd = Command::new(manager::executable(&pm.bin, name));
        crate::download::configure(&mut cmd)?;
        cmd.args(env::args_os().skip(1));
        return Ok(cmd);
    }
    let node = node::ensure(home, &spec)?;
    let mut cmd = if name == "node" {
        manager::command(home, &node, &node.bin, name)?
    } else {
        let pm = Manager::ensure(home, &node, pin)?;
        if name == "npx" {
            manager::command(home, &node, &pm.bin, name)?
        } else {
            pm.cmd(home, Some(&node), &cwd)?
        }
    };
    cmd.args(env::args_os().skip(1));
    Ok(cmd)
}
