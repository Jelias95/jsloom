mod expanded;
use super::{Packages, fetch, graph, hooks::Plan, local};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use serde_json::Value;
use sha2::{Digest, Sha256, Sha512};
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Seek},
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

pub fn url(name: &str, version: &str) -> String {
    let leaf = name.rsplit('/').next().unwrap();
    format!("https://registry.npmjs.org/{name}/-/{leaf}-{version}.tgz")
}

pub struct Artifact<'a> {
    url: &'a str,
    algorithm: &'a str,
    digest: Vec<u8>,
}

pub fn source<'a>(name: &str, record: &'a Value) -> Result<Artifact<'a>> {
    let version = graph::version(record)?;
    ensure!(
        node_semver::Version::parse(version)?.to_string() == version,
        "invalid package version"
    );
    let resolved = record["resolved"].as_str().context("missing tarball URL")?;
    ensure!(
        resolved == url(name, version),
        "unsupported tarball source for {name}@{version}"
    );
    let (algorithm, encoded) = record["integrity"]
        .as_str()
        .and_then(|s| s.split_once('-'))
        .context("missing SRI integrity")?;
    let digest = STANDARD.decode(encoded)?;
    ensure!(
        matches!((algorithm, digest.len()), ("sha512", 64) | ("sha256", 32)),
        "expected sha512 or sha256 integrity"
    );
    Ok(Artifact {
        url: resolved,
        algorithm,
        digest,
    })
}

impl Artifact<'_> {
    fn verified(&self, mut file: File) -> Result<File> {
        fn hash<D: Digest + io::Write>(file: &mut File) -> Result<Vec<u8>> {
            let mut hasher = D::new();
            io::copy(file, &mut hasher)?;
            Ok(hasher.finalize().to_vec())
        }
        let actual = if self.algorithm == "sha512" {
            hash::<Sha512>(&mut file)?
        } else {
            hash::<Sha256>(&mut file)?
        };
        ensure!(
            actual == self.digest,
            "tarball integrity mismatch: {}",
            self.url
        );
        file.rewind()?;
        Ok(file)
    }

    fn open(&self, home: &Path, offline: bool) -> Result<File> {
        let store = home.join("store").join(self.algorithm);
        let key = crate::native::hex(&self.digest);
        let path = store.join(format!("{key}.tgz"));
        if path.try_exists()? {
            return self.verified(File::open(path)?);
        }
        let cached = home
            .join("cache/npm/_cacache/content-v2")
            .join(self.algorithm)
            .join(&key[..2])
            .join(&key[2..4])
            .join(&key[4..]);
        if cached.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return self.verified(File::open(cached)?);
        }
        ensure!(!offline, "not cached for offline sync: {}", self.url);
        fs::create_dir_all(&store)?;
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(store.join(format!("{key}.lock")))?;
        lock.lock()?;
        if path.try_exists()? {
            return self.verified(File::open(path)?);
        }
        let temp = tempfile::NamedTempFile::new_in(&store)?;
        fetch(self.url, temp.path())?;
        let file = self.verified(temp.reopen()?)?;
        temp.persist_noclobber(path)?;
        Ok(file)
    }
}

fn relative(path: &Path) -> bool {
    path.components().all(|part| match part {
        Component::Normal(name) => {
            #[cfg(windows)]
            if !crate::platform::valid_component(name) {
                return false;
            }
            !name.eq_ignore_ascii_case("node_modules")
        }
        _ => false,
    })
}

// Some npm archives ship both ./dist/index.js and dist/index.js. Never
// overwrite a staged file or let archive order choose between different files.
fn check_duplicate<R: Read>(
    path: &Path,
    entry: &mut tar::Entry<'_, R>,
    same_mode: bool,
) -> Result<()> {
    let mut size = entry.size();
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() == size && same_mode,
        "conflicting archive entry: {path:?}"
    );
    let mut previous = File::open(path)?;
    let mut a = [0; 8192];
    let mut b = [0; 8192];
    while size > 0 {
        let n = size.min(a.len() as u64) as usize;
        previous.read_exact(&mut a[..n])?;
        entry.read_exact(&mut b[..n])?;
        ensure!(a[..n] == b[..n], "conflicting archive entry: {path:?}");
        size -= n as u64;
    }
    Ok(())
}

