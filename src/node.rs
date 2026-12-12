//! Managed Node.js runtimes.
//!
//! Runtimes live in `<home>/runtimes/node/<version>` and are only installed
//! from official `nodejs.org` archives whose SHA-256 is checked against
//! `SHASUMS256.txt`. A release is unpacked into a temporary directory inside
//! `<home>/runtimes` and published with a single `rename`, so a partially
//! written install is never visible. Downloads are serialised with a file
//! lock; reuse never takes it, so a warm call touches only local files.

use anyhow::{Context, Result, bail, ensure};
use node_semver::{Range, Version};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime},
};

/// The cached release index is refetched once it is older than this.
const INDEX_TTL: Duration = Duration::from_secs(60 * 60);
const INDEX_URL: &str = "https://nodejs.org/dist/index.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Absolute directory holding `node` and `npm`.
    pub bin: PathBuf,
    /// Exact version without the leading `v`.
    pub version: String,
}

#[derive(Clone, Debug)]
enum Spec {
    /// Newest stable release (`node`, `stable`, `*`).
    Latest,
    /// Newest LTS, optionally narrowed to a codename (`lts/jod`).
    Lts(Option<String>),
    /// A semver range; partial versions and `v` prefixes included.
    Range(Range),
}

struct Entry {
    version: Version,
    lts: Option<String>,
    /// Release tarball platforms; empty for locally installed runtimes.
    files: Vec<String>,
}

impl Entry {
    /// Prereleases are never installed, even when requested explicitly.
    fn stable(&self) -> bool {
        !self.version.is_prerelease()
    }
}

fn target() -> Result<&'static str> {
    Ok(match std::env::consts::ARCH {
        "x86_64" => "linux-x64",
        "aarch64" => "linux-arm64",
        other => bail!("unsupported architecture: {other}"),
    })
}

fn parse_spec(input: &str) -> Result<Spec> {
    let spec = input.trim();
    ensure!(!spec.is_empty(), "empty Node version spec");
    ensure!(spec.len() <= 100, "Node version spec is too long: {spec:?}");
    ensure!(
        spec.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" .-+*^~<>=|/@".contains(&b)),
        "invalid Node version spec: {spec:?}"
    );
    let spec = spec
        .strip_prefix("node@")
        .or_else(|| spec.strip_prefix("nodejs@"))
        .unwrap_or(spec);
    let lower = spec.to_ascii_lowercase();
    match lower.as_str() {
        "node" | "nodejs" | "stable" | "latest" | "current" | "*" | "x" => return Ok(Spec::Latest),
        "lts" | "lts/*" | "lts/x" | "lts/latest" => return Ok(Spec::Lts(None)),
        _ => {}
    }
    if let Some(name) = lower.strip_prefix("lts/") {
        ensure!(
            !name.is_empty()
                && name.len() <= 40
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_. ".contains(&b)),
            "invalid LTS codename in Node version spec: {spec:?}"
        );
        return Ok(Spec::Lts(Some(name.to_owned())));
    }
    validate_range(spec).with_context(|| format!("invalid Node version spec {spec:?}"))?;
    let range = Range::parse(spec)
        .map_err(|err| anyhow::anyhow!("invalid Node version spec {spec:?}: {err}"))?;
    Ok(Spec::Range(range))
}

/// `node-semver` parses loosely and silently drops unknown tokens, so `1.2.3
/// junk` would otherwise become `1.2.3`. Accept only partial versions,
/// operators, caret/tilde ranges, hyphen ranges and `||` alternatives.
fn validate_range(spec: &str) -> Result<()> {
    let mut needs_version = false;
    let mut ends_with_version = false;
    for token in spec.split_whitespace() {
        if token == "||" {
            ensure!(!needs_version, "dangling range operator");
            needs_version = false;
            ends_with_version = false;
            continue;
        }
        if needs_version {
            ensure!(
                partial_ok(token),
                "expected a version after a range operator"
            );
            needs_version = false;
            ends_with_version = true;
            continue;
        }
        if token == "-" {
            ensure!(ends_with_version, "hyphen range needs a lower bound");
            ends_with_version = false;
            continue;
        }
        let (operator, rest) = if let Some(rest) = token
            .strip_prefix(">=")
            .or_else(|| token.strip_prefix("<="))
        {
            (">=", rest)
        } else if let Some(rest) = token.strip_prefix('>').or_else(|| token.strip_prefix('<')) {
            (">", rest)
        } else if let Some(rest) = token.strip_prefix("~>") {
            ("~>", rest)
        } else if let Some(rest) = token.strip_prefix('^').or_else(|| token.strip_prefix('~')) {
            ("^", rest)
        } else if let Some(rest) = token.strip_prefix('=') {
            ("=", rest)
        } else {
            ("", token)
        };
        if rest.is_empty() {
            ensure!(!operator.is_empty(), "expected a version, got {token:?}");
            needs_version = true;
            continue;
        }
        ensure!(partial_ok(rest), "invalid version component {rest:?}");
        ends_with_version = true;
    }
    ensure!(
        !needs_version && ends_with_version,
        "incomplete version range {spec:?}"
    );
    Ok(())
}

