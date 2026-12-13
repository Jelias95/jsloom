use super::{Artifact, Options, extract, relative};
use anyhow::{Context, Result, ensure};
#[cfg(target_os = "linux")]
use rustix::fs::ioctl_ficlone;
#[cfg(unix)]
use rustix::fs::{AtFlags, Mode as Permissions, OFlags, linkat, mkdirat, openat};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Copy,
    Private,
    #[cfg(target_os = "linux")]
    Clone,
    Hardlink,
}

impl Mode {
    pub(super) fn select(home: &Path, stage: &Path, options: &Options) -> Result<Self> {
        if options.hardlink {
            return Ok(Self::Hardlink);
        }
        #[cfg(target_os = "linux")]
        {
            let store = home.join("store");
            fs::create_dir_all(&store)?;
            let src = tempfile::tempfile_in(store)?;
            let dest = tempfile::tempfile_in(stage)?;
            if ioctl_ficlone(dest, src).is_ok() {
                return Ok(Self::Clone);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (home, stage);
        Ok(if options.reuse {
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
    extract(archive()?, &src)?;
    let mut index = Index::new();
    for entry in WalkDir::new(&src).min_depth(1) {
        let entry = entry?;
        let path = entry.path();
        let key = path.strip_prefix(&src)?.to_owned();
        if entry.file_type().is_dir() {
            index.insert(key, String::new());
            continue;
        }
        #[cfg(unix)]
        let executable = entry.metadata()?.permissions().mode() & 0o111 != 0;
        #[cfg(unix)]
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if executable { 0o555 } else { 0o444 }),
        )?;
        #[cfg(windows)]
        {
            let mut permissions = entry.metadata()?.permissions();
            permissions.set_readonly(true);
            fs::set_permissions(path, permissions)?;
        }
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

#[cfg(unix)]
struct Transfer {
    source: File,
    destination: File,
    mode: Mode,
}

#[cfg(unix)]
impl Transfer {
    fn entry(&self, (key, expected): (&PathBuf, &String)) -> Result<()> {
        ensure!(relative(key), "invalid cache key");
        if expected.is_empty() {
            let _dir = openat(
                &self.source,
                key,
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC,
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
                Permissions::from_bits_truncate((0o600 | meta.permissions().mode() & 0o155) as _);
            let dst = File::from(openat(
                &self.destination,
                key,
                OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::RDWR,
                permissions,
            )?);
            match self.mode {
                #[cfg(target_os = "linux")]
                Mode::Clone => {
                    ioctl_ficlone(&dst, src)?;
                    checksum(dst)?
                }
                _ => private_copy(src, dst)?,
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

#[cfg(windows)]
struct Transfer<'a> {
    source: &'a Path,
    destination: &'a Path,
    mode: Mode,
}

#[cfg(windows)]
impl Transfer<'_> {
    fn entry(&self, (key, expected): (&PathBuf, &String)) -> Result<()> {
        ensure!(relative(key), "invalid cache key");
        let src = self.source.join(key);
        let dst = self.destination.join(key);
        let meta = src.symlink_metadata()?;
        if expected.is_empty() {
            ensure!(crate::platform::directory(&meta), "changed cache directory");
            fs::create_dir(dst)?;
            return Ok(());
        }
        ensure!(
            meta.is_file() && meta.permissions().readonly(),
            "changed cache file"
        );
        let digest = if self.mode == Mode::Hardlink {
            fs::hard_link(src, &dst).context("hardlinks require a single volume")?;
            checksum(File::open(dst)?)?
        } else {
            private_copy(File::open(src)?, File::create_new(dst)?)?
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
    #[cfg(windows)]
    let transfer = Transfer {
        source: &files,
        destination: dest,
        mode,
    };
    #[cfg(unix)]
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
        crate::parallel::for_each(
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
