use super::{Manager, executable};
use crate::{node, platform};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use flate2::read::GzDecoder;
use node_semver::{Range, Version};
use serde::Deserialize;
use sha2::{Digest, Sha256, Sha512};
use std::{
    collections::HashMap,
    env,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
};

struct Request<'a> {
    name: &'a str,
    version: &'a str,
    checksum: Option<&'a str>,
    range: Range,
}

impl<'a> Request<'a> {
    fn parse(spec: &'a str) -> Result<Self> {
        let (name, pin) = spec.split_once('@').context("expected runtime@version")?;
        ensure!(matches!(name, "bun" | "deno"), "unsupported runtime {name}");
        let (version, checksum) = pin
            .split_once('+')
            .map_or((pin, None), |(v, hash)| (v, Some(hash)));
        ensure!(
            version.len() < 80
                && (1..=3).contains(&version.split('.').count())
                && version.split('.').all(|part| {
                    !part.is_empty()
                        && (part == "0" || !part.starts_with('0'))
                        && part.bytes().all(|b| b.is_ascii_digit())
                }),
            "expected a numeric {name} version, got {version:?}"
        );
        Ok(Self {
            name,
            version,
            checksum,
            range: Range::parse(version)?,
        })
    }

    fn key(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(self.version);
        if let Some(hash) = self.checksum {
            digest.update(b"+");
            digest.update(hash);
        }
        format!("{}-{}-{:x}", self.name, self.version, digest.finalize())
    }

    fn manager(&self, bin: PathBuf, version: &str) -> Manager {
        Manager {
            name: self.name.into(),
            id: format!("{}@{version}", self.name),
            bin,
        }
    }

    fn installed(&self, home: &Path) -> Option<Manager> {
        let root = home.join("runtimes");
        let expected = self.key();
        let prefix = format!("{}-", self.name);
        let mut best = None;
        for entry in fs::read_dir(root).ok()?.flatten() {
            let file = entry.file_name();
            let Some(file) = file.to_str() else { continue };
            if !file.starts_with(&prefix) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some((label, hash)) = file[prefix.len()..].rsplit_once('-') else {
                continue;
            };
            // A checksum pin may only reuse the installation verified for that exact pin.
            if file != expected
                && (self.checksum.is_some() || hash != format!("{:x}", Sha256::digest(label)))
            {
                continue;
            }
            let bin = entry.path().join("node_modules/.bin");
            let Ok(raw) = fs::read_to_string(bin.join(".jsloom-version")) else {
                continue;
            };
            let Ok(version) = Version::parse(raw.trim()) else {
                continue;
            };
            if self.range.satisfies(&version)
                && (label == self.version
                    || Range::parse(label).is_ok_and(|range| range.satisfies(&version)))
                && best.as_ref().is_none_or(|(v, _)| version > *v)
                && executable(&bin, self.name).is_file()
            {
                best = Some((version, bin));
            }
        }
        best.map(|(version, bin)| self.manager(bin, &version.to_string()))
    }

    fn external(&self, home: &Path, probe: bool) -> Option<Manager> {
        if self.checksum.is_some() || node::managed_only() {
            return None;
        }
        let (key, dir) = if self.name == "bun" {
            ("BUN_INSTALL", ".bun")
        } else {
            ("DENO_INSTALL", ".deno")
        };
        let user = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let select = |bin: PathBuf| {
            let path = executable(&bin, self.name);
            if !bin.is_absolute()
                || !path.is_file()
                || platform::canonicalize(&path).ok()? == env::current_exe().ok()?
            {
                return None;
            }
            let version = version_of(home, self.name, &path, probe)?;
            self.range
                .satisfies(&Version::parse(&version).ok()?)
                .then(|| self.manager(bin, &version))
        };
        if let Some(root) = env::var_os(key) {
            return select(Path::new(&root).join("bin"));
        }
        let local =
            env::var_os(user).and_then(|root| select(Path::new(&root).join(dir).join("bin")));
        if local.is_some() || self.name != "deno" || !platform::musl_host() {
            return local;
        }
        // Never probe PATH: it may include executables from the checkout.
        ["/usr/local/bin", "/usr/bin", "/bin"]
            .into_iter()
            .find_map(|dir| select(PathBuf::from(dir)))
    }

