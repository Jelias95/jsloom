use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
    sync::LazyLock,
    time::Duration,
};

static CLIENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .https_only(true)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_global(Some(Duration::from_secs(600)))
        .max_idle_connections_per_host(16)
        .build()
        .into()
});

pub fn file(url: &str, dest: &Path) -> Result<()> {
    transfer(url, dest, false, 256 << 20)
}

pub fn registry(url: &str, dest: &Path, metadata: bool) -> Result<()> {
    ensure!(
        url.starts_with("https://registry.npmjs.org/"),
        "unsupported registry"
    );
    transfer(url, dest, metadata, 128 << 20)
}

fn transfer(url: &str, dest: &Path, metadata: bool, limit: u64) -> Result<()> {
    let mut request = CLIENT.get(url);
    if metadata {
        request = request
            .header("Accept", "application/vnd.npm.install-v1+json")
            .header("Accept-Encoding", "gzip");
    }
    let mut response = request
        .call()
        .with_context(|| format!("downloading {url}"))?;
    ensure!(
        response.status().is_success(),
        "unexpected status for {url}"
    );
    let mut body = response.body_mut().as_reader().take(limit + 1);
    let size = io::copy(&mut body, &mut File::create(dest)?)?;
    ensure!(size <= limit, "download exceeds size limit: {url}");
    Ok(())
}

pub fn verify(path: &Path, expected: &str) -> Result<()> {
    let mut hash = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hash)?;
    ensure!(
        format!("{:x}", hash.finalize()) == expected,
        "SHA-256 mismatch for {}",
        path.display()
    );
    Ok(())
}
