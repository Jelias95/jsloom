use super::{Artifact, Options, Packages, graph, source};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub(super) struct Store<'a> {
    pub home: &'a Path,
    pub options: Options,
    packages: &'a Packages,
    active: &'a BTreeSet<&'a str>,
    npm: Vec<PathBuf>,
    downloads: OnceLock<Result<(), String>>,
}

fn user_cache() -> Option<PathBuf> {
    if crate::node::managed_only() {
        return None;
    }
    let configured = env::var_os("npm_config_cache").or_else(|| env::var_os("NPM_CONFIG_CACHE"));
    let path = if let Some(value) = configured {
        PathBuf::from(value)
    } else if cfg!(windows) {
        PathBuf::from(env::var_os("LOCALAPPDATA")?).join("npm-cache")
    } else {
        PathBuf::from(env::var_os("HOME")?).join(".npm")
    };
    path.is_absolute().then_some(path)
}

impl<'a> Store<'a> {
    pub fn new(
        home: &'a Path,
        packages: &'a Packages,
        active: &'a BTreeSet<&'a str>,
        options: Options,
    ) -> Self {
        let npm = std::iter::once(home.join("cache/npm"))
            .chain(user_cache())
            .map(|dir| dir.join("_cacache/content-v2"))
            .filter(|dir| dir.is_dir())
            .collect();
        Self {
            home,
            options,
            packages,
            active,
            npm,
            downloads: OnceLock::new(),
        }
    }

    fn locate(&self, artifact: &Artifact<'_>) -> Result<(PathBuf, bool)> {
        let key = crate::native::hex(&artifact.digest);
        let dest = self
            .home
            .join("store")
            .join(artifact.algorithm)
            .join(&key)
            .with_extension("tgz");
        if dest.try_exists()? {
            return Ok((dest, true));
        }
        for npm in &self.npm {
            let path = npm
                .join(artifact.algorithm)
                .join(&key[..2])
                .join(&key[2..4])
                .join(&key[4..]);
            if path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                return Ok((path, true));
            }
        }
        Ok((dest, false))
    }

    pub fn open(&self, artifact: &Artifact<'_>) -> Result<File> {
        let (path, cached) = self.locate(artifact)?;
        if cached {
            return artifact.verified(File::open(path)?);
        }
        ensure!(
            !self.options.offline,
            "not cached for offline sync: {}",
            artifact.url
        );
        // Don't scan for misses on warm installs. The first miss coordinates
        // downloads; other workers can keep extracting their cache hits.
        if let Err(error) = self
            .downloads
            .get_or_init(|| self.download().map_err(|e| format!("{e:#}")))
        {
            anyhow::bail!("{error}");
        }
        let (path, _) = self.locate(artifact)?;
        artifact.verified(File::open(&path).with_context(|| format!("opening {}", path.display()))?)
    }

    fn download(&self) -> Result<()> {
        let mut pending = BTreeMap::new();
        for &path in self.active {
            let record = &self.packages[path];
            if record["link"] == true {
                continue;
            }
            let name = record["name"].as_str().unwrap_or(graph::name(path)?);
            let artifact = source(name, record)?;
            if self.options.reuse && artifact.expanded(self.home).try_exists()? {
                continue;
            }
            let (dest, cached) = self.locate(&artifact)?;
            if !cached {
                pending.entry(dest).or_insert(artifact);
            }
        }
        // A common lock order prevents two partially overlapping installs
        // waiting on one another. Bound descriptors and Windows command length.
        let mut batch = Vec::new();
        let mut bytes = 0;
        for (dest, artifact) in pending {
            let cost = artifact.url.len() + 32;
            if !batch.is_empty() && (batch.len() == 128 || bytes + cost > 24000) {
                transfer(self.home, &batch)?;
                batch.clear();
                bytes = 0;
            }
            fs::create_dir_all(dest.parent().unwrap())?;
            let lock = File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(dest.with_extension("lock"))?;
            lock.lock()?;
            if !dest.try_exists()? {
                bytes += cost;
                batch.push(Transfer {
                    dest,
                    artifact,
                    _lock: lock,
                });
            }
        }
        if !batch.is_empty() {
            transfer(self.home, &batch)?;
        }
        Ok(())
    }
}

struct Transfer<'a> {
    dest: PathBuf,
    artifact: Artifact<'a>,
    _lock: File,
}

fn transfer(home: &Path, batch: &[Transfer<'_>]) -> Result<()> {
    let stage = tempfile::tempdir_in(home.join("store"))?;
    let mut cmd = crate::native::registry_client();
    cmd.current_dir(stage.path());
    if batch.len() > 1 {
        cmd.args(["--parallel", "--parallel-max", "48", "--fail-early"]);
    }
    for (i, job) in batch.iter().enumerate() {
        cmd.arg("--output").arg(i.to_string()).arg(job.artifact.url);
    }
    let status = cmd
        .status()
        .context("running curl for registry downloads")?;
    ensure!(status.success(), "registry download failed ({status})");
    for (i, job) in batch.iter().enumerate() {
        let file = tempfile::TempPath::try_from_path(stage.path().join(i.to_string()))?;
        job.artifact.verified(File::open(&file)?)?;
        file.persist_noclobber(&job.dest)?;
    }
    Ok(())
}
