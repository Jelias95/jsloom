use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    env,
    fs::{self, File},
    path::Path,
    process::{Command, ExitCode},
};

fn open(path: &Path) -> Result<File> {
    Ok(File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

pub fn lease(home: &Path, collecting: bool) -> Result<File> {
    let file = open(&home.join("usage.lock"))?;
    if collecting {
        file.try_lock()
            .context("a jsl command is active; cannot collect")?;
    } else {
        file.try_lock_shared()
            .context("JSLoom cleanup is running")?;
    }
    Ok(file)
}

// A short preparation gate avoids duplicate installs on simultaneous cold
// starts. Keep it through exclusive -> shared conversion (flock isn't atomic).
// The shared lease survives exec, so long-running scripts can coexist, but
// neither sleep nor a dependency edit can race them.
pub struct ProjectGuard {
    gate: File,
    active: File,
    exclusive: Cell<bool>,
}

impl ProjectGuard {
    pub fn acquire(home: &Path, root: &Path, wait: bool) -> Result<Self> {
        let dir = home.join("locks");
        fs::create_dir_all(&dir)?;
        let key = dir.join(root_key(root));
        let gate = open(&key.with_extension("prepare"))?;
        if wait && env::var_os("JSLOOM_INSTALL_ROOT").is_none() {
            gate.lock()?;
        } else {
            gate.try_lock()
                .with_context(|| format!("project busy: {}", root.display()))?;
        }
        let active = open(&key)?;
        Ok(Self {
            gate,
            active,
            exclusive: Cell::new(false),
        })
    }

    pub fn exclusive(&self, root: &Path) -> Result<()> {
        if self.exclusive.get() {
            return Ok(());
        }
        self.active.try_lock().with_context(|| {
            format!(
                "project busy: {}; wait for active scripts or use another worktree",
                root.display()
            )
        })?;
        self.exclusive.set(true);
        Ok(())
    }

    pub fn running(self) -> Result<File> {
        #[cfg(windows)]
        if self.exclusive.get() {
            self.active.unlock()?;
        }
        self.active
            .try_lock_shared()
            .context("installation changed during preparation")?;
        drop(self.gate);
        Ok(self.active)
    }
}

/// Identity of a checkout for project locks. Windows paths are
/// case-insensitive, so fold them before hashing.
fn root_key(root: &Path) -> String {
    #[cfg(windows)]
    let bytes = root
        .as_os_str()
        .to_string_lossy()
        .to_lowercase()
        .into_bytes();
    #[cfg(unix)]
    let bytes = root.as_os_str().as_encoded_bytes();
    format!("{:x}", Sha256::digest(bytes))
}

pub fn exclusive(home: &Path, root: &Path) -> Result<ProjectGuard> {
    let guard = ProjectGuard::acquire(home, root, false)?;
    guard.exclusive(root)?;
    Ok(guard)
}

pub fn handoff(mut command: Command, leases: &[&File]) -> Result<ExitCode> {
    ensure!(!leases.is_empty(), "missing execution lease");
    handoff_inner(&mut command, leases)
}

/// Unix replaces this process, so the leases have to survive `exec`.
#[cfg(unix)]
fn handoff_inner(command: &mut Command, leases: &[&File]) -> Result<ExitCode> {
    use rustix::io::{FdFlags, fcntl_setfd};
    use std::os::unix::process::CommandExt;
    for file in leases {
        fcntl_setfd(file, FdFlags::empty())?;
    }
    Err(command.exec()).with_context(|| format!("launching {:?}", command.get_program()))
}

#[cfg(windows)]
fn handoff_inner(command: &mut Command, _leases: &[&File]) -> Result<ExitCode> {
    let status = command
        .status()
        .with_context(|| format!("launching {:?}", command.get_program()))?;
    Ok(crate::exit(status))
}
