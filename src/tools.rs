use crate::{manager, node::Node};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, os::unix::fs::PermissionsExt, path::Path};

fn quote(path: &Path) -> Result<String> {
    let s = path.to_str().context("tool path must be UTF-8")?;
    Ok(format!("'{}'", s.replace('\'', "'\\''")))
}

pub fn install(home: &Path, node: &Node, package: &str) -> Result<()> {
    ensure!(
        !package.starts_with('-') && !package.is_empty(),
        "expected a package specifier"
    );
    let tools = home.join("tools");
    let bin = home.join("bin");
    fs::create_dir_all(&tools)?;
    fs::create_dir_all(&bin)?;
    let target = tools.join(format!(
        "{:x}",
        Sha256::digest(format!("{}:{package}", node.version))
    ));
    let mut npm = manager::command(home, node, &node.bin, "npm")?;
    let status = npm
        .current_dir(&tools)
        .arg("install")
        .arg("--prefix")
        .arg(&target)
        .args([
            "--no-save",
            "--no-package-lock",
            "--install-strategy=nested",
            "--",
            package,
        ])
        .status()?;
    manager::check(status, "installing tool")?;
    let bins = target.join("node_modules/.bin");
    let entries = fs::read_dir(&bins).context("package exposes no executable")?;
    for entry in entries {
        let entry = entry?;
        let output = bin.join(entry.file_name());
        let mut launcher = tempfile::NamedTempFile::new_in(&bin)?;
        writeln!(
            launcher,
            "#!/bin/sh\nexport PATH={}:\"$PATH\"\nexec {} \"$@\"",
            quote(&node.bin)?,
            quote(&entry.path())?
        )?;
        launcher
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
        launcher.persist(&output)?;
        println!("{}", output.display());
    }
    Ok(())
}
