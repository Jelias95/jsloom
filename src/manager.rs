mod runtime;

use crate::{
    node::Node,
    project::{Edit, Project},
};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

pub fn check(status: ExitStatus, action: &str) -> Result<()> {
    ensure!(status.success(), "{action} failed ({status})");
    Ok(())
}

pub fn default_spec(name: &str, modern_yarn: bool) -> &'static str {
    match name {
        "pnpm" => "pnpm@10",
        "bun" => "bun@1",
        "deno" => "deno@2",
        "yarn" if modern_yarn => "yarn@4",
        "yarn" => "yarn@1",
        _ => "npm",
    }
}

pub fn validate_binary(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !name.starts_with('-')
            && !name.contains(['/', '\\', ':'])
            && name != "."
            && name != "..",
        "expected a local binary name, e.g. `jsl exec tsc`"
    );
    Ok(())
}

pub(crate) fn executable(bin: &Path, program: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let exe = bin.join(format!("{program}.exe"));
        if exe.is_file() {
            return exe;
        }
        let script = bin.join(format!("{program}.cmd"));
        if script.is_file() {
            return script;
        }
    }
    bin.join(program)
}

pub fn command(home: &Path, node: &Node, bin: &Path, program: &str) -> Result<Command> {
    command_with_paths(home, Some(node), bin, program, std::iter::empty())
}

fn project_bins(project: &Project) -> impl Iterator<Item = PathBuf> + '_ {
    project
        .package
        .ancestors()
        .take_while(|dir| dir.starts_with(&project.root))
        .map(|dir| dir.join("node_modules/.bin"))
}

pub fn script_command(
    home: &Path,
    node: &Node,
    project: &Project,
    manager: Option<&Manager>,
    program: &Path,
) -> Result<Command> {
    command_with_paths(
        home,
        Some(node),
        manager.map_or(&node.bin, |pm| &pm.bin),
        program.to_str().context("binary path must be UTF-8")?,
        project_bins(project),
    )
}

pub fn local_path(project: &Project, name: &str) -> Option<PathBuf> {
    project_bins(project)
        .map(|bin| executable(&bin, name))
        .find(|file| file.is_file())
}

fn command_with_paths(
    home: &Path,
    node: Option<&Node>,
    bin: &Path,
    program: &str,
    paths: impl Iterator<Item = PathBuf>,
) -> Result<Command> {
    #[cfg(windows)]
    let mut cmd = if node.is_some_and(|n| bin == n.bin) && matches!(program, "npm" | "npx") {
        let mut cmd = Command::new(bin.join("node.exe"));
        cmd.arg(bin.join(format!("node_modules/npm/bin/{program}-cli.js")));
        cmd
    } else {
        Command::new(executable(bin, program))
    };
    #[cfg(unix)]
    let mut cmd = Command::new(bin.join(program));
    let path = env::var_os("PATH").unwrap_or_default();
    let path = env::join_paths(
        paths
            .chain([bin.to_owned()])
            .chain(node.filter(|n| n.bin != bin).map(|n| n.bin.clone()))
            .chain([home.join("bin")])
            .chain(env::split_paths(&path)),
    )?;
    cmd.env("PATH", path)
        .env("npm_config_cache", home.join("cache/npm"))
        .env("BUN_INSTALL_CACHE_DIR", home.join("cache/bun"))
        .env("npm_config_audit", "false")
        .env("npm_config_fund", "false");
    crate::download::configure(&mut cmd)?;
    Ok(cmd)
}

fn verify(path: &Path, integrity: &str) -> Result<()> {
    let (kind, expected) = integrity
        .split_once('.')
        .context("invalid packageManager checksum")?;
    let bytes = fs::read(path)?;
    let actual = match kind {
        "sha224" => format!("{:x}", Sha224::digest(&bytes)),
        "sha256" => format!("{:x}", Sha256::digest(&bytes)),
        "sha384" => format!("{:x}", Sha384::digest(&bytes)),
        "sha512" => format!("{:x}", Sha512::digest(&bytes)),
        _ => bail!("unsupported packageManager checksum {kind}"),
    };
    ensure!(actual == expected, "packageManager integrity mismatch");
    Ok(())
}