fn extract(file: File, dir: &Path) -> Result<Value> {
    fs::create_dir_all(dir)?;
    let mut archive = tar::Archive::new(GzDecoder::new(file));
    let mut remaining = 512u64 * 1024 * 1024;
    let mut prefix = None;
    #[cfg(windows)]
    let mut executable_paths = BTreeSet::new();
    for (i, entry) in archive.entries()?.enumerate() {
        let mut entry = entry?;
        ensure!(i < 100_000, "too many files in tarball");
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            ensure!(entry.size() <= 65536, "oversized global archive metadata");
            continue;
        }
        let raw = entry.path()?;
        // npm strips one directory; @types archives can use a versioned name.
        let mut parts = raw.components();
        let Some(Component::Normal(first)) = parts.next() else {
            bail!("invalid tar root")
        };
        ensure!(
            prefix.get_or_insert_with(|| first.to_owned()) == first,
            "mixed tar roots"
        );
        let path = parts.as_path();
        ensure!(relative(path), "unsupported archive path {path:?}");
        let target = dir.join(path);
        if kind.is_dir() {
            fs::create_dir_all(target)?;
            continue;
        }
        ensure!(
            kind.is_file(),
            "unsupported tarball link or special file: {path:?}"
        );
        remaining = remaining
            .checked_sub(entry.size())
            .context("oversized package")?;
        fs::create_dir_all(target.parent().context("missing archive parent")?)?;
        let executable = entry.header().mode()? & 0o111 != 0;
        let mut output = match File::create_new(&target) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                #[cfg(unix)]
                let previous = target.symlink_metadata()?.permissions().mode() & 0o111 != 0;
                #[cfg(windows)]
                let previous = executable_paths.contains(path);
                check_duplicate(&target, &mut entry, previous == executable)?;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if executable {
            #[cfg(unix)]
            output.set_permissions(fs::Permissions::from_mode(0o755))?;
            #[cfg(windows)]
            executable_paths.insert(path.to_owned());
        }
        io::copy(&mut entry, &mut output)?;
    }
    ensure!(
        !dir.join("binding.gyp").exists(),
        "native build requires compatibility mode"
    );
    let manifest: Value = serde_json::from_slice(&fs::read(dir.join("package.json"))?)?;
    #[cfg(unix)]
    executables(&manifest, |_, file| {
        let target = dir.join(file);
        ensure!(target.is_file(), "missing executable {file:?}");
        fs::set_permissions(target, fs::Permissions::from_mode(0o755))?;
        Ok(())
    })?;
    Ok(manifest)
}

fn executables(manifest: &Value, mut install: impl FnMut(&str, &Path) -> Result<()>) -> Result<()> {
    let Some(bin) = manifest.get("bin") else {
        return Ok(());
    };
    let mut link = |alias: &str, raw: &str| -> Result<()> {
        let file = Path::new(raw.trim_start_matches("./"));
        ensure!(
            graph::valid_name(alias) && !alias.contains('/') && relative(file),
            "invalid binary {alias:?}: {raw:?}"
        );
        ensure!(!file.as_os_str().is_empty(), "empty binary path");
        install(alias, file)
    };
    match bin {
        Value::String(path) => link(
            manifest["name"]
                .as_str()
                .context("missing package name")?
                .rsplit('/')
                .next()
                .unwrap(),
            path,
        )?,
        Value::Object(commands) => {
            for (alias, file) in commands {
                link(alias, file.as_str().context("invalid bin path")?)?;
            }
        }
        _ => bail!("invalid bin declaration for {}", manifest["name"]),
    }
    Ok(())
}

fn parallel<I: Iterator + Send>(
    items: I,
    limit: usize,
    apply: impl Fn(I::Item) -> Result<()> + Sync,
) -> Result<()> {
    let workers = std::thread::available_parallelism()
        .map_or(2, usize::from)
        .min(limit);
    let queue = Mutex::new(Some(items));
    let worker = || -> Result<()> {
        loop {
            let Some(item) = queue.lock().unwrap().as_mut().and_then(Iterator::next) else {
                return Ok(());
            };
            apply(item).inspect_err(|_| *queue.lock().unwrap() = None)?;
        }
    };
    std::thread::scope(|scope| {
        let jobs: Vec<_> = (1..workers).map(|_| scope.spawn(worker)).collect();
        worker()?;
        for job in jobs {
            job.join().expect("install worker panicked")?;
        }
        Ok(())
    })
}

#[derive(Default)]
pub(super) struct Options {
    pub offline: bool,
    pub hardlink: bool,
    pub reuse: bool,
}