/// One dotted partial version: optional `v`, 1-3 components of digits/`x`/`X`/`*`
/// and an optional qualifier once all three components are present.
fn partial_ok(token: &str) -> bool {
    let token = token.strip_prefix(['v', 'V']).unwrap_or(token);
    let core_end = token.find(['-', '+']).unwrap_or(token.len());
    let (core, qualifier) = token.split_at(core_end);
    if !qualifier.is_empty() {
        let identifiers = qualifier
            .trim_start_matches(['-', '+'])
            .split('.')
            .all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        if !identifiers {
            return false;
        }
    }
    let components: Vec<&str> = core.split('.').collect();
    (1..=3).contains(&components.len())
        && components.iter().all(|part| {
            !part.is_empty()
                && (matches!(*part, "x" | "X" | "*") || part.bytes().all(|b| b.is_ascii_digit()))
        })
        && (qualifier.is_empty() || components.len() == 3)
}

fn pick(entries: &[Entry], spec: &Spec, target: &str) -> Option<Version> {
    entries
        .iter()
        // Locally installed runtimes carry no platform list; they already run
        // on this host.
        .filter(|entry| entry.files.is_empty() || entry.files.iter().any(|file| file == target))
        .filter(|entry| {
            entry.stable()
                && match spec {
                    Spec::Latest => true,
                    Spec::Lts(None) => entry.lts.is_some(),
                    Spec::Lts(Some(wanted)) => entry.lts.as_deref().is_some_and(|lts| {
                        lts.to_ascii_lowercase().replace(' ', "-") == wanted.replace(' ', "-")
                    }),
                    Spec::Range(range) => range.satisfies(&entry.version),
                }
        })
        .map(|entry| entry.version.clone())
        .max()
}

