use super::{LOCK, MANIFEST};
use crate::registry::Registry;
use anyhow::{Context, Result, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

const MODULES: &str = "node_modules";
const STAGE_PREFIX: &str = ".jsloom-stage-";

pub(super) fn unmanaged(root: &Path, db: &Registry) -> Result<bool> {
    let modules = root.join(MODULES);
    Ok(modules.is_symlink()
        || (modules.try_exists()? && (!modules.is_dir() || db.stamp(root)?.is_none())))
}

fn require_owned(root: &Path, db: &Registry) -> Result<()> {
    ensure!(
        !unmanaged(root, db)?,
        "unmanaged or replaced node_modules: move it aside before installing"
    );
    Ok(())
}

pub(super) fn stage(root: &Path, db: &Registry) -> Result<TempDir> {
    require_owned(root, db)?;
    Ok(tempfile::Builder::new()
        .prefix(STAGE_PREFIX)
        .tempdir_in(root)?)
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Identity {
    device: u64,
    inode: u64,
    digest: Option<[u8; 32]>,
}

fn identity(path: &Path, directory: bool) -> Result<Option<Identity>> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let digest = if directory {
        ensure!(meta.is_dir(), "expected directory: {}", path.display());
        None
    } else {
        ensure!(meta.is_file(), "expected regular file: {}", path.display());
        let mut hash = Sha256::new();
        io::copy(&mut fs::File::open(path)?, &mut hash)?;
        Some(hash.finalize().into())
    };
    Ok(Some(Identity {
        device: meta.dev(),
        inode: meta.ino(),
        digest,
    }))
}

#[derive(Serialize, Deserialize)]
struct Change {
    name: String,
    old: Option<Identity>,
    new: Identity,
}

impl Change {
    fn apply(&self, from: &Path, to: &Path) -> Result<()> {
        let flags = if self.old.is_some() {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        renameat_with(CWD, from.join(&self.name), CWD, to.join(&self.name), flags)
            .with_context(|| format!("moving {} into {}", self.name, to.display()))
    }
}

#[derive(Serialize, Deserialize)]
struct Journal {
    stage: PathBuf,
    root_id: Identity,
    stage_id: Identity,
    changes: Vec<Change>,
}

impl Journal {
    fn prepare(root: &Path, temp: TempDir, files: &[&str], db: &Registry) -> Result<Self> {
        let mut changes = Vec::with_capacity(files.len());
        for &name in files {
            let old = identity(&root.join(name), name == MODULES)?;
            ensure!(old.is_some() || name == MODULES, "missing {name}");
            let new = identity(&temp.path().join(name), name == MODULES)?
                .context("missing staged entry")?;
            changes.push(Change {
                name: name.into(),
                old,
                new,
            });
        }
        let journal = Self {
            stage: temp.path().to_owned(),
            root_id: identity(root, true)?.context("missing project")?,
            stage_id: identity(temp.path(), true)?.context("missing stage")?,
            changes,
        };
        db.begin_publication(root, &serde_json::to_vec(&journal)?)?;
        let _ = temp.keep();
        Ok(journal)
    }

    // Either side of each atomic exchange identifies progress, even if recovery itself was killed.
    fn rollback(&self, root: &Path, db: &Registry) -> Result<()> {
        ensure!(
            self.stage.parent() == Some(root)
                && self
                    .stage
                    .file_name()
                    .is_some_and(|s| s.as_encoded_bytes().starts_with(STAGE_PREFIX.as_bytes()))
                && identity(root, true)?.as_ref() == Some(&self.root_id)
                && identity(&self.stage, true)?.as_ref() == Some(&self.stage_id),
            "checkout or staging directory replaced; inspect {}",
            self.stage.display()
        );
        let mut done = 0;
        for (index, change) in self.changes.iter().enumerate() {
            let name = change.name.as_str();
            ensure!(
                matches!(name, MANIFEST | LOCK | MODULES),
                "invalid publication entry"
            );
            let live = identity(&root.join(name), name == MODULES)?;
            let staged = identity(&self.stage.join(name), name == MODULES)?;
            if live.as_ref() == Some(&change.new) && staged == change.old && index == done {
                done += 1;
            } else {
                ensure!(
                    live == change.old && staged.as_ref() == Some(&change.new),
                    "{name} changed during interrupted install; inspect {} before retrying",
                    self.stage.display()
                );
            }
        }
        for change in self.changes[..done].iter().rev() {
            change.apply(root, &self.stage)?;
        }
        db.finish_publication(root, || Ok(()))?;
        self.cleanup();
        Ok(())
    }

    fn cleanup(&self) {
        if let Err(e) = fs::remove_dir_all(&self.stage) {
            eprintln!("jsl: could not clean {}: {e}", self.stage.display());
        }
    }
}

pub fn recover(root: &Path, db: &Registry, bytes: &[u8]) -> Result<()> {
    serde_json::from_slice::<Journal>(bytes)?.rollback(root, db)
}

pub(super) fn publish(
    root: &Path,
    temp: TempDir,
    files: &[&str],
    db: &Registry,
    before_commit: impl FnOnce() -> Result<()>,
    record: impl FnOnce() -> Result<()>,
) -> Result<()> {
    require_owned(root, db)?;
    let journal = Journal::prepare(root, temp, files, db)?;
    let result = journal
        .changes
        .iter()
        .try_for_each(|change| change.apply(&journal.stage, root))
        .and_then(|()| before_commit())
        .and_then(|()| db.finish_publication(root, record));
    if let Err(error) = result {
        journal.rollback(root, db).with_context(|| {
            format!("install failed ({error:#}); could not restore prior install")
        })?;
        return Err(error);
    }
    journal.cleanup();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: &[&str] = &[MANIFEST, LOCK, MODULES];

    fn fixture(root: &Path, existing: bool) -> Result<TempDir> {
        let stage = tempfile::Builder::new()
            .prefix(STAGE_PREFIX)
            .tempdir_in(root)?;
        for name in [MANIFEST, LOCK] {
            fs::write(root.join(name), "original")?;
            fs::write(stage.path().join(name), "new")?;
        }
        if existing {
            fs::create_dir(root.join(MODULES))?;
            fs::write(root.join(MODULES).join("original"), "ok")?;
        }
        fs::create_dir(stage.path().join(MODULES))?;
        Ok(stage)
    }

    #[test]
    fn reopen_after_every_exchange_and_partial_rollback() -> Result<()> {
        for existing in [false, true] {
            for count in 0..=FILES.len() {
                for reversed in 0..=count {
                    let home = tempfile::tempdir()?;
                    let root = home.path();
                    let db = Registry::open(root)?;
                    let journal = Journal::prepare(root, fixture(root, existing)?, FILES, &db)?;
                    for change in &journal.changes[..count] {
                        change.apply(&journal.stage, root)?;
                    }
                    for change in journal.changes[..count].iter().rev().take(reversed) {
                        change.apply(root, &journal.stage)?;
                    }
                    drop(db);
                    let db = Registry::open(root)?;
                    let bytes = db.pending(root)?.unwrap();
                    recover(root, &db, &bytes)?;
                    for name in [MANIFEST, LOCK] {
                        assert_eq!(fs::read_to_string(root.join(name))?, "original");
                    }
                    assert_eq!(root.join(MODULES).exists(), existing);
                    assert_eq!(root.join(MODULES).join("original").exists(), existing);
                    assert!(!journal.stage.exists());
                    db.require_idle(root)?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn intervening_edit_prevents_even_partial_recovery() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path();
        let db = Registry::open(root)?;
        let journal = Journal::prepare(root, fixture(root, true)?, FILES, &db)?;
        for change in &journal.changes {
            change.apply(&journal.stage, root)?;
        }
        fs::write(root.join(MANIFEST), "user")?;
        assert!(journal.rollback(root, &db).is_err());
        assert_eq!(fs::read_to_string(root.join(MANIFEST))?, "user");
        assert_eq!(fs::read_to_string(root.join(LOCK))?, "new");
        assert!(journal.stage.join(MODULES).join("original").exists());
        assert!(db.require_idle(root).is_err());
        Ok(())
    }
}
