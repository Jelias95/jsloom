use super::{Inventory, Severity};
use crate::requirement::Requirement;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufReader, Read, Write},
    path::Path,
    time::SystemTime,
};

const LIMIT: u64 = 32 << 20;
type Versions = BTreeMap<String, BTreeSet<String>>;
type Ranges<'a> = BTreeMap<&'a str, Vec<(&'a Advisory, Requirement)>>;

#[derive(Serialize, Deserialize)]
pub(super) struct Advisory {
    id: u64,
    pub(super) url: String,
    pub(super) title: String,
    pub(super) severity: Severity,
    pub(super) vulnerable_versions: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    format: u8,
    pub(super) checked_at: u64,
    packages: Versions,
    advisories: BTreeMap<String, Vec<Advisory>>,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_secs())
}

impl Snapshot {
    pub(super) fn age(&self) -> Result<u64> {
        now()?
            .checked_sub(self.checked_at)
            .context("snapshot timestamp is in the future; check the clock and snapshot source")
    }

    pub(super) fn load(projects: &[Inventory], offline: Option<&Path>) -> Result<Self> {
        if let Some(path) = offline {
            let file = File::open(path).context("opening advisory snapshot")?;
            let meta = file.metadata()?;
            ensure!(
                meta.is_file() && meta.len() <= LIMIT,
                "invalid advisory snapshot size or type"
            );
            let snapshot: Self = serde_json::from_reader(BufReader::new(file.take(LIMIT + 1)))
                .context("invalid advisory snapshot")?;
            ensure!(
                snapshot.format == 1,
                "unsupported advisory snapshot version"
            );
            // The bulk API omits unaffected names. Only the exact versions submitted
            // with this response can safely be treated as covered.
            for package in projects.iter().flat_map(|p| &p.packages) {
                ensure!(
                    snapshot
                        .packages
                        .get(&package.name)
                        .is_some_and(|versions| versions.contains(&package.version)),
                    "snapshot does not cover {}@{}; refresh with --online --save FILE",
                    package.name,
                    package.version
                );
            }
            return Ok(snapshot);
        }
        let mut packages = Versions::new();
        for package in projects.iter().flat_map(|p| &p.packages) {
            packages
                .entry(package.name.clone())
                .or_default()
                .insert(package.version.clone());
        }
        let advisories = if packages.is_empty() {
            BTreeMap::new()
        } else {
            let bytes = crate::download::advisories(&serde_json::to_vec(&packages)?, LIMIT)?;
            serde_json::from_slice(&bytes).context("invalid npm advisory response")?
        };
        Ok(Self {
            format: 1,
            checked_at: now()?,
            packages,
            advisories,
        })
    }

    pub(super) fn ranges(&self) -> Result<Ranges<'_>> {
        let mut ranges = Ranges::new();
        for (name, entries) in &self.advisories {
            ensure!(
                self.packages.contains_key(name),
                "unexpected package in advisory response"
            );
            let mut parsed = Vec::with_capacity(entries.len());
            for entry in entries {
                let spec = entry.vulnerable_versions.as_str();
                ensure!(
                    !entry.title.is_empty()
                        && entry.url.starts_with("https://")
                        && spec.len() <= 4096
                        && ![entry.title.as_str(), &entry.url, spec]
                            .iter()
                            .any(|s| s.chars().any(char::is_control)),
                    "invalid advisory for {name:?}"
                );
                parsed.push((
                    entry,
                    Requirement::parse(spec).context("invalid advisory version range")?,
                ));
            }
            ranges.insert(name, parsed);
        }
        Ok(ranges)
    }

    pub(super) fn save(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(bytes.len() as u64 <= LIMIT, "snapshot exceeds size limit");
        let parent = path.parent().context("missing snapshot directory")?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(&bytes)?;
        file.persist_noclobber(path)?;
        Ok(())
    }
}