fn parse_index(bytes: &[u8]) -> Result<Vec<Entry>> {
    let raw: Vec<Value> = serde_json::from_slice(bytes).context("invalid Node release index")?;
    let mut entries = Vec::with_capacity(raw.len());
    for item in raw {
        let Some(version) = item
            .get("version")
            .and_then(Value::as_str)
            .and_then(|version| Version::parse(version).ok())
        else {
            continue;
        };
        entries.push(Entry {
            version,
            lts: item.get("lts").and_then(Value::as_str).map(str::to_owned),
            files: item
                .get("files")
                .and_then(Value::as_array)
                .map(|files| {
                    files
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    Ok(entries)
}

fn runtime_root(home: &Path) -> PathBuf {
    home.join("runtimes/node")
}

fn cache_path(home: &Path) -> PathBuf {
    home.join("cache/node/index.json")
}

fn stale(home: &Path) -> bool {
    let Ok(modified) = fs::metadata(cache_path(home)).and_then(|meta| meta.modified()) else {
        return true;
    };
    SystemTime::now()
        .duration_since(modified)
        .map_or(true, |age| age > INDEX_TTL)
}

fn curl(url: &str, dest: &Path) -> Result<()> {
    let status = Command::new("curl")
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "-fsSL",
            "--connect-timeout",
            "20",
            "--max-time",
            "600",
            "--retry",
            "2",
            "--retry-delay",
            "2",
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .status()
        .context("running curl; is it installed?")?;
    ensure!(status.success(), "downloading {url} failed ({status})");
    Ok(())
}

/// Fetches the release index and refreshes the cache.
fn fetch_index(home: &Path) -> Result<Vec<Entry>> {
    let dir = home.join("cache/node");
    fs::create_dir_all(&dir)?;
    let staging = tempfile::Builder::new()
        .prefix(".index-")
        .tempfile_in(&dir)?;
    curl(INDEX_URL, staging.path())?;
    let entries = parse_index(&fs::read(staging.path())?)?;
    ensure!(!entries.is_empty(), "Node release index is empty");
    fs::rename(staging.path(), cache_path(home))?;
    Ok(entries)
}

/// Release index: the cache while fresh, otherwise a download that falls back
/// to the cache when offline.
fn index(home: &Path) -> Result<Vec<Entry>> {
    let load = || {
        fs::read(cache_path(home))
            .ok()
            .filter(|bytes| !bytes.is_empty())
            .and_then(|bytes| parse_index(&bytes).ok())
    };
    if !stale(home)
        && let Some(entries) = load()
    {
        return Ok(entries);
    }
    match fetch_index(home) {
        Ok(entries) => Ok(entries),
        Err(err) => load().with_context(|| format!("resolving Node releases: {err:#}")),
    }
}

/// Installed runtimes, described by the metadata written at install time so
/// aliases such as `lts/*` resolve without network access.
fn scan(home: &Path) -> Vec<Entry> {
    let Ok(dir) = fs::read_dir(runtime_root(home)) else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|entry| fs::read(entry.path().join(".nv.json")).ok())
        .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter_map(|meta| {
            Some(Entry {
                version: Version::parse(meta.get("version")?.as_str()?).ok()?,
                lts: meta.get("lts").and_then(Value::as_str).map(str::to_owned),
                files: Vec::new(),
            })
        })
        .filter(Entry::stable)
        .collect()
}

fn runtime_dir(home: &Path, version: &Version) -> PathBuf {
    runtime_root(home).join(version.to_string())
}

fn installed(home: &Path, version: &Version) -> Option<Node> {
    let bin = runtime_dir(home, version).join("bin");
    (bin.join("node").is_file() && bin.join("npm").is_file()).then(|| Node {
        bin,
        version: version.to_string(),
    })
}

fn checksum(shasums: &str, file: &str) -> Option<String> {
    shasums.lines().find_map(|line| {
        let (sum, name) = line.split_once("  ")?;
        (name.trim() == file).then(|| sum.trim().to_ascii_lowercase())
    })
}

fn sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hash.update(&buf[..read]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn lock(home: &Path) -> Result<File> {
    let path = home.join("runtimes/.lock");
    fs::create_dir_all(runtime_root(home))?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    file.lock()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

fn install(home: &Path, version: &Version, lts: Option<&str>) -> Result<Node> {
    let target = target()?;
    let value = version.to_string();
    let base = format!("https://nodejs.org/dist/v{value}");
    let file = format!("node-v{value}-{target}.tar.gz");
    let runtimes = home.join("runtimes");
    fs::create_dir_all(runtime_root(home))?;
    let staging = tempfile::Builder::new()
        .prefix(".node-")
        .tempdir_in(&runtimes)?;
    let tmp = staging.path();
    eprintln!("nv: installing node v{value} ({target})");
    let archive = tmp.join("archive.tar.gz");
    curl(&format!("{base}/{file}"), &archive)?;
    let shasums = tmp.join("SHASUMS256.txt");
    curl(&format!("{base}/SHASUMS256.txt"), &shasums)?;
    let expected = checksum(&fs::read_to_string(&shasums)?, &file)
        .with_context(|| format!("no SHA-256 for {file} in SHASUMS256.txt"))?;
    let actual = sha256(&archive)?;
    ensure!(
        actual == expected,
        "SHA-256 mismatch for {file}: expected {expected}, got {actual}"
    );
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(tmp)
        .status()
        .context("running tar")?;
    ensure!(status.success(), "unpacking {file} failed ({status})");
    let unpacked = tmp.join(format!("node-v{value}-{target}"));
    for binary in ["node", "npm"] {
        ensure!(
            unpacked.join("bin").join(binary).is_file(),
            "{file} did not contain bin/{binary}"
        );
    }
    let meta = serde_json::json!({ "version": value, "lts": lts });
    fs::write(unpacked.join(".nv.json"), serde_json::to_vec(&meta)?)?;
    let dest = runtime_dir(home, version);
    if dest.exists() && installed(home, version).is_none() {
        // Leftover from an interrupted install; the lock is held.
        fs::remove_dir_all(&dest).with_context(|| format!("removing {}", dest.display()))?;
    }
    if let Err(err) = fs::rename(&unpacked, &dest)
        && installed(home, version).is_none()
    {
        return Err(err).with_context(|| format!("publishing {}", dest.display()));
    }
    installed(home, version)
        .with_context(|| format!("node v{value} is incomplete in {}", dest.display()))
}

/// Returns a managed Node.js runtime for `spec`, installing it if needed.
///
/// `spec` accepts `lts/*`, `lts/<codename>`, `node`, `stable`, exact versions
/// with or without a `v` prefix, partial versions and semver ranges. Only
/// stable official releases are considered and only Linux x64/arm64 is
/// supported. Invalid specs are rejected before any file or network access.
/// An installed runtime matching `spec` is reused without network access, and
/// installation is serialised across processes and published atomically.
pub fn ensure(home: &Path, spec: &str) -> Result<Node> {
    ensure!(
        home.is_absolute(),
        "nv home must be an absolute path: {}",
        home.display()
    );
    let parsed = parse_spec(spec)?;
    let target = target()?;
    fs::create_dir_all(home)?;
    // Hot path: an exact version that is already installed needs no index.
    if let Some(version) = exact(spec).filter(|version| installed(home, version).is_some()) {
        return Ok(installed(home, &version).expect("checked above"));
    }
    let entries = index(home);
    let version = match &entries {
        Ok(entries) => match pick(entries, &parsed, target).or_else(|| pick(&scan(home), &parsed, target)) {
            Some(version) => version,
            None => bail!("no stable Node release matches {spec:?}"),
        },
        // Offline (or a bad cache): only an installed runtime can answer.
        Err(err) => match pick(&scan(home), &parsed, target) {
            Some(version) => version,
            None => return Err(anyhow::anyhow!("{err:#}")).with_context(|| format!("resolving Node {spec:?} and nothing is installed")),
        },
    };
    if let Some(node) = installed(home, &version) {
        return Ok(node);
    }
    let _lock = lock(home)?;
    if let Some(node) = installed(home, &version) {
        return Ok(node);
    }
    let lts = entries
        .ok()
        .and_then(|entries| entries.into_iter().find(|entry| entry.version == version))
        .and_then(|entry| entry.lts);
    install(home, &version, lts.as_deref())
}

/// An unambiguous `X.Y.Z` spec, optionally `v`-prefixed.
fn exact(spec: &str) -> Option<Version> {
    let spec = spec.trim();
    let spec = spec.strip_prefix('v').unwrap_or(spec);
    let parts: Vec<&str> = spec.split('.').collect();
    match parts.as_slice() {
        [major, minor, patch]
            if [major, minor, patch]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())) =>
        {
            Version::parse(spec).ok()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = r#"[
        {"version":"v27.0.0-alpha.0.3.0","files":["linux-x64","linux-arm64"],"lts":false},
        {"version":"v26.15.0","files":["linux-x64","linux-arm64"],"lts":"Lithium"},
        {"version":"v24.3.1","files":["linux-x64","linux-arm64"],"lts":"Jod"},
        {"version":"v24.2.0","files":["linux-x64"],"lts":"Jod"},
        {"version":"v22.14.0","files":["linux-x64","darwin-arm64"],"lts":"Jod"},
        {"version":"v22.1.0","files":["linux-x64"],"lts":false},
        {"version":"v20.10.0","files":["linux-x64"],"lts":"Iron"}
    ]"#;

    fn entries() -> Vec<Entry> {
        parse_index(INDEX.as_bytes()).unwrap()
    }

    fn pick_spec(spec: &str, target: &str) -> Option<String> {
        pick(&entries(), &parse_spec(spec).ok()?, target).map(|version| version.to_string())
    }

    fn fake_install(home: &Path, version: &str, lts: Option<&str>) -> Result<PathBuf> {
        let dir = home.join("runtimes/node").join(version);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin)?;
        fs::write(bin.join("node"), "")?;
        fs::write(bin.join("npm"), "")?;
        fs::write(
            dir.join(".nv.json"),
            serde_json::json!({ "version": version, "lts": lts }).to_string(),
        )?;
        Ok(bin)
    }

    /// A fresh cached index: `ensure` then answers without any network access.
    fn warm_cache(home: &Path) -> Result<()> {
        let cache = home.join("cache/node");
        fs::create_dir_all(&cache)?;
        fs::write(cache.join("index.json"), INDEX)?;
        Ok(())
    }

    #[test]
    fn accepts_documented_specs() {
        let x64 = "linux-x64";
        assert_eq!(pick_spec("lts/*", x64).as_deref(), Some("26.15.0"));
        assert_eq!(pick_spec("lts/jod", x64).as_deref(), Some("24.3.1"));
        assert_eq!(pick_spec("lts/Jod", x64).as_deref(), Some("24.3.1"));
        assert_eq!(pick_spec("lts", x64).as_deref(), Some("26.15.0"));
        assert_eq!(pick_spec("node", x64).as_deref(), Some("26.15.0"));
        assert_eq!(pick_spec("stable", x64).as_deref(), Some("26.15.0"));
        assert_eq!(pick_spec("*", x64).as_deref(), Some("26.15.0"));
        assert_eq!(pick_spec("24", x64).as_deref(), Some("24.3.1"));
        assert_eq!(pick_spec("v22.1.0", x64).as_deref(), Some("22.1.0"));
        assert_eq!(pick_spec("22.1", x64).as_deref(), Some("22.1.0"));
        assert_eq!(pick_spec("=22.1.0", x64).as_deref(), Some("22.1.0"));
        assert_eq!(pick_spec("^20.10.0", x64).as_deref(), Some("20.10.0"));
        assert_eq!(pick_spec("~24.2", x64).as_deref(), Some("24.2.0"));
        assert_eq!(pick_spec(">=22 <24", x64).as_deref(), Some("22.14.0"));
        assert_eq!(pick_spec("22.1.0 - 24", x64).as_deref(), Some("24.3.1"));
        assert_eq!(pick_spec(">=22 || 20", x64).as_deref(), Some("26.15.0"));
        assert_eq!(pick_spec("node@22", x64).as_deref(), Some("22.14.0"));
        // Prereleases are never selected.
        assert_eq!(pick_spec(">=20", x64).as_deref(), Some("26.15.0"));
        assert!(pick_spec("lts/hydrogen", x64).is_none());
        assert!(pick_spec("21", x64).is_none());
        assert!(pick_spec("24.3.1", "linux-arm64").is_some());
        // A release without an arm64 tarball cannot be selected there.
        assert!(pick_spec("22.14.0", "linux-arm64").is_none());
    }

    #[test]
    fn rejects_invalid_specs() {
        for spec in [
            "",
            "   ",
            "banana",
            "18.0.0.1",
            "24..0",
            "lts/",
            "lts/*; rm -rf /",
            ">=24 <",
            "$(id)",
            "22;true",
            "1.2.3 -",
            "1.2.3 junk",
            ">=",
        ] {
            assert!(
                parse_spec(spec).is_err(),
                "expected {spec:?} to be rejected"
            );
        }
    }

    #[test]
    fn checksums_match_exact_filenames() {
        let shasums =
            "aa  node-v1-x64.tar.gz\nbb  node-v1-x64.tar.gz.asc\ncc  node-v1-arm64.tar.gz\n";
        assert_eq!(
            checksum(shasums, "node-v1-x64.tar.gz").as_deref(),
            Some("aa")
        );
        assert_eq!(
            checksum(shasums, "node-v1-arm64.tar.gz").as_deref(),
            Some("cc")
        );
        assert_eq!(checksum(shasums, "node-v1-s390x.tar.gz"), None);
    }

    #[test]
    fn installed_runtimes_are_reused_without_downloading() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        warm_cache(home)?;
        let bin = fake_install(home, "24.3.1", Some("Jod"))?;
        let node = ensure(home, "lts/jod")?;
        assert_eq!(node.version, "24.3.1");
        assert_eq!(node.bin, bin);
        assert_eq!(node, ensure(home, "24")?);
        assert_eq!(node, ensure(home, "v24.3.1")?);
        // Nothing downloads: every match above is already on disk.
        assert!(
            !home.join("runtimes/.lock").exists(),
            "reuse must not take the install lock"
        );
        Ok(())
    }

    #[test]
    fn installed_metadata_resolves_aliases_and_skips_prereleases() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        fake_install(home, "20.10.0", Some("Iron"))?;
        fake_install(home, "21.0.0-rc.1", None)?;
        let installed_entries = scan(home);
        assert_eq!(
            installed_entries.len(),
            1,
            "prerelease metadata must be ignored"
        );
        let picked = pick(&installed_entries, &parse_spec("lts/*")?, "linux-x64");
        assert_eq!(
            picked.map(|version| version.to_string()).as_deref(),
            Some("20.10.0")
        );
        let picked = pick(&installed_entries, &parse_spec("20")?, "linux-x64");
        assert_eq!(
            picked.map(|version| version.to_string()).as_deref(),
            Some("20.10.0")
        );
        Ok(())
    }

    #[test]
    fn absolute_home_is_required() {
        assert!(ensure(Path::new("relative"), "node").is_err());
    }
}