    fn provision(&self, home: &Path) -> Result<Manager> {
        let package = package(self.name)?;
        let root = home.join("runtimes");
        fs::create_dir_all(&root)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(format!(".{}.lock", self.name)))?;
        lock.lock()?;
        if let Some(pm) = self.installed(home) {
            return Ok(pm);
        }
        let dest = root.join(self.key());
        ensure!(
            !dest.try_exists()? && !dest.is_symlink(),
            "incomplete runtime; inspect {}",
            dest.display()
        );
        let stage = tempfile::tempdir_in(&root)?;
        let release = self.release(&package, stage.path())?;
        eprintln!("jsl: installing {}@{}", self.name, release.version);
        let archive = stage.path().join("runtime.tgz");
        download(&release.dist.tarball, &archive)?;
        release.verify(&archive)?;
        if let Some(hash) = self.checksum {
            super::verify(&archive, hash)?;
        }
        let installed = stage.path().join("installed");
        let bin = installed.join("node_modules/.bin");
        fs::create_dir_all(&bin)?;
        unpack(&archive, &bin, self.name)?;
        fs::write(bin.join(".jsloom-version"), &release.version)?;
        fs::rename(installed, &dest)?;
        Ok(self.manager(dest.join("node_modules/.bin"), &release.version))
    }

    fn release(&self, package: &str, stage: &Path) -> Result<Release> {
        let path = stage.join("metadata.json");
        let base = format!("https://registry.npmjs.org/{package}");
        let release: Release = if Version::parse(self.version).is_ok() {
            download(&format!("{base}/{}", self.version), &path)?;
            serde_json::from_slice(&fs::read(path)?)?
        } else {
            #[derive(Deserialize)]
            struct Metadata<'a> {
                #[serde(borrow)]
                versions: HashMap<&'a str, &'a serde_json::value::RawValue>,
            }
            download(&base, &path)?;
            let bytes = fs::read(path)?;
            let metadata: Metadata<'_> = serde_json::from_slice(&bytes)?;
            let (_, record) = metadata
                .versions
                .into_iter()
                .filter_map(|(key, value)| {
                    let v = Version::parse(key).ok()?;
                    (!v.is_prerelease() && self.range.satisfies(&v)).then_some((v, value))
                })
                .max_by(|a, b| a.0.cmp(&b.0))
                .context("no matching runtime release")?;
            serde_json::from_str(record.get())?
        };
        ensure!(
            self.range.satisfies(&Version::parse(&release.version)?)
                && release.dist.tarball.starts_with(&format!("{base}/-/")),
            "unexpected runtime release"
        );
        Ok(release)
    }
}

impl Manager {
    pub fn local_runtime(home: &Path, spec: &str) -> Option<Self> {
        let request = Request::parse(spec).ok()?;
        request
            .installed(home)
            .or_else(|| request.external(home, false))
    }

    pub fn runtime(home: &Path, spec: &str, allow_install: bool) -> Result<Self> {
        let request = Request::parse(spec)?;
        if let Some(pm) = request.installed(home) {
            crate::used_runtime(pm.bin.ancestors().nth(2).context("missing runtime root")?);
            return Ok(pm);
        }
        if let Some(pm) = request.external(home, true) {
            return Ok(pm);
        }
        ensure!(allow_install, "{spec} not installed; run jsl sync");
        request.provision(home)
    }

    pub fn managed_runtime(home: &Path, spec: &str) -> Result<Self> {
        Request::parse(spec)?.provision(home)
    }
}

fn version_of(home: &Path, name: &str, path: &Path, probe: bool) -> Option<String> {
    let meta = path.metadata().ok()?;
    #[cfg(windows)]
    let key = {
        use std::os::windows::fs::MetadataExt;
        let (volume, id) = crate::registry::identity(path, &meta)?;
        format!("{volume}:{id}:{}:{}", meta.last_write_time(), meta.len())
    };
    #[cfg(unix)]
    let key = {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec()
        )
    };
    let cache = home.join(format!("{name}-version"));
    if let Ok(saved) = fs::read_to_string(&cache)
        && let Some((id, version)) = saved.split_once(' ')
        && id == key
    {
        return Some(version.into());
    }
    if !probe {
        return None;
    }
    let output = Command::new(path)
        .current_dir(home)
        .arg("--version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    let version = text
        .strip_prefix("deno ")
        .unwrap_or(text)
        .split_whitespace()
        .next()?;
    Version::parse(version).ok()?;
    if let Ok(mut temp) = tempfile::NamedTempFile::new_in(home)
        && write!(temp, "{key} {version}").is_ok()
    {
        let _ = temp.persist(cache);
    }
    Some(version.into())
}

