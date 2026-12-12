//! Read-only discovery of Node.js installations owned by fnm, nvm or the
//! system. Everything here is borrowed in place: nothing is written, aliased
//! or executed, and only fixed roots (never `PATH`, shims or repositories) are
//! inspected. A candidate is accepted only when it carries an official
//! `include/node/node_version.h` and a bundled npm exactly where
//! [`crate::manager::Manager::ensure`] reads it.

use super::{Node, Spec, accepts};
use node_semver::Version;
use serde_json::Value as Json;
use std::{
    collections::HashSet,
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// A malicious or broken root cannot make one resolve walk forever.
const MAX_LABELS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Layout {
    /// `<root>/node-versions/v<version>/installation`
    Fnm,
    /// `<root>/versions/node/v<version>`
    Nvm,
    /// `<root>` itself
    System,
}

struct Found {
    prefix: PathBuf,
    version: Version,
    lts: Option<String>,
}

/// `NV_MANAGED_ONLY=1` forces an nv-owned install.
pub(super) fn disabled() -> bool {
    env::var_os("NV_MANAGED_ONLY").is_some_and(|value| value.as_encoded_bytes() == b"1")
}

fn env_dir(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Fixed roots in preference order. Relative values are ignored rather than
/// resolved against the working directory.
fn roots_from(
    fnm: Option<PathBuf>,
    nvm: Option<PathBuf>,
    xdg: Option<PathBuf>,
    user: Option<PathBuf>,
) -> Vec<(PathBuf, Layout)> {
    let mut roots = Vec::new();
    let fnm = fnm.filter(|path| path.is_absolute()).or_else(|| {
        xdg.filter(|path| path.is_absolute())
            .or_else(|| user.as_ref().map(|home| home.join(".local/share")))
            .map(|base| base.join("fnm"))
    });
    if let Some(root) = fnm {
        roots.push((root, Layout::Fnm));
    }
    if let Some(root) = nvm
        .filter(|path| path.is_absolute())
        .or_else(|| user.as_ref().map(|home| home.join(".nvm")))
    {
        roots.push((root, Layout::Nvm));
    }
    roots.push((PathBuf::from("/usr/local"), Layout::System));
    roots.push((PathBuf::from("/usr"), Layout::System));
    let mut seen = HashSet::new();
    roots.retain(|(path, _)| seen.insert(path.clone()));
    roots
}

fn roots() -> Vec<(PathBuf, Layout)> {
    roots_from(
        env_dir("FNM_DIR"),
        env_dir("NVM_DIR"),
        env_dir("XDG_DATA_HOME"),
        env_dir("HOME"),
    )
}

/// Highest external release matching `spec`, if borrowing is allowed.
pub(super) fn resolve(spec: &Spec) -> Option<Node> {
    resolve_in(&roots(), spec)
}

fn prefixes(root: &Path, layout: Layout) -> Vec<PathBuf> {
    match layout {
        Layout::System => vec![root.to_owned()],
        Layout::Fnm | Layout::Nvm => {
            let base = match layout {
                Layout::Fnm => root.join("node-versions"),
                _ => root.join("versions/node"),
            };
            let Ok(entries) = fs::read_dir(base) else {
                return Vec::new();
            };
            entries
                .take(MAX_LABELS)
                .flatten()
                // A symlinked label would reach outside the owned root.
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| match layout {
                    Layout::Fnm => entry.path().join("installation"),
                    _ => entry.path(),
                })
                .collect()
        }
    }
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Reads a small regular file; FIFOs, devices and oversized files are refused.
fn read_small(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() <= 64 * 1024).then(|| fs::read(path).ok())?
}

fn inspect(prefix: &Path, layout: Layout) -> Option<Found> {
    let meta = match layout {
        Layout::System => fs::metadata(prefix).ok()?,
        Layout::Fnm | Layout::Nvm => fs::symlink_metadata(prefix).ok()?,
    };
    if !meta.is_dir() {
        return None;
    }
    if !executable(&prefix.join("bin/node")) || !executable(&prefix.join("bin/npm")) {
        return None;
    }
    // The bundled npm that Manager::ensure reads for `npm`.
    let npm: Json = serde_json::from_slice(&read_small(
        &prefix.join("lib/node_modules/npm/package.json"),
    )?)
    .ok()?;
    if npm.get("name").and_then(Json::as_str) != Some("npm")
        || npm
            .get("version")
            .and_then(Json::as_str)
            .is_none_or(str::is_empty)
    {
        return None;
    }
    // Official installation metadata, including the LTS codename.
    let header = read_small(&prefix.join("include/node/node_version.h"))?;
    let (version, lts) = parse_header(&String::from_utf8(header).ok()?)?;
    Some(Found {
        prefix: prefix.to_owned(),
        version,
        lts,
    })
}

fn parse_header(text: &str) -> Option<(Version, Option<String>)> {
    let mut major = None;
    let mut minor = None;
    let mut patch = None;
    let mut lts = false;
    let mut release = false;
    let mut codename = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() != Some("#define") {
            continue;
        }
        let (Some(key), Some(raw)) = (parts.next(), parts.next()) else {
            continue;
        };
        match key {
            "NODE_MAJOR_VERSION" => major = Some(raw.parse::<u32>().ok()?),
            "NODE_MINOR_VERSION" => minor = Some(raw.parse::<u32>().ok()?),
            "NODE_PATCH_VERSION" => patch = Some(raw.parse::<u32>().ok()?),
            "NODE_VERSION_IS_LTS" => lts = raw.trim_matches('"') != "0",
            "NODE_VERSION_IS_RELEASE" => release = raw == "1",
            "NODE_VERSION_LTS_CODENAME" => {
                let name = raw.trim_matches('"');
                if !name.is_empty() {
                    codename = Some(name.to_owned());
                }
            }
            _ => {}
        }
    }
    // Nightly, RC and source builds leave NODE_VERSION_IS_RELEASE at 0.
    if !release {
        return None;
    }
    let version = Version::parse(format!("{}.{}.{}", major?, minor?, patch?)).ok()?;
    Some((version, lts.then(|| codename.unwrap_or_default())))
}

