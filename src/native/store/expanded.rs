use super::{Artifact, Options, extract, relative};
use anyhow::{Context, Result, ensure};
use rustix::fs::{AtFlags, Mode as Permissions, OFlags, ioctl_ficlone, linkat, mkdirat, openat};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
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

fn checksum(mut file: File) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(hash.finalize().into())
}

fn matches_digest(digest: &[u8; 32], expected: &str) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    expected.len() == 64
        && digest
            .iter()
            .zip(expected.as_bytes().as_chunks::<2>().0)
            .all(|(&b, &pair)| pair == [HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]])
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
        index.insert(key, crate::native::hex(&checksum(File::open(path)?)?));
    }
    fs::write(temp.path().join("index.json"), serde_json::to_vec(&index)?)?;
    fs::rename(temp.path(), cache)?;
    Ok(index)
}

fn private_copy(mut src: File, mut dst: File) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 16384];
    loop {
        let n = src.read(&mut buffer)?;
        if n == 0 {
            return Ok(hash.finalize().into());
        }
        hash.update(&buffer[..n]);
        dst.write_all(&buffer[..n])?;
    }
}

struct Transfer {
    source: File,
    destination: File,
    mode: Mode,
}

impl Transfer {
    fn entry(&self, (key, expected): (&PathBuf, &String)) -> Result<()> {
        ensure!(relative(key), "invalid cache key");
        if expected.is_empty() {
            let _dir = openat(
                &self.source,
                key,
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::PATH | OFlags::CLOEXEC,
                Permissions::empty(),
            )?;
            mkdirat(
                &self.destination,
                key,
                Permissions::from_bits_truncate(0o777),
            )?;
            return Ok(());
        }
        let input = if self.mode == Mode::Hardlink {
            linkat(&self.source, key, &self.destination, key, AtFlags::empty())
                .context("hardlinks require the store and checkout on one filesystem")?;
            &self.destination
        } else {
            &self.source
        };
        let src = File::from(openat(
            input,
            key,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Permissions::empty(),
        )?);
        let meta = src.metadata()?;
        ensure!(
            meta.is_file() && meta.permissions().readonly(),
            "changed cache file"
        );
        let digest = if self.mode == Mode::Hardlink {
            checksum(src)?
        } else {
            let permissions =
                Permissions::from_bits_truncate(0o600 | meta.permissions().mode() & 0o155);
            let dst = File::from(openat(
                &self.destination,
                key,
                OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::RDWR,
                permissions,
            )?);
            if self.mode == Mode::Clone {
                ioctl_ficlone(&dst, src)?;
                checksum(dst)?
            } else {
                private_copy(src, dst)?
            }
        };
        ensure!(
            matches_digest(&digest, expected),
            "expanded cache integrity mismatch for {}",
            key.display()
        );
        Ok(())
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
    let transfer = Transfer {
        source: File::open(files)?,
        destination: File::open(dest)?,
        mode,
    };
    let install = |entry| transfer.entry(entry);
    if parallel_files && index.len() >= 128 {
        index
            .iter()
            .filter(|(_, digest)| digest.is_empty())
            .try_for_each(install)?;
        super::parallel(
            index.iter().filter(|(_, digest)| !digest.is_empty()),
            4,
            install,
        )?;
    } else {
        index.iter().try_for_each(install)?;
    }
    Ok(serde_json::from_slice(&fs::read(
        dest.join("package.json"),
    )?)?)
}