fn package(name: &str) -> Result<String> {
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        arch => bail!("unsupported architecture: {arch}"),
    };
    let os = platform::NPM_OS;
    if name == "bun" {
        let os = if cfg!(windows) { "windows" } else { os };
        let cpu = if arch == "arm64" { "aarch64" } else { arch };
        let suffix = if platform::musl_host() { "-musl" } else { "" };
        Ok(format!("@oven/bun-{os}-{cpu}{suffix}"))
    } else {
        ensure!(
            !platform::musl_host(),
            "managed Deno downloads require glibc; install a matching system Deno (on Alpine: apk add deno) and use jsl sync without JSLOOM_MANAGED_ONLY"
        );
        let suffix = if cfg!(target_os = "linux") {
            "-glibc"
        } else {
            ""
        };
        Ok(format!("@deno/{os}-{arch}{suffix}"))
    }
}

fn download(url: &str, path: &Path) -> Result<()> {
    let status = Command::new("curl")
        .args([
            "-q",
            "--proto",
            "=https",
            "-fsSL",
            "-H",
            "Accept: application/vnd.npm.install-v1+json",
            "-o",
        ])
        .arg(path)
        .arg(url)
        .status()
        .context("running curl")?;
    super::check(status, "runtime download")
}

#[derive(Deserialize)]
struct Release {
    version: String,
    dist: Distribution,
}

#[derive(Deserialize)]
struct Distribution {
    tarball: String,
    integrity: String,
}

impl Release {
    fn verify(&self, archive: &Path) -> Result<()> {
        let mut digest = Sha512::new();
        io::copy(&mut File::open(archive)?, &mut digest)?;
        let hash = base64::engine::general_purpose::STANDARD.encode(digest.finalize());
        ensure!(
            self.dist.integrity.strip_prefix("sha512-") == Some(&hash),
            "runtime archive checksum mismatch"
        );
        Ok(())
    }
}

fn unpack(archive: &Path, bin: &Path, name: &str) -> Result<()> {
    let mut tar = tar::Archive::new(GzDecoder::new(File::open(archive)?));
    let path = if name == "bun" {
        "package/bin/bun"
    } else {
        "package/deno"
    };
    let source = Path::new(path).with_extension(env::consts::EXE_EXTENSION);
    let dest = bin.join(name).with_extension(env::consts::EXE_EXTENSION);
    for entry in tar.entries()? {
        let mut entry = entry?;
        if entry.path()? == source {
            ensure!(
                entry.header().entry_type().is_file(),
                "invalid {name} executable"
            );
            let mut file = File::create_new(&dest)?;
            io::copy(&mut entry, &mut file)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
            return Ok(());
        }
    }
    bail!("missing {name} executable in runtime archive")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broad_request_rejects_mislabeled_cached_versions() -> Result<()> {
        let home = tempfile::tempdir()?;
        let request = Request::parse("deno@2")?;
        let bin = home
            .path()
            .join("runtimes")
            .join(Request::parse("deno@2.9.9")?.key())
            .join("node_modules/.bin");
        fs::create_dir_all(&bin)?;
        fs::write(
            bin.join("deno").with_extension(env::consts::EXE_EXTENSION),
            b"",
        )?;
        fs::write(bin.join(".jsloom-version"), "2.9.8")?;
        assert!(request.installed(home.path()).is_none());
        fs::write(bin.join(".jsloom-version"), "2.9.9")?;
        assert_eq!(request.installed(home.path()).unwrap().id, "deno@2.9.9");
        Ok(())
    }

    #[test]
    fn verified_runtime_cannot_be_substituted_for_different_integrity() -> Result<()> {
        let home = tempfile::tempdir()?;
        let request = Request::parse("bun@1.4.5+sha512.a")?;
        let bin = home
            .path()
            .join("runtimes")
            .join(request.key())
            .join("node_modules/.bin");
        fs::create_dir_all(&bin)?;
        fs::write(bin.join(".jsloom-version"), "1.4.5")?;
        fs::write(
            bin.join("bun").with_extension(env::consts::EXE_EXTENSION),
            b"",
        )?;
        assert!(request.installed(home.path()).is_some());
        assert!(
            Request::parse("bun@1.4.5+sha512.b")?
                .installed(home.path())
                .is_none()
        );
        fs::write(bin.join(".jsloom-version"), "1.4.6")?;
        assert!(request.installed(home.path()).is_none());
        Ok(())
    }

    #[test]
    fn rejects_corrupt_runtime_archives_before_unpacking() -> Result<()> {
        let temp = tempfile::NamedTempFile::new()?;
        let integrity = base64::engine::general_purpose::STANDARD.encode(Sha512::digest([]));
        let release = Release {
            version: "2.9.9".into(),
            dist: Distribution {
                tarball: String::new(),
                integrity: format!("sha512-{integrity}"),
            },
        };
        release.verify(temp.path())?;
        fs::write(temp.path(), b"corrupted")?;
        assert!(release.verify(temp.path()).is_err());
        Ok(())
    }
}
