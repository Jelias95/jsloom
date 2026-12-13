use super::{Artifact, Options, extract, relative};
use anyhow::{Context, Result, ensure};
use rustix::fs::ioctl_ficlone;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Copy,
    Private,
    Clone,
    Hardlink,
}

impl Mode {
    pub(super) fn select(home: &Path, stage: &Path, options: &Options) -> Result<Self> {
        if options.hardlink {
            return Ok(Self::Hardlink);
        }
        let store = home.join("store");
        fs::create_dir_all(&store)?;
        let src = tempfile::tempfile_in(store)?;
        let dest = tempfile::tempfile_in(stage)?;
        Ok(if ioctl_ficlone(dest, src).is_ok() {
            Self::Clone
        } else if options.reuse {
            Self::Private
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

fn unpack(cache: &Path, archive: impl FnOnce() -> Result<File>) -> Result<Index> {
    let cached = || -> Result<Index> {
        ensure!(cache.symlink_metadata()?.is_dir(), "invalid expanded cache");
        Ok(serde_json::from_slice(&fs::read(
            cache.join("index.json"),
        )?)?)
    };
    if cache.try_exists()? {
        return cached();
    }
    let parent = cache.parent().context("missing store directory")?;
    fs::create_dir_all(parent)?;
    let lock = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(cache.with_extension("lock"))?;
    lock.lock()?;
    if cache.try_exists()? {
        return cached();
    }
    let temp = tempfile::tempdir_in(parent)?;
    let src = temp.path().join("files");
    let manifest = extract(archive()?, &src)?;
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

fn private_copy(input: &Path, target: &Path, permissions: u32) -> Result<String> {
    let mut src = File::open(input)?;
    let mut dst = File::options()
        .write(true)
        .create_new(true)
        .mode(permissions)
        .open(target)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 32768];
    loop {
        let n = src.read(&mut buffer)?;
        if n == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        hash.update(&buffer[..n]);
        dst.write_all(&buffer[..n])?;
    }
}

pub(super) fn install(
    artifact: &Artifact<'_>,
    home: &Path,
    dest: &Path,
    mode: Mode,
    options: &Options,
    parallel_files: bool,
) -> Result<Value> {
    if mode == Mode::Copy {
        return extract(artifact.open(home, options.offline)?, dest);
    }
    let cache = home
        .join("store/expanded")
        .join(artifact.algorithm)
        .join(crate::native::hex(&artifact.digest));
    let open = || artifact.open(home, options.offline);
    let index = if options.reuse {
        unpack(&cache, open)?
    } else {
        let archive = open()?;
        unpack(&cache, || Ok(archive))?
    };
    let files = cache.join("files");
    ensure!(files.symlink_metadata()?.is_dir(), "invalid cache root");
    fs::create_dir_all(dest)?;
    let install = |(key, expected): (&PathBuf, &String)| -> Result<()> {
        ensure!(relative(key), "invalid cache key");
        let input = files.join(key);
        let target = dest.join(key);
        let meta = input.symlink_metadata()?;
        if expected.is_empty() {
            ensure!(meta.is_dir(), "changed cache directory");
            fs::create_dir(&target)?;
            return Ok(());
        }
        ensure!(
            meta.is_file() && meta.permissions().readonly(),
            "changed cache file"
        );
        let permissions = 0o600 | meta.permissions().mode() & 0o155;
        let actual = match mode {
            Mode::Private => private_copy(&input, &target, permissions)?,
            Mode::Hardlink => {
                fs::hard_link(&input, &target)
                    .context("hardlinks require the store and checkout on one filesystem")?;
                checksum(&target)?
            }
            Mode::Clone => {
                let output = File::create_new(&target)?;
                ioctl_ficlone(&output, File::open(input.as_path())?)?;
                output.set_permissions(fs::Permissions::from_mode(permissions))?;
                checksum(&target)?
            }
            Mode::Copy => unreachable!(),
        };
        ensure!(
            actual == *expected,
            "expanded cache integrity mismatch for {}",
            input.display()
        );
        Ok(())
    };
    if parallel_files && index.len() >= 256 {
        index
            .iter()
            .filter(|(_, digest)| digest.is_empty())
            .try_for_each(install)?;
        super::parallel(
            index.iter().filter(|(_, digest)| !digest.is_empty()),
            install,
        )?;
    } else {
        index.iter().try_for_each(install)?;
    }
    Ok(serde_json::from_slice(&fs::read(
        dest.join("package.json"),
    )?)?)
}
