use super::graph;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(super) struct Registry {
    temp: Option<tempfile::TempDir>,
    files: BTreeMap<String, PathBuf>,
}

impl Registry {
    pub fn load<'a>(
        &mut self,
        names: impl Iterator<Item = &'a str>,
        mut fetch: impl FnMut(&Path, &[&str]) -> Result<()>,
    ) -> Result<()> {
        let missing: BTreeSet<_> = names
            .filter(|name| !self.files.contains_key(*name))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let base = match &mut self.temp {
            Some(dir) => dir,
            slot => slot.insert(tempfile::tempdir()?),
        }
        .path();
        // Even 80 maximum-length scoped names fit a Windows command line.
        let mut names = missing.into_iter();
        let mut batch = Vec::with_capacity(names.len().min(80));
        while names.len() > 0 {
            batch.extend(names.by_ref().take(80));
            let dir = base.join(self.files.len().to_string());
            fs::create_dir(&dir)?;
            fetch(&dir, &batch)?;
            for (i, name) in batch.drain(..).enumerate() {
                self.files.insert(name.into(), dir.join(i.to_string()));
            }
        }
        Ok(())
    }

    pub fn read(&self, name: &str) -> Result<Vec<u8>> {
        let bytes = fs::read(&self.files[name])
            .with_context(|| format!("reading registry metadata for {name}"))?;
        if !bytes.starts_with(&[0x1f, 0x8b]) {
            return Ok(bytes);
        }
        const MAX: u64 = 128 * 1024 * 1024;
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&bytes[..])
            .take(MAX + 1)
            .read_to_end(&mut decoded)?;
        ensure!(
            decoded.len() as u64 <= MAX,
            "oversized registry metadata for {name}"
        );
        Ok(decoded)
    }
}

pub(super) fn fetch(dir: &Path, names: &[&str]) -> Result<()> {
    let mut urls = Vec::with_capacity(names.len());
    for name in names {
        ensure!(graph::valid_name(name), "invalid registry name");
        urls.push(format!(
            "https://registry.npmjs.org/{}",
            name.replace('/', "%2f")
        ));
    }
    super::super::download_batch(dir, urls.iter().map(String::as_str), true)
}