fn resolve_in(roots: &[(PathBuf, Layout)], spec: &Spec) -> Option<Node> {
    let mut best: Option<Found> = None;
    for (root, layout) in roots {
        for prefix in prefixes(root, *layout) {
            let Some(found) = inspect(&prefix, *layout) else {
                continue;
            };
            if !accepts(spec, &found.version, found.lts.as_deref()) {
                continue;
            }
            // Strictly greater keeps the earlier root on a tie.
            if best
                .as_ref()
                .is_none_or(|known| found.version > known.version)
            {
                best = Some(found);
            }
        }
    }
    best.map(|found| Node {
        bin: found.prefix.join("bin"),
        version: found.version.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::parse_spec;
    use super::*;

    fn write_exec(path: &Path) {
        fs::write(path, "").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Build one official-looking installation at `prefix`.
    fn fake(prefix: &Path, version: &str, lts: Option<&str>) {
        let mut parts = version.split('.');
        let major = parts.next().unwrap();
        let minor = parts.next().unwrap();
        let patch = parts.next().unwrap();
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(prefix.join("include/node")).unwrap();
        fs::create_dir_all(prefix.join("lib/node_modules/npm")).unwrap();
        write_exec(&prefix.join("bin/node"));
        write_exec(&prefix.join("bin/npm"));
        fs::write(
            prefix.join("include/node/node_version.h"),
            format!(
                "#define NODE_MAJOR_VERSION {major}\n\
                 #define NODE_MINOR_VERSION {minor}\n\
                 #define NODE_PATCH_VERSION {patch}\n\
                 #define NODE_VERSION_IS_RELEASE 1\n\
                 #define NODE_VERSION_IS_LTS {}\n\
                 #define NODE_VERSION_LTS_CODENAME \"{}\"\n",
                u8::from(lts.is_some()),
                lts.unwrap_or("")
            ),
        )
        .unwrap();
        fs::write(
            prefix.join("lib/node_modules/npm/package.json"),
            r#"{"name":"npm","version":"11.0.0"}"#,
        )
        .unwrap();
    }

    fn fnm_root(root: &Path, version: &str, lts: Option<&str>) -> PathBuf {
        let prefix = root
            .join("node-versions")
            .join(format!("v{version}"))
            .join("installation");
        fake(&prefix, version, lts);
        prefix
    }

    fn nvm_root(root: &Path, version: &str, lts: Option<&str>) -> PathBuf {
        let prefix = root.join("versions/node").join(format!("v{version}"));
        fake(&prefix, version, lts);
        prefix
    }

    fn spec(value: &str) -> Spec {
        parse_spec(value).unwrap()
    }

    #[test]
    fn borrows_highest_fnm_release_and_its_lts() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("fnm");
        fnm_root(&root, "22.14.0", Some("Jod"));
        let highest = fnm_root(&root, "24.4.0", Some("Krypton"));
        fnm_root(&root, "24.2.0", None);
        let roots = [(root, Layout::Fnm)];

        let node = resolve_in(&roots, &spec("24")).expect("managed external");
        assert_eq!(node.version, "24.4.0");
        assert_eq!(node.bin, highest.join("bin"));
        assert_eq!(
            resolve_in(&roots, &spec("lts/krypton"))
                .map(|node| node.version)
                .as_deref(),
            Some("24.4.0")
        );
        assert_eq!(
            resolve_in(&roots, &spec("lts/*"))
                .map(|node| node.version)
                .as_deref(),
            Some("24.4.0")
        );
        assert!(resolve_in(&roots, &spec("25")).is_none());
        Ok(())
    }

    #[test]
    fn borrows_nvm_and_system_prefixes_in_order() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let nvm = temp.path().join("nvm");
        let nvm_prefix = nvm_root(&nvm, "20.19.0", Some("Iron"));
        let system = temp.path().join("system");
        fake(&system, "22.1.0", None);
        let roots = [(nvm, Layout::Nvm), (system.clone(), Layout::System)];

        assert_eq!(
            resolve_in(&roots, &spec("20")).map(|node| node.bin),
            Some(nvm_prefix.join("bin"))
        );
        assert_eq!(
            resolve_in(&roots, &spec("node"))
                .map(|node| node.version)
                .as_deref(),
            Some("22.1.0")
        );
        assert_eq!(
            resolve_in(&roots, &spec("lts/iron")).map(|node| node.bin),
            Some(nvm_prefix.join("bin"))
        );
        Ok(())
    }

    #[test]
    fn first_root_wins_a_version_tie() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fake(&first, "22.14.0", None);
        fake(&second, "22.14.0", None);
        let roots = [(first.clone(), Layout::System), (second, Layout::System)];
        assert_eq!(
            resolve_in(&roots, &spec("22.14.0")).map(|node| node.bin),
            Some(first.join("bin"))
        );
        Ok(())
    }

    #[test]
    fn rejects_incomplete_or_divergent_installations() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let roots = |root: &Path| [(root.to_owned(), Layout::System)];

        let plain = temp.path().join("plain");
        fake(&plain, "22.14.0", None);
        fs::remove_file(plain.join("lib/node_modules/npm/package.json"))?;
        assert!(resolve_in(&roots(&plain), &spec("node")).is_none());

        let divergent = temp.path().join("divergent");
        fake(&divergent, "22.14.0", None);
        fs::remove_dir_all(divergent.join("lib/node_modules"))?;
        fs::create_dir_all(divergent.join("share/nodejs/npm"))?;
        fs::write(
            divergent.join("share/nodejs/npm/package.json"),
            r#"{"name":"npm","version":"10.0.0"}"#,
        )?;
        assert!(resolve_in(&roots(&divergent), &spec("node")).is_none());

        let headerless = temp.path().join("headerless");
        fake(&headerless, "22.14.0", None);
        fs::remove_file(headerless.join("include/node/node_version.h"))?;
        assert!(resolve_in(&roots(&headerless), &spec("node")).is_none());

        let inert = temp.path().join("inert");
        fake(&inert, "22.14.0", None);
        fs::set_permissions(inert.join("bin/node"), fs::Permissions::from_mode(0o644))?;
        assert!(resolve_in(&roots(&inert), &spec("node")).is_none());
        Ok(())
    }

    #[test]
    fn ignores_symlinked_version_labels() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let owned = temp.path().join("fnm");
        let real = temp.path().join("outside");
        fake(&real, "22.14.0", None);
        let label = owned.join("node-versions").join("v22.14.0");
        fs::create_dir_all(label.parent().unwrap())?;
        std::os::unix::fs::symlink(&real, &label)?;
        assert!(resolve_in(&[(owned, Layout::Fnm)], &spec("node")).is_none());
        Ok(())
    }

    #[test]
    fn roots_ignore_relative_environment_values() {
        let user = PathBuf::from("/home/user");
        let roots = roots_from(
            Some(PathBuf::from("relative/fnm")),
            Some(PathBuf::from("relative/nvm")),
            None,
            Some(user.clone()),
        );
        assert_eq!(
            roots,
            vec![
                (user.join(".local/share/fnm"), Layout::Fnm),
                (user.join(".nvm"), Layout::Nvm),
                (PathBuf::from("/usr/local"), Layout::System),
                (PathBuf::from("/usr"), Layout::System),
            ]
        );

        let roots = roots_from(
            Some(PathBuf::from("/data/fnm")),
            None,
            Some(PathBuf::from("/data/xdg")),
            None,
        );
        assert_eq!(
            roots,
            vec![
                (PathBuf::from("/data/fnm"), Layout::Fnm),
                (PathBuf::from("/usr/local"), Layout::System),
                (PathBuf::from("/usr"), Layout::System),
            ]
        );
    }

    #[test]
    fn header_requires_an_official_release() {
        let base = "#define NODE_MAJOR_VERSION 24\n#define NODE_MINOR_VERSION 4\n\
                    #define NODE_PATCH_VERSION 1\n#define NODE_VERSION_IS_LTS 1\n\
                    #define NODE_VERSION_LTS_CODENAME \"Krypton\"\n";
        assert!(parse_header(base).is_none());
        assert!(parse_header(&format!("{base}#define NODE_VERSION_IS_RELEASE 0\n")).is_none());
        let (version, lts) =
            parse_header(&format!("{base}#define NODE_VERSION_IS_RELEASE 1\n")).unwrap();
        assert_eq!(version.to_string(), "24.4.1");
        assert_eq!(lts.as_deref(), Some("Krypton"));
    }

    #[test]
    fn missing_roots_are_ignored() {
        let roots = [
            (PathBuf::from("/nonexistent/fnm"), Layout::Fnm),
            (PathBuf::from("/nonexistent/nvm"), Layout::Nvm),
        ];
        assert!(resolve_in(&roots, &spec("lts/*")).is_none());
    }
}