fn provision(
    home: &Path,
    node: &Node,
    name: &str,
    pin: &str,
    allow_install: bool,
) -> Result<PathBuf> {
    let (version, integrity) = pin
        .split_once('+')
        .map_or((pin, None), |(v, hash)| (v, Some(hash)));
    ensure!(
        !version.is_empty()
            && version.len() < 80
            && version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
            && version.starts_with(|c: char| c.is_ascii_digit()),
        "expected a numeric version, got {pin:?}"
    );
    let package = match name {
        "npm" | "pnpm" => name,
        "yarn" if version.split('.').next() == Some("1") => "yarn",
        "yarn" => "@yarnpkg/cli-dist",
        _ => bail!("unsupported tool: {name}"),
    };
    let managers = home.join("managers");
    let key = format!("{name}-{version}-{:x}", Sha256::digest(pin));
    let dir = managers.join(&key);
    let bin = dir.join("node_modules/.bin");
    if executable(&bin, name).is_file() {
        return Ok(bin);
    }
    ensure!(allow_install, "{name}@{pin} not installed; run jsl sync");
    fs::create_dir_all(&managers)?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(managers.join(format!(".{key}.lock")))?;
    lock.lock()?;
    if executable(&bin, name).is_file() {
        return Ok(bin);
    }
    let staging = tempfile::tempdir_in(&managers)?;
    let tmp = staging.path();
    let source = format!("{package}@{version}");
    eprintln!("jsl: provisioning {source}");
    let mut npm = command(home, node, &node.bin, "npm")?;
    if let Some(hash) = integrity {
        let pack = command(home, node, &node.bin, "npm")?
            .current_dir(tmp)
            .args(["pack", "--ignore-scripts", "--loglevel=error", &source])
            .output()?;
        ensure!(
            pack.status.success(),
            "npm pack {source}: {}",
            String::from_utf8_lossy(&pack.stderr)
        );
        let archive = tmp.join(std::str::from_utf8(&pack.stdout)?.trim());
        verify(&archive, hash)?;
        npm.arg("install").arg(&archive);
    } else {
        npm.arg("install").arg(&source);
    }
    let status = npm
        .current_dir(tmp)
        .arg("--prefix")
        .arg(tmp)
        .args([
            "--ignore-scripts",
            "--no-save",
            "--no-package-lock",
            "--no-audit",
            "--no-fund",
            "--loglevel=error",
        ])
        .stdout(std::process::Stdio::null())
        .status()?;
    check(status, &format!("installing {source}"))?;
    let bins = tmp.join("node_modules/.bin");
    ensure!(
        executable(&bins, name).is_file(),
        "{source} did not provide {name}"
    );
    let metadata: serde_json::Value = serde_json::from_slice(&fs::read(
        tmp.join("node_modules").join(package).join("package.json"),
    )?)?;
    fs::write(
        bins.join(".jsloom-version"),
        metadata["version"]
            .as_str()
            .context("missing manager version")?,
    )?;
    fs::rename(tmp, &dir)?;
    Ok(bin)
}

pub struct Manager {
    pub bin: PathBuf,
    pub name: String,
    pub id: String,
}

impl Manager {
    pub fn ensure(home: &Path, node: &Node, spec: &str) -> Result<Self> {
        Self::for_project(home, node, spec, true)
    }