pub fn materialize(
    home: &Path,
    root: &Path,
    packages: &Packages,
    active: &BTreeSet<&str>,
    stage: &Path,
    options: Options,
) -> Result<Plan> {
    if active.is_empty() {
        return Ok(Plan::default());
    }
    let mode = expanded::Mode::select(home, stage, &options)?;
    let parallel_packages = active.len() >= 8;
    let bins = Mutex::new(Vec::new());
    let install = |path: &str| -> Result<Value> {
        let record = &packages[path];
        let name = graph::name(path)?;
        if record["link"] == true {
            let spec = format!(
                "file:{}",
                record["resolved"].as_str().context("missing link path")?
            );
            let target = local::target(root, &spec)?;
            let dir = stage.join(path);
            fs::create_dir_all(dir.parent().context("missing link parent")?)?;
            #[cfg(windows)]
            junction::create(&target, &dir)?;
            #[cfg(unix)]
            symlink(&target, &dir)?;
            let bytes = super::read(&target, super::MANIFEST)?;
            ensure!(
                record["manifestSha256"] == format!("{:x}", Sha256::digest(&bytes)),
                "linked package changed: {name}"
            );
            let data: Value = serde_json::from_slice(&bytes)?;
            collect_bins(&bins, stage, path, name, &data)?;
            return Ok(Value::Null);
        }
        let real = record["name"].as_str().unwrap_or(name);
        let artifact = source(real, record)?;
        let manifest = expanded::install(
            &artifact,
            home,
            &stage.join(path),
            mode,
            &options,
            !parallel_packages,
        )
        .with_context(|| format!("extracting {path}"))?;
        ensure!(
            manifest["name"] == real && manifest["version"] == record["version"],
            "tarball identity mismatch for {path}"
        );
        for (dep, range) in graph::dependencies(&manifest, false)? {
            let (_, target) = graph::lookup(packages, path, dep)
                .with_context(|| format!("undeclared {dep} in {path}"))?;
            ensure!(
                graph::matches(dep, range, target)?,
                "tarball dependency mismatch: {dep}@{range}"
            );
        }
        collect_bins(&bins, stage, path, name, &manifest)?;
        Ok(manifest)
    };
    let mut builds = Plan::default();
    if !parallel_packages {
        for &path in active {
            builds.collect(path, &install(path)?)?;
        }
    } else {
        let collector = Mutex::new(&mut builds);
        parallel(active.iter().copied(), 8, |path| {
            let manifest = install(path)?;
            if manifest.get("scripts").is_some() {
                collector.lock().unwrap().collect(path, &manifest)?;
            }
            Ok(())
        })?;
    }
    link_bins(stage, packages, bins.into_inner().unwrap())?;
    Ok(builds)
}

struct Bin {
    link: PathBuf,
    source: PathBuf,
    owner: String,
}

fn collect_bins(
    bins: &Mutex<Vec<Bin>>,
    stage: &Path,
    path: &str,
    name: &str,
    manifest: &Value,
) -> Result<()> {
    if manifest.get("bin").is_none() {
        return Ok(());
    }
    let parent = stage.join(path.strip_suffix(name).unwrap());
    executables(manifest, |alias, file| {
        let target = parent.join(name).join(file);
        ensure!(target.is_file(), "missing binary {target:?}");
        bins.lock().unwrap().push(Bin {
            link: parent.join(".bin").join(alias),
            source: Path::new("..").join(name).join(file),
            owner: path.to_owned(),
        });
        Ok(())
    })
}

fn link_bins(stage: &Path, packages: &Packages, mut bins: Vec<Bin>) -> Result<()> {
    bins.sort_unstable_by(|a, b| a.link.cmp(&b.link));
    for group in bins.chunk_by(|a, b| a.link == b.link) {
        let mut bin = &group[0];
        if group.len() > 1 {
            let parent = graph::parent(&bin.owner);
            let direct = graph::dependencies(&packages[parent], parent.is_empty())?;
            let mut owners = group
                .iter()
                .filter(|b| graph::name(&b.owner).is_ok_and(|name| direct.contains_key(name)));
            let conflict = || {
                format!(
                    "conflicting executable {}",
                    group[0].link.strip_prefix(stage).unwrap().display()
                )
            };
            bin = owners.next().with_context(conflict)?;
            ensure!(owners.next().is_none(), "{}", conflict());
        }
        fs::create_dir_all(bin.link.parent().unwrap())?;
        #[cfg(windows)]
        write_bin(bin)?;
        #[cfg(unix)]
        symlink(&bin.source, &bin.link)?;
    }
    Ok(())
}

#[cfg(windows)]
fn write_bin(bin: &Bin) -> Result<()> {
    use std::io::Write;
    let path = bin.source.to_str().context("non-Unicode executable path")?;
    ensure!(
        !path.contains(['"', '\r', '\n', '%']),
        "invalid executable path"
    );
    let mut name = bin.link.as_os_str().to_owned();
    name.push(".cmd");
    let mut output = File::create_new(name)?;
    let runtime = if path.ends_with(".exe") { "" } else { "node " };
    writeln!(
        output,
        "@echo off\r\nsetlocal DisableDelayedExpansion\r\n{runtime}\"%~dp0{path}\" %*\r"
    )?;
    Ok(())
}
