use anyhow::{Context, Result};
use std::{
    env,
    path::{Path, PathBuf},
};

#[cfg(windows)]
pub use dunce::canonicalize;
#[cfg(unix)]
pub use std::fs::canonicalize;

pub const NPM_OS: &str = if cfg!(windows) {
    "win32"
} else if cfg!(target_os = "macos") {
    "darwin"
} else {
    env::consts::OS
};

pub fn musl_host() -> bool {
    use std::sync::LazyLock;
    static MUSL: LazyLock<bool> = LazyLock::new(|| {
        if !cfg!(target_os = "linux") {
            return false;
        }
        // A static CLI may run on either libc. Select packages for the host's Node.
        let (musl, gnu) = match env::consts::ARCH {
            "x86_64" => ("/lib/ld-musl-x86_64.so.1", "/lib64/ld-linux-x86-64.so.2"),
            "aarch64" => ("/lib/ld-musl-aarch64.so.1", "/lib/ld-linux-aarch64.so.1"),
            _ => return false,
        };
        Path::new(musl).exists()
            && (!Path::new(gnu).exists() || Path::new("/etc/alpine-release").exists())
    });
    *MUSL
}

pub fn libc() -> &'static str {
    if musl_host() {
        "musl"
    } else if cfg!(target_os = "linux") {
        "glibc"
    } else {
        ""
    }
}

pub fn runtime_libc(managed: bool) -> &'static str {
    if cfg!(target_os = "linux") && managed {
        "glibc"
    } else {
        libc()
    }
}

pub fn data_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    return env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .context("set LOCALAPPDATA or JSLOOM_HOME");
    #[cfg(unix)]
    {
        if let Some(dir) = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return Ok(dir);
        }
        let home = PathBuf::from(env::var_os("HOME").context("set HOME or JSLOOM_HOME")?);
        Ok(home.join(".local/share"))
    }
}

pub fn managed_bin(home: &Path, bin: PathBuf, name: &str, activate: bool) -> Result<PathBuf> {
    bin.strip_prefix(home)
        .context("runtime outside JSLoom home")?;
    if activate {
        let root = if name == "node" {
            node_root(&bin)?
        } else {
            bin.ancestors().nth(2).context("missing runtime root")?
        };
        crate::used_runtime(root);
    }
    #[cfg(target_os = "linux")]
    let bin = if activate {
        let mut path = bin;
        crate::linux::activate(home, &mut path, name)?;
        path
    } else {
        crate::linux::selected_bin(home, bin, name)
    };
    Ok(bin)
}

pub fn node_root(bin: &Path) -> Result<&Path> {
    #[cfg(windows)]
    return Ok(bin);
    #[cfg(unix)]
    bin.parent().context("missing runtime root")
}

pub fn directory(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_dir()
}

#[cfg(windows)]
pub fn valid_component(name: &std::ffi::OsStr) -> bool {
    let Some(text) = name.to_str() else {
        return false;
    };
    if text.ends_with([' ', '.'])
        || text.contains([':', '"', '*', '?', '<', '>', '|'])
        || text.chars().any(char::is_control)
    {
        return false;
    }
    let base = text.split('.').next().unwrap_or_default().trim_end();
    !["CON", "AUX", "NUL", "PRN", "CONIN$", "CONOUT$"]
        .iter()
        .any(|s| base.eq_ignore_ascii_case(s))
        && !base
            .strip_suffix([
                '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³',
            ])
            .is_some_and(|prefix| {
                prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT")
            })
}
