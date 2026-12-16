use super::{LOCK, MANIFEST};
use crate::registry::Registry;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

const MODULES: &str = "node_modules";
const STAGE_PREFIX: &str = ".jsloom-stage-";
#[cfg(windows)]
const BACKUP_SUFFIX: &str = ".jsloom-backup";

pub(super) fn unmanaged(root: &Path, db: &Registry) -> Result<bool> {
    let modules = root.join(MODULES);
    let meta = match fs::symlink_metadata(&modules) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    // A junction, symlink or any other reparse point is never ours to replace.
    if meta.file_type().is_symlink() || !crate::platform::directory(&meta) {
        return Ok(true);
    }
    Ok(db.stamp(root)?.is_none())
}

pub(super) fn require_owned(root: &Path, db: &Registry) -> Result<()> {
    ensure!(
        !unmanaged(root, db)?,
        "unmanaged or replaced node_modules: move it aside before installing"
    );
    Ok(())
}

pub(super) fn stage(root: &Path, db: &Registry) -> Result<TempDir> {
    require_owned(root, db)?;
    let temp = tempfile::Builder::new()
        .prefix(STAGE_PREFIX)
        .tempdir_in(root)?;
    fs::create_dir(temp.path().join(MODULES))?;
    Ok(temp)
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
        ensure!(
            crate::platform::directory(&meta),
            "expected directory: {}",
            path.display()
        );
        None
    } else {
        ensure!(meta.is_file(), "expected regular file: {}", path.display());
        let mut hash = Sha256::new();
        io::copy(&mut fs::File::open(path)?, &mut hash)?;
        Some(hash.finalize().into())
    };
    let (device, inode) =
        crate::registry::identity(path, &meta).context("identifying publication entry")?;
    Ok(Some(Identity {
        device,
        inode,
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
    #[cfg(unix)]
    fn apply(&self, from: &Path, to: &Path) -> Result<()> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let flags = if self.old.is_some() {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        renameat_with(CWD, from.join(&self.name), CWD, to.join(&self.name), flags)
            .with_context(|| format!("moving {} into {}", self.name, to.display()))
    }

    /// Windows has no atomic exchange. An existing entry is first renamed
    /// aside into the staging directory, then the staged entry takes its
    /// place. Both steps are idempotent through the journal: a crash between
    /// them leaves the backup and the staged entry, which rollback restores.
    #[cfg(windows)]
    fn apply(&self, from: &Path, to: &Path) -> Result<()> {
        let source = from.join(&self.name);
        let destination = to.join(&self.name);
        match &self.old {
            None => {
                ensure!(
                    !destination.try_exists()?,
                    "{} appeared during install",
                    destination.display()
                );
                fs::rename(&source, &destination)
                    .with_context(|| format!("moving {} into {}", self.name, to.display()))
            }
            Some(_) => {
                let backup = backup_path(from, &self.name);
                ensure!(
                    !backup.try_exists()?,
                    "stale backup for {}; inspect {}",
                    self.name,
                    from.display()
                );
                // First move: the live entry leaves its name.
                fs::rename(&destination, &backup)
                    .with_context(|| format!("backing up {} in {}", self.name, from.display()))?;
                // Second move: the staged entry takes the name. If this is
                // interrupted, rollback sees a missing live entry and the
                // backup, and puts the backup back.
                fs::rename(&source, &destination)
                    .with_context(|| format!("moving {} into {}", self.name, to.display()))
            }
        }
    }

    #[cfg(unix)]
    fn progress(&self, root: &Path, stage: &Path) -> Result<Progress> {
        let live = identity(&root.join(&self.name), self.name == MODULES)?;
        let staged = identity(&stage.join(&self.name), self.name == MODULES)?;
        if live == self.old && staged.as_ref() == Some(&self.new) {
            return Ok(Progress::Untouched);
        }
        if live.as_ref() == Some(&self.new) && staged == self.old {
            return Ok(Progress::Applied);
        }
        Ok(Progress::Intervening)
    }

    #[cfg(windows)]
    fn progress(&self, root: &Path, stage: &Path) -> Result<Progress> {
        let live = identity(&root.join(&self.name), self.name == MODULES)?;
        let staged = identity(&stage.join(&self.name), self.name == MODULES)?;
        let backup = identity(&backup_path(stage, &self.name), self.name == MODULES)?;
        if live == self.old && staged.as_ref() == Some(&self.new) && backup.is_none() {
            return Ok(Progress::Untouched);
        }
        if live.as_ref() == Some(&self.new) && staged.is_none() && backup == self.old {
            return Ok(Progress::Applied);
        }
        if live.is_none() && staged.as_ref() == Some(&self.new) && backup == self.old {
            return Ok(Progress::Partial);
        }
        Ok(Progress::Intervening)
    }

    #[cfg(unix)]
    fn revert(&self, root: &Path, stage: &Path) -> Result<()> {
        self.apply(root, stage)
    }

    /// Undo an applied or half-applied Windows change. Moving the new entry
    /// back into the stage first keeps every intermediate state recognisable:
    /// after the first rename only the backup is left, which the next attempt
    /// restores.
    #[cfg(windows)]
    fn revert(&self, root: &Path, stage: &Path) -> Result<()> {
        let live = root.join(&self.name);
        let staged = stage.join(&self.name);
        let backup = backup_path(stage, &self.name);
        if self.old.is_none() {
            // Only the second move happened; send the new entry back.
            return fs::rename(&live, &staged)
                .with_context(|| format!("restoring staged {}", self.name));
        }
        if live.symlink_metadata().is_ok() {
            // Both moves happened: park the new entry back in the stage.
            ensure!(
                staged.symlink_metadata().is_err(),
                "staged {} is present beside the live copy; inspect {}",
                self.name,
                stage.display()
            );
            fs::rename(&live, &staged)
                .with_context(|| format!("restoring staged {}", self.name))?;
        }
        ensure!(
            staged.symlink_metadata().is_ok() && backup.symlink_metadata().is_ok(),
            "missing backup for {}; inspect {}",
            self.name,
            stage.display()
        );
        fs::rename(&backup, &live).with_context(|| format!("restoring {}", live.display()))
    }
}

#[cfg(windows)]
fn backup_path(stage: &Path, name: &str) -> PathBuf {
    stage.join(format!(".{name}{BACKUP_SUFFIX}"))
}

#[derive(PartialEq)]
enum Progress {
    Untouched,
    Applied,
    #[cfg(windows)]
    Partial,
    Intervening,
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
        let journal = Self::begin(root, &temp, files, db)?;
        let _ = temp.keep();
        Ok(journal)
    }

    fn begin(root: &Path, temp: &TempDir, files: &[&str], db: &Registry) -> Result<Self> {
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
        Ok(journal)
    }

    /// Classify every change and validate the whole sequence before touching
    /// anything, so a rollback either restores a consistent prior install or
    /// refuses without a partial mutation.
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
        let mut progress = Vec::with_capacity(self.changes.len());
        for change in &self.changes {
            let name = change.name.as_str();
            ensure!(
                matches!(name, MANIFEST | LOCK | MODULES),
                "invalid publication entry"
            );
            let state = change.progress(root, &self.stage)?;
            ensure!(
                state != Progress::Intervening,
                "{name} changed during interrupted install; inspect {} before retrying",
                self.stage.display()
            );
            progress.push(state);
        }
        // Applied changes form a prefix; at most one half-applied change may
        // follow it, and everything after that must be untouched.
        let mut applied = 0;
        while progress.get(applied) == Some(&Progress::Applied) {
            applied += 1;
        }
        #[cfg(windows)]
        let partial = progress.get(applied) == Some(&Progress::Partial);
        #[cfg(unix)]
        let partial = false;
        let rest = applied + usize::from(partial);
        ensure!(
            progress[rest..].iter().all(|p| *p == Progress::Untouched),
            "publication changes out of order; inspect {}",
            self.stage.display()
        );
        for change in self.changes[..applied].iter().rev() {
            change.revert(root, &self.stage)?;
        }
        if partial {
            self.changes[applied].revert(root, &self.stage)?;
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
    commit(root, db, journal, before_commit, record)
}

pub(super) fn prepare_modules(
    root: &Path,
    db: &Registry,
    fill: impl FnOnce(&Path) -> Result<()> + Send,
    check: impl FnOnce() -> Result<()>,
    record: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let temp = stage(root, db)?;
    // The journal identifies directories by file ID, independent of their contents.
    // Overlap its durable write with staging, never with a live rename.
    let (journal, built) = std::thread::scope(|scope| -> Result<_> {
        let worker = scope.spawn(|| fill(temp.path()));
        let journal = Journal::begin(root, &temp, &[MODULES], db)?;
        Ok((journal, worker.join()))
    })?;
    let _ = temp.keep();
    let result = built.expect("staging worker panicked").and_then(|()| {
        check()?;
        require_owned(root, db)?;
        ensure!(
            journal.changes[0].progress(root, &journal.stage)? == Progress::Untouched,
            "node_modules changed during preparation; retry"
        );
        Ok(())
    });
    if let Err(error) = result {
        db.finish_publication(root, || Ok(()))?;
        journal.cleanup();
        return Err(error);
    }
    commit(root, db, journal, || Ok(()), record)
}

fn commit(
    root: &Path,
    db: &Registry,
    journal: Journal,
    before_commit: impl FnOnce() -> Result<()>,
    record: impl FnOnce() -> Result<()>,
) -> Result<()> {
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
                        change.revert(root, &journal.stage)?;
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

    /// A Windows install can be killed between its two renames. Every such
    /// interruption point must be recoverable from the journal.
    #[cfg(windows)]
    #[test]
    fn recovers_windows_two_move_interruptions() -> Result<()> {
        for existing in [false, true] {
            for count in 0..=FILES.len() {
                for (interrupted, reversed) in [(false, 0), (true, 0), (false, 1)] {
                    let home = tempfile::tempdir()?;
                    let root = home.path();
                    let db = Registry::open(root)?;
                    let journal = Journal::prepare(root, fixture(root, existing)?, FILES, &db)?;
                    for change in &journal.changes[..count] {
                        change.apply(&journal.stage, root)?;
                    }
                    if interrupted && count < FILES.len() {
                        // Stop after the first of the two moves.
                        let change = &journal.changes[count];
                        if change.old.is_some() {
                            let live = root.join(&change.name);
                            fs::rename(&live, backup_path(&journal.stage, &change.name))?;
                            assert!(live.symlink_metadata().is_err());
                        }
                    }
                    for change in journal.changes[..count].iter().rev().take(reversed) {
                        change.revert(root, &journal.stage)?;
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
    fn interrupted_staging_never_claims_a_competing_install() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path();
        let db = Registry::open(root)?;
        let live = root.join(MODULES);
        let result = prepare_modules(
            root,
            &db,
            |stage| {
                fs::write(stage.join(MODULES).join("staged"), "ours")?;
                fs::create_dir(&live)?;
                fs::write(live.join("external"), "theirs")?;
                Ok(())
            },
            || Ok(()),
            || panic!("must not record a replaced installation"),
        );
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(live.join("external"))?, "theirs");
        assert!(!live.join("staged").exists());
        db.require_idle(root)?;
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
        #[cfg(unix)]
        let saved = journal.stage.join(MODULES);
        #[cfg(windows)]
        let saved = backup_path(&journal.stage, MODULES);
        assert!(saved.join("original").exists());
        assert!(db.require_idle(root).is_err());
        Ok(())
    }
}
