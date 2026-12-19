use super::setting;
use anyhow::{Context, Result, ensure};
use std::{borrow::Cow, sync::LazyLock};
use ureq::http::Uri;

const NPM: &str = "https://registry.npmjs.org/";
const NODE: &str = "https://nodejs.org/dist/";

static ROOT: LazyLock<Result<Option<String>>> = LazyLock::new(|| base(&["JSLOOM_MIRROR"]));
static REGISTRY: LazyLock<Result<Option<String>>> = LazyLock::new(|| {
    service(
        NPM,
        "JSLOOM_REGISTRY",
        &["npm_config_registry", "NPM_CONFIG_REGISTRY"],
    )
});
static DIST: LazyLock<Result<Option<String>>> = LazyLock::new(|| {
    service(
        NODE,
        "JSLOOM_NODE_MIRROR",
        &["NVM_NODEJS_ORG_MIRROR", "FNM_NODE_DIST_MIRROR"],
    )
});

fn base(names: &[&str]) -> Result<Option<String>> {
    let Some(value) = setting(names)? else {
        return Ok(None);
    };
    let uri = value.parse::<Uri>().ok().context("invalid mirror URL")?;
    ensure!(
        uri.scheme_str() == Some("https")
            && uri.host().is_some()
            && !value.contains(['@', '?', '#', '\\'])
            && !uri.path().split('/').any(|p| matches!(p, "." | "..")),
        "{} must be an HTTPS base URL without credentials, query or fragment",
        names[0]
    );
    Ok(Some(format!("{}/", value.trim_end_matches('/'))))
}

fn get(config: &'static LazyLock<Result<Option<String>>>) -> Result<Option<&'static str>> {
    config
        .as_ref()
        .map(|value| value.as_deref())
        .map_err(|err| anyhow::anyhow!("{err:#}"))
}

fn service(origin: &str, key: &str, inherited: &[&str]) -> Result<Option<String>> {
    if let Some(endpoint) = base(&[key])? {
        return Ok(Some(endpoint));
    }
    if let Some(root) = get(&ROOT)? {
        return Ok(Some(format!("{root}{}", &origin["https://".len()..])));
    }
    Ok(base(inherited)?.filter(|value| value != origin))
}

pub fn registry() -> Result<Option<&'static str>> {
    get(&REGISTRY)
}

pub fn endpoint(url: &str) -> Result<Cow<'_, str>> {
    let (base, path) = if let Some(path) = url.strip_prefix(NPM) {
        (registry()?, path)
    } else if let Some(path) = url.strip_prefix(NODE) {
        (get(&DIST)?, path)
    } else {
        (
            get(&ROOT)?,
            url.strip_prefix("https://").context("HTTPS required")?,
        )
    };
    Ok(match base {
        None => Cow::Borrowed(url),
        Some(root) => Cow::Owned(format!("{root}{path}")),
    })
}

// Normalize only the configured prefix. Package identity and integrity are
// validated against the canonical URL before any archive is downloaded.
pub fn canonical(url: &str) -> Result<Cow<'_, str>> {
    if !url.starts_with(NPM)
        && let Some(path) = registry()?.and_then(|base| url.strip_prefix(base))
    {
        return Ok(Cow::Owned(format!("{NPM}{path}")));
    }
    Ok(Cow::Borrowed(url))
}
