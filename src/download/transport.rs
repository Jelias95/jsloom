use anyhow::{Context, Result, ensure};
use std::{env, fs, sync::LazyLock, time::Duration};
use ureq::{
    Agent, Proxy,
    tls::{PemItem, RootCerts, TlsConfig, parse_pem},
};

static CLIENT: LazyLock<Result<Agent>> = LazyLock::new(build);

pub(super) fn client() -> Result<&'static Agent> {
    CLIENT.as_ref().map_err(|err| anyhow::anyhow!("{err:#}"))
}

fn proxy() -> Result<Option<Proxy>> {
    let Some(value) = super::setting(&[
        "JSLOOM_PROXY",
        "https_proxy",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
        "http_proxy",
        "HTTP_PROXY",
    ])?
    else {
        return Ok(None);
    };
    let parsed = Proxy::new(&value).map_err(|_| anyhow::anyhow!("invalid proxy URL"))?;
    let Some(bypass) = super::setting(&["JSLOOM_NO_PROXY", "no_proxy", "NO_PROXY"])? else {
        return Ok(Some(parsed));
    };
    let mut builder = Proxy::builder(parsed.protocol())
        .host(parsed.host())
        .port(parsed.port())
        .resolve_target(parsed.resolve_target());
    if let Some(user) = parsed.username() {
        builder = builder.username(user);
    }
    if let Some(password) = parsed.password() {
        builder = builder.password(password);
    }
    for entry in bypass.split(',').map(str::trim) {
        builder = builder.no_proxy(entry);
    }
    Ok(Some(
        builder
            .build()
            .map_err(|_| anyhow::anyhow!("invalid proxy settings"))?,
    ))
}

fn build() -> Result<Agent> {
    let mut config = Agent::config_builder()
        .proxy(proxy()?)
        .https_only(true)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_global(Some(Duration::from_secs(600)))
        .max_idle_connections_per_host(16);
    if let Some(path) = env::var_os("JSLOOM_CA_BUNDLE")
        .filter(|p| !p.is_empty())
        .or_else(|| env::var_os("SSL_CERT_FILE").filter(|p| !p.is_empty()))
    {
        ensure!(
            std::path::Path::new(&path).is_absolute(),
            "HTTPS CA bundle path must be absolute"
        );
        let bytes = fs::read(path).context("reading HTTPS CA bundle")?;
        let mut roots = Vec::new();
        for entry in parse_pem(&bytes) {
            if let PemItem::Certificate(cert) = entry.context("invalid HTTPS CA bundle")? {
                roots.push(cert);
            }
        }
        ensure!(!roots.is_empty(), "no certificates in HTTPS CA bundle");
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::from(roots))
            .build();
        config = config.tls_config(tls);
    }
    Ok(config.build().into())
}
