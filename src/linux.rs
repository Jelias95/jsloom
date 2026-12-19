mod relocate;
pub use relocate::{activate, selected_bin};

use crate::{download, parallel, platform};
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

// distroless/nodejs26-debian13@sha256:a307edfda334371b461bf80568737212ebe54ce19db8d52a258b97b89d9350ed
// libc6, libstdc++6, libgcc-s1, libatomic1, then the static NixOS/patchelf release.
struct Bundle {
    loader: &'static str,
    digests: [&'static str; 5],
}

fn bundle() -> Result<Bundle> {
    Ok(match env::consts::ARCH {
        "x86_64" => Bundle {
            loader: "ld-linux-x86-64.so.2",
            digests: [
                "388a4a825d2dd0a7efec6a47c1167eb42f55871b0b23be7b7d56d749c693f375",
                "7cc70dfd88cf2327bb827123c9156f7cb95de95b2f98f3a7a931296aacec5786",
                "8224d91da70b7992430d3b04040ea38ecdef4a7b719bee38397c89aaa886e198",
                "b13a247e45faef55812258bd03945a904edb5fc459adc8f72320e5423613784f",
                "38861b171079e440b25ac86483284f690d0ee7921dba98b0c8fe04a9b0a11667",
            ],
        },
        "aarch64" => Bundle {
            loader: "ld-linux-aarch64.so.1",
            digests: [
                "3a973fba246a147b9d68af66b589c980a64a79be9751dfd0b9f1f6b3a217ce20",
                "35d8e5f294cf94c1f251ca338d7558e62e820d945ff4603833cdfaed4abc7ccf",
                "ff43311d121db6d09786fed4a9233aadcf961479170e9da96f21ee71a6fce1dd",
                "c3d790d67ddfbce9132db54200864dec46d0b2ab3efb59ee447e4af4baa97c03",
                "2281dd071995b449b9ce7c53c71d6d56ec3a280ae1cc66b779442abf624f7c10",
            ],
        },
        arch => anyhow::bail!("no private Linux libraries for {arch}"),
    })
}

fn extract(archive: &Path, dir: &Path, loader: &str) -> Result<()> {
    let mut tar = tar::Archive::new(GzDecoder::new(File::open(archive)?));
    for entry in tar.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?;
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let output = match name {
            "patchelf" | "libgcc_s.so.1" | "libc.so.6" | "libdl.so.2" | "libpthread.so.0"
            | "libm.so.6" | "librt.so.1" | "libresolv.so.2" | "libutil.so.1"
            | "libnss_dns.so.2" | "libnss_files.so.2" => name,
            "libstdc++.so.6.0.33" => "libstdc++.so.6",
            "libatomic.so.1.2.0" => "libatomic.so.1",
            _ if name == loader => loader,
            _ => continue,
        };
        let mut dest = File::create_new(dir.join(output))?;
        io::copy(&mut entry, &mut dest)?;
        dest.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn library_dir(home: &Path, bundle: &Bundle) -> PathBuf {
    let mut key = Sha256::new();
    for digest in bundle.digests {
        key.update(digest);
    }
    home.join("runtimes")
        .join(format!(".linux-{:x}", key.finalize()))
}

fn libraries(home: &Path, bundle: &Bundle) -> Result<PathBuf> {
    let root = home.join("runtimes");
    let dir = library_dir(home, bundle);
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".linux.lock"))?;
    lock.lock()?;
    if dir.try_exists()? {
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "invalid private runtime directory"
        );
        return Ok(dir);
    }
    let stage = tempfile::tempdir_in(&root)?;
    let files = stage.path().join("lib");
    fs::create_dir(&files)?;
    parallel::for_each(
        bundle.digests.into_iter().enumerate(),
        bundle.digests.len(),
        |(i, digest)| {
            let url = if i == bundle.digests.len() - 1 {
                format!(
                    "https://github.com/NixOS/patchelf/releases/download/0.19.3/patchelf-0.19.3-{}.tar.gz",
                    env::consts::ARCH
                )
            } else {
                format!("https://gcr.io/v2/distroless/nodejs26-debian13/blobs/sha256:{digest}")
            };
            let archive = stage.path().join(digest);
            download::file(&url, &archive)?;
            download::verify(&archive, digest)?;
            extract(&archive, &files, bundle.loader)
        },
    )?;
    fs::rename(files, &dir)?;
    Ok(dir)
}

fn probe(home: &Path, binary: &Path) -> io::Result<std::process::Output> {
    Command::new(binary)
        .env_clear()
        .current_dir(home)
        .arg("--version")
        .output()
}

pub fn prepare(home: &Path, binary: &Path) -> Result<()> {
    let marker = binary.with_file_name(".jsloom-loader");
    if !platform::musl_host() && probe(home, binary).is_ok_and(|out| out.status.success()) {
        fs::write(marker, [])?;
        return Ok(());
    }
    let bundle = bundle()?;
    let dir = libraries(home, &bundle).context("provisioning private Linux runtime libraries")?;
    bind(home, binary, &dir, bundle.loader)?;
    fs::write(marker, dir.as_os_str().as_encoded_bytes())?;
    Ok(())
}

fn bind(home: &Path, binary: &Path, dir: &Path, loader: &str) -> Result<()> {
    ensure!(
        !dir.as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|b| matches!(b, b':' | b'$' | b';')),
        "private Linux loader paths cannot contain ':', ';' or '$'"
    );
    let status = Command::new(dir.join("patchelf"))
        .arg("--set-interpreter")
        .arg(dir.join(loader))
        // Native addons need the same transitive library search path as the runtime.
        .arg("--force-rpath")
        .arg("--set-rpath")
        .arg(dir)
        .arg(binary)
        .current_dir(home)
        .status()?;
    ensure!(
        status.success(),
        "configuring private runtime loader failed: {status}"
    );
    let output = probe(home, binary).with_context(|| format!("starting {}", binary.display()))?;
    ensure!(
        output.status.success(),
        "{} failed its startup check ({}): {}",
        binary.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}
