use super::{Artifact, extract, relative};
use anyhow::{Context, Result, ensure};
use rustix::fs::ioctl_ficlone;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Copy,
    Clone,
    Hardlink,
}

impl Mode {
    pub(super) fn select(home: &Path, stage: &Path, hardlink: bool) -> Result<Self> {
        if hardlink {
            return Ok(Self::Hardlink);
        }
        let store = home.join("store");
        fs::create_dir_all(&store)?;
        let src = tempfile::tempfile_in(store)?;
        let dest = tempfile::tempfile_in(stage)?;
        Ok(if ioctl_ficlone(dest, src).is_ok() {
            Self::Clone
        } else {
            Self::Copy
        })
    }
}

type Index = BTreeMap<PathBuf, String>;

fn checksum(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn unpack(archive: File, cache: &Path) -> Result<Index> {
    let parent = cache.parent().context("missing store directory")?;
    fs::create_dir_all(parent)?;
    let lock = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(cache.with_extension("lock"))?;
    lock.lock()?;
    if cache.try_exists()? {
        ensure!(cache.symlink_metadata()?.is_dir(), "invalid expanded cache");
        return Ok(serde_json::from_slice(&fs::read(
            cache.join("index.json"),
        )?)?);
    }
    let temp = tempfile::tempdir_in(parent)?;
    let src = temp.path().join("files");
    let manifest = extract(archive, &src)?;
    super::executables(&manifest, |_, file| {
        let target = src.join(file);
        ensure!(target.is_file(), "missing executable {file:?}");
        fs::set_permissions(target, fs::Permissions::from_mode(0o755))?;
        Ok(())
    })?;
    let mut index = Index::new();
    for entry in WalkDir::new(&src).min_depth(1) {
        let entry = entry?;
        let path = entry.path();
        let key = path.strip_prefix(&src)?.to_owned();
        if entry.file_type().is_dir() {
            index.insert(key, String::new());
            continue;
        }
        let executable = entry.metadata()?.permissions().mode() & 0o111 != 0;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if executable { 0o555 } else { 0o444 }),
        )?;
        index.insert(key, checksum(path)?);
    }
    fs::write(temp.path().join("index.json"), serde_json::to_vec(&index)?)?;
    fs::rename(temp.path(), cache)?;
    Ok(index)
}

pub(super) fn install(
    artifact: &Artifact<'_>,
    archive: File,
    home: &Path,
    dest: &Path,
    mode: Mode,
) -> Result<Value> {
    if mode == Mode::Copy {
        return extract(archive, dest);
    }
    let cache = home
        .join("store/expanded")
        .join(artifact.algorithm)
        .join(crate::native::hex(&artifact.digest));
    let index = unpack(archive, &cache)?;
    let files = cache.join("files");
    ensure!(files.symlink_metadata()?.is_dir(), "invalid cache root");
    fs::create_dir_all(dest)?;
    for (key, expected) in index {
        ensure!(relative(&key), "invalid cache key");
        let input = files.join(&key);
        let target = dest.join(&key);
        let meta = input.symlink_metadata()?;
        if expected.is_empty() {
            ensure!(meta.is_dir(), "changed cache directory");
            fs::create_dir(&target)?;
            continue;
        }
        ensure!(
            meta.is_file() && meta.permissions().readonly() && checksum(&input)? == expected,
            "expanded cache integrity mismatch for {}",
            input.display()
        );
        if mode == Mode::Hardlink {
            fs::hard_link(&input, &target)
                .context("hardlinks require the store and checkout on one filesystem")?;
        } else {
            let output = File::create_new(&target)?;
            ioctl_ficlone(&output, File::open(input)?)?;
            output.set_permissions(fs::Permissions::from_mode(
                0o600 | meta.permissions().mode() & 0o155,
            ))?;
        }
    }
    Ok(serde_json::from_slice(&fs::read(
        dest.join("package.json"),
    )?)?)
}
