use super::{Packages, fetch, graph};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use serde_json::Value;
use sha2::{Digest, Sha256, Sha512};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Seek},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Component, Path},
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

    fn open(&self, home: &Path) -> Result<File> {
        let store = home.join("store").join(self.algorithm);
        let key = crate::native::hex(&self.digest);
        let path = store.join(format!("{key}.tgz"));
        if path.try_exists()? {
            return self.verified(File::open(path)?);
        }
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
    path.components()
        .all(|part| matches!(part,Component::Normal(name) if name!="node_modules"))
}

fn extract(file: File, dir: &Path) -> Result<Value> {
    fs::create_dir_all(dir)?;
    let mut archive = tar::Archive::new(GzDecoder::new(file));
    let mut remaining = 512u64 * 1024 * 1024;
    let mut prefix = None;
    for (i, entry) in archive.entries()?.enumerate() {
        let mut entry = entry?;
        ensure!(i < 100_000, "too many files in tarball");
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
        let kind = entry.header().entry_type();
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
        let mut output = File::create_new(&target)?;
        io::copy(&mut entry, &mut output)?;
        if entry.header().mode()? & 0o111 != 0 {
            output.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
    }
    ensure!(
        !dir.join("binding.gyp").exists(),
        "native build requires compatibility mode"
    );
    let manifest: Value = serde_json::from_slice(&fs::read(dir.join("package.json"))?)?;
    graph::no_install_scripts(&manifest)?;
    Ok(manifest)
}

fn bins(parent: &Path, name: &str, manifest: &Value) -> Result<()> {
    let Some(bin) = manifest.get("bin") else {
        return Ok(());
    };
    let link = |alias: &str, raw: &str| -> Result<()> {
        let file = Path::new(raw.trim_start_matches("./"));
        ensure!(
            graph::valid_name(alias) && !alias.contains('/') && relative(file),
            "invalid binary {alias:?}: {raw:?}"
        );
        let target = parent.join(name).join(file);
        ensure!(target.is_file(), "missing binary {target:?}");
        fs::set_permissions(target, fs::Permissions::from_mode(0o755))?;
        let folder = parent.join(".bin");
        fs::create_dir_all(&folder)?;
        symlink(Path::new("..").join(name).join(file), folder.join(alias))
            .with_context(|| format!("conflicting executable {alias}"))
    };
    match bin {
        Value::String(path) => link(name.rsplit('/').next().unwrap(), path)?,
        Value::Object(commands) => {
            for (alias, file) in commands {
                link(alias, file.as_str().context("invalid bin path")?)?;
            }
        }
        _ => bail!("invalid bin declaration for {name}"),
    }
    Ok(())
}

pub fn materialize(
    home: &Path,
    packages: &Packages,
    active: &BTreeSet<&str>,
    stage: &Path,
) -> Result<()> {
    fs::create_dir(stage.join("node_modules"))?;
    for &path in active {
        let record = &packages[path];
        let name = graph::name(path)?;
        let file = source(name, record)?.open(home)?;
        let manifest =
            extract(file, &stage.join(path)).with_context(|| format!("extracting {path}"))?;
        ensure!(
            manifest["name"] == name && manifest["version"] == record["version"],
            "tarball identity mismatch for {path}"
        );
        for (dep, range) in graph::dependencies(&manifest, false)? {
            let (_, target) = graph::lookup(packages, path, dep)
                .with_context(|| format!("undeclared {dep} in {path}"))?;
            ensure!(
                graph::satisfies(range, target)?,
                "tarball dependency mismatch: {dep}@{range}"
            );
        }
        let parent = stage.join(path.strip_suffix(name).unwrap());
        bins(&parent, name, &manifest)?;
    }
    Ok(())
}
