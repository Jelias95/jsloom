use crate::{backend, cli::Action, discovery, project::Project};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::Read,
    path::{Component, Path},
    process::{Command, ExitCode, Stdio},
};

fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

fn unpack(mut input: impl Read, dest: &Path) -> Result<()> {
    for entry in tar::Archive::new(&mut input).entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let path = entry.path()?;
        ensure!(
            kind.is_dir() || kind.is_file(),
            "unsupported Git archive entry: {}",
            path.display()
        );
        ensure!(
            path.components().all(|c| matches!(c, Component::Normal(n)
                if !forbidden(n))),
            "unexpected Git path: {}",
            path.display()
        );
        ensure!(entry.unpack_in(dest)?, "archive path outside snapshot");
    }
    std::io::copy(&mut input, &mut std::io::sink())?;
    Ok(())
}

/// A snapshot never contains dependency trees or nested Git metadata.
/// Windows filesystems are case-insensitive, so match loosely.
fn forbidden(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name.eq_ignore_ascii_case("node_modules") || name.eq_ignore_ascii_case(".git")
}

fn snapshot(root: &Path, revision: &str, dest: &Path) -> Result<String> {
    let id = git(root)
        .args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ])
        .output()?;
    ensure!(id.status.success(), "invalid Git revision: {revision:?}");
    let id = std::str::from_utf8(&id.stdout)?.trim();
    ensure!(
        matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid Git object ID"
    );
    let mut child = git(root)
        .args(["archive", "--format=tar", id])
        .stdout(Stdio::piped())
        .spawn()?;
    let result = unpack(child.stdout.take().unwrap(), dest);
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "git archive failed: {status}");
    Ok(id.into())
}

pub fn run(
    home: &Path,
    cwd: &Path,
    preferred: Option<&str>,
    revision: &str,
    action: &Action,
    usage: &File,
) -> Result<ExitCode> {
    let checkout = discovery::checkout(cwd).context("isolate requires a Git checkout")?;
    let sessions = home.join("sessions");
    fs::create_dir_all(&sessions)?;
    ensure!(
        sessions.symlink_metadata()?.is_dir(),
        "invalid sessions directory"
    );
    let session = tempfile::Builder::new()
        .prefix("job-")
        .tempdir_in(sessions)?;
    File::create_new(session.path().join(".jsloom-session"))?;
    let root = session.path().join("src");
    fs::create_dir(&root)?;
    let id = snapshot(&checkout.root, revision, &root)?;
    File::create_new(session.path().join(".git"))?;
    let start = root.join(cwd.strip_prefix(&checkout.root)?);
    ensure!(start.is_dir(), "working directory missing in {id}");
    let project = Project::find(&start, preferred)?;
    let mut cmd = backend::isolated(home, &project, action)?;
    eprintln!("jsl: isolated {id}");
    cmd.env("JSLOOM_COMMIT", id)
        .env("PWD", &project.package)
        .env("INIT_CWD", &project.package)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    let status = run_child(usage, &mut cmd)?;
    session.close()?;
    Ok(status)
}

/// The usage lease must survive into the isolated command. Unix leans on
/// close-on-exec bits; Windows keeps the handle open while it waits.
#[cfg(unix)]
fn run_child(usage: &File, cmd: &mut Command) -> Result<ExitCode> {
    use rustix::io::{FdFlags, fcntl_setfd};
    fcntl_setfd(usage, FdFlags::empty())?;
    let status = cmd.status()?;
    Ok(crate::exit(status))
}

#[cfg(windows)]
fn run_child(_usage: &File, cmd: &mut Command) -> Result<ExitCode> {
    let status = cmd.status()?;
    Ok(crate::exit(status))
}

pub fn collect(home: &Path, apply: bool) -> Result<()> {
    let sessions = home.join("sessions");
    if !sessions.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    for entry in fs::read_dir(sessions)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || !entry.file_name().as_encoded_bytes().starts_with(b"job-")
        {
            continue;
        }
        let path = entry.path();
        if !path
            .join(".jsloom-session")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == 0)
        {
            continue;
        }
        if apply {
            fs::remove_dir_all(&path)?;
            println!("removed snapshot: {}", path.display());
        } else {
            println!("snapshot (if idle): {}", path.display());
        }
    }
    Ok(())
}
