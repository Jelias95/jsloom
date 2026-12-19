use super::{bind, bundle, library_dir};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::ErrorKind,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
};

fn view(home: &Path, bin: &Path) -> PathBuf {
    let key = Sha256::digest(home.as_os_str().as_encoded_bytes());
    bin.with_file_name(format!(".jsloom-bin-{key:x}"))
}

pub fn selected_bin(home: &Path, bin: PathBuf, name: &str) -> PathBuf {
    let local = view(home, &bin);
    if local.join(name).is_file() {
        local
    } else {
        bin
    }
}

// 3.2 caches predate the marker. Inspect the interpreter without starting
// a binary that may point into another container's filesystem.
fn legacy_binding(dir: &Path, loader: &str, binary: &Path) -> Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    let output = Command::new(dir.join("patchelf"))
        .arg("--print-interpreter")
        .arg(binary)
        .output()?;
    ensure!(output.status.success(), "could not inspect cached runtime");
    let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    let tag = b"/.linux-";
    Ok(path.windows(tag.len()).any(|part| part == tag)
        && path != dir.join(loader).as_os_str().as_encoded_bytes())
}

// Linux requires an absolute PT_INTERP. A sibling bin directory keeps npm's
// relative layout and never repatches an executable used by another mount.
pub fn activate(home: &Path, bin: &mut PathBuf, name: &str) -> Result<()> {
    let local = view(home, bin);
    if local.join(name).is_file() {
        *bin = local;
        return Ok(());
    }
    let bundle = bundle()?;
    let dir = library_dir(home, &bundle);
    match fs::read(bin.join(".jsloom-loader")) {
        Ok(path) if path.is_empty() || path == dir.as_os_str().as_encoded_bytes() => return Ok(()),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if !legacy_binding(&dir, bundle.loader, &bin.join(name))? {
                return Ok(());
            }
        }
        Err(err) => return Err(err.into()),
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(bin.join(".jsloom-bind.lock"))?;
    lock.lock()?;
    if !local.join(name).is_file() {
        let stage = tempfile::tempdir_in(bin.parent().context("missing runtime directory")?)?;
        let binary = stage.path().join(name);
        fs::copy(bin.join(name), &binary)?;
        if name == "node" {
            for tool in ["npm", "npx", "corepack"] {
                if bin.join(tool).is_file() {
                    symlink(Path::new("../bin").join(tool), stage.path().join(tool))?;
                }
            }
        }
        bind(home, &binary, &dir, bundle.loader)?;
        fs::rename(stage.path(), &local)?;
    }
    *bin = local;
    Ok(())
}
