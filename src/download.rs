pub mod mirror;
mod transport;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::File,
    io::{self, Read},
    path::Path,
};

fn setting(names: &[&str]) -> Result<Option<String>> {
    for name in names {
        match env::var(name) {
            Ok(value) if !value.trim().is_empty() => return Ok(Some(value)),
            Err(env::VarError::NotUnicode(_)) => anyhow::bail!("{name} must be UTF-8"),
            _ => {}
        }
    }
    Ok(None)
}

pub fn configure(cmd: &mut std::process::Command) -> Result<()> {
    if let Some(proxy) = env::var_os("JSLOOM_PROXY").filter(|p| !p.is_empty()) {
        for key in ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"] {
            cmd.env(key, &proxy);
        }
    }
    if let Some(bypass) = env::var_os("JSLOOM_NO_PROXY") {
        cmd.env("NO_PROXY", &bypass).env("no_proxy", bypass);
    }
    if let Some(path) = env::var_os("JSLOOM_CA_BUNDLE").filter(|p| !p.is_empty()) {
        cmd.env("SSL_CERT_FILE", &path)
            .env("NODE_EXTRA_CA_CERTS", &path)
            .env("DENO_CERT", path);
    }
    if (env::var_os("JSLOOM_REGISTRY").is_some() || env::var_os("JSLOOM_MIRROR").is_some())
        && let Some(base) = mirror::registry()?
    {
        for key in [
            "npm_config_registry",
            "NPM_CONFIG_REGISTRY",
            "BUN_CONFIG_REGISTRY",
            "YARN_NPM_REGISTRY_SERVER",
        ] {
            cmd.env(key, base);
        }
    }
    Ok(())
}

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

pub fn advisories(payload: &[u8], limit: u64) -> Result<Vec<u8>> {
    let endpoint =
        mirror::endpoint("https://registry.npmjs.org/-/npm/v1/security/advisories/bulk")?;
    let mut response = transport::client()?
        .post(endpoint.as_ref())
        .config()
        .max_redirects(0)
        .build()
        .header("Content-Type", "application/json")
        .send(payload)
        .context("requesting npm bulk advisories")?;
    ensure!(
        response.status() == ureq::http::StatusCode::OK,
        "unexpected advisory response: {}",
        response.status()
    );
    Ok(response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()?)
}

fn transfer(url: &str, dest: &Path, metadata: bool, limit: u64) -> Result<()> {
    let endpoint = mirror::endpoint(url)?;
    let mut request = transport::client()?.get(endpoint.as_ref());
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