    pub fn for_project(home: &Path, node: &Node, spec: &str, allow_install: bool) -> Result<Self> {
        if spec == "npm" || spec.starts_with("npm@") {
            #[derive(serde::Deserialize)]
            struct Bundled<'a> {
                version: &'a str,
            }
            let bytes = fs::read(node.bin.join(if cfg!(windows) {
                "node_modules/npm/package.json"
            } else {
                "../lib/node_modules/npm/package.json"
            }))?;
            let Bundled { version } = serde_json::from_slice(&bytes)?;
            if spec == "npm" || (!spec.contains('+') && spec.strip_prefix("npm@") == Some(version))
            {
                return Ok(Self {
                    bin: node.bin.clone(),
                    name: "npm".into(),
                    id: format!("npm@{version}"),
                });
            }
        }
        let (name, pin) = spec.split_once('@').context("expected manager@version")?;
        let bin = provision(home, node, name, pin, allow_install)?;
        // pnpm 12's npm wrapper is a shebang-less script until its lifecycle
        // hooks run. Bootstrap disables hooks; use the shipped executable.
        let native = || {
            let arch = if cfg!(target_arch = "x86_64") {
                "x64"
            } else {
                "arm64"
            };
            let suffix = if node.libc(home) == "musl" {
                "-musl"
            } else {
                ""
            };
            bin.join(format!(
                "../@pnpm/exe.{}-{arch}{suffix}",
                crate::platform::NPM_OS
            ))
        };
        let version = fs::read_to_string(bin.join(".jsloom-version"))?;
        let bin = if name == "pnpm" {
            let dir = native();
            if executable(&dir, "pnpm").is_file() {
                dir
            } else {
                bin
            }
        } else {
            bin
        };
        Ok(Self {
            bin,
            name: name.into(),
            id: format!("{name}@{version}"),
        })
    }

    pub fn cmd(&self, home: &Path, node: Option<&Node>, cwd: &Path) -> Result<Command> {
        let mut cmd = command_with_paths(home, node, &self.bin, &self.name, std::iter::empty())?;
        cmd.current_dir(cwd);
        if self.name == "pnpm" {
            cmd.env("pnpm_config_runtime", "false")
                .env("pnpm_config_pm_on_fail", "ignore")
                .env("pnpm_config_verify_deps_before_run", "false")
                .env("npm_config_manage_package_manager_versions", "false");
        }
        Ok(cmd)
    }

    pub fn edit(
        &self,
        home: &Path,
        node: Option<&Node>,
        project: &Project,
        edit: Edit<'_>,
    ) -> Result<()> {
        let npm = self.name == "npm";
        let (verb, packages, dev) = match edit {
            Edit::Add { packages, dev } => (if npm { "install" } else { "add" }, packages, dev),
            Edit::Remove(packages) => (if npm { "uninstall" } else { "remove" }, packages, false),
        };
        let mut cmd = self.cmd(home, node, &project.package)?;
        cmd.env("JSLOOM_INSTALL_ROOT", &project.root).arg(verb);
        ensure!(
            packages.iter().all(|name| !name.starts_with('-')),
            "expected dependency names, not manager options"
        );
        ensure!(
            !(dev && project.is_deno() && !project.package.join("package.json").is_file()),
            "Deno requires package.json for devDependencies; omit -D"
        );
        if dev {
            cmd.arg("-D");
        }
        check(cmd.args(packages).status()?, "dependency edit")
    }

    pub fn install_deno(&self, home: &Path, project: &Project, offline: bool) -> Result<()> {
        let mut cmd = self.cmd(home, None, &project.root)?;
        cmd.env("JSLOOM_INSTALL_ROOT", &project.root).arg("install");
        if project.locked() {
            // Deno 2.0 only documents --frozen; newer releases retain it as an alias.
            cmd.arg("--frozen");
        }
        if offline {
            cmd.arg("--cached-only");
        }
        check(cmd.status()?, "Deno install")
    }

    pub fn install(
        &self,
        home: &Path,
        node: Option<&Node>,
        project: &Project,
        rebuild: bool,
    ) -> Result<()> {
        let mut cmd = self.cmd(home, node, &project.root)?;
        cmd.env("JSLOOM_INSTALL_ROOT", &project.root);
        let locked = project.locked();
        let existing = project.root.join("node_modules").try_exists()?;
        eprintln!("jsl: syncing {} with {}", project.root.display(), self.id);
        match self.name.as_str() {
            "npm" if locked && !existing => {
                cmd.arg("ci");
            }
            "npm" => {
                cmd.arg("install");
            }
            "yarn" if !self.id.starts_with("yarn@1.") => {
                cmd.arg("install");
                if locked {
                    cmd.arg("--immutable");
                }
            }
            _ => {
                cmd.arg("install");
                if locked {
                    cmd.arg("--frozen-lockfile");
                }
                if rebuild {
                    cmd.arg("--force");
                }
            }
        }
        check(cmd.status()?, "dependency sync")?;
        if existing && rebuild && (self.name == "npm" || self.id.starts_with("yarn@4.")) {
            check(
                self.cmd(home, node, &project.root)?
                    .env("JSLOOM_INSTALL_ROOT", &project.root)
                    .arg("rebuild")
                    .status()?,
                "native dependency rebuild",
            )?;
        }
        Ok(())
    }

    pub fn local(
        manager: Option<&Self>,
        home: &Path,
        node: Option<&Node>,
        project: &Project,
        name: &str,
        args: &[OsString],
    ) -> Result<Command> {
        if let Some(pm) = manager
            && pm.name == "yarn"
            && project.root.join(".pnp.cjs").is_file()
        {
            let mut cmd = pm.cmd(home, node, &project.package)?;
            cmd.args(["run", "--binaries-only", name]).args(args);
            return Ok(cmd);
        }
        let target = local_path(project, name)
            .with_context(|| format!("no installed binary {name:?} in this project"))?;
        let bin = manager
            .map(|pm| &pm.bin)
            .or_else(|| node.map(|n| &n.bin))
            .context("missing runtime")?;
        let mut cmd = command_with_paths(
            home,
            node,
            bin,
            target.to_str().context("binary path must be UTF-8")?,
            project_bins(project),
        )?;
        cmd.current_dir(&project.package).args(args);
        Ok(cmd)
    }

    pub fn run(
        &self,
        home: &Path,
        node: Option<&Node>,
        package: &Path,
        script: &str,
        args: &[OsString],
    ) -> Result<Command> {
        let mut cmd = self.cmd(home, node, package)?;
        let action = if self.name == "deno" { "task" } else { "run" };
        cmd.args([action, script]);
        if self.name == "npm" && !args.is_empty() {
            cmd.arg("--");
        }
        cmd.args(args);
        Ok(cmd)
    }
}
