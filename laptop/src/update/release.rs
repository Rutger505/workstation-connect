//! Latest GitHub release: its manifest (`update.json`, written by .github/workflows/release.yml)
//! and installing its binary. Plain downloads via `releases/latest/download`, no API quota.
//! Blocking ureq: callers on the runtime use `spawn_blocking`.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const MANIFEST_URL: &str =
    "https://github.com/Rutger505/workstation-connect/releases/latest/download/update.json";
/// Manifest override (tests: a local HTTP server).
pub const URL_ENV: &str = "WORKSTATION_CONNECT_UPDATE_URL";
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Silence this long during a download = dead connection.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Release {
    /// Tag, the build's `v<n>`.
    pub version: String,
    /// Full sha of the commit it was built from.
    pub commit: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

impl Release {
    pub fn parse(json: &str) -> Result<Self> {
        let r: Self = serde_json::from_str(json).context("parse release manifest")?;
        if number(&r.version).is_none() || r.commit.len() != 40 {
            bail!(
                "release manifest: bad version {:?} or commit {:?}",
                r.version,
                r.commit
            );
        }
        Ok(r)
    }

    /// Newer than the build `version`? Numbers, not commits: a local or docs-only build that is
    /// ahead of the release stays.
    pub fn newer_than(&self, version: &str) -> bool {
        number(&self.version) > number(version)
    }
}

/// `12` from `v12`; None for "unknown".
fn number(version: &str) -> Option<u32> {
    version.strip_prefix('v')?.parse().ok()
}

fn agent(global: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(READ_TIMEOUT))
        .timeout_global(global)
        .user_agent(super::USER_AGENT)
        .build()
        .into()
}

pub fn latest_blocking() -> Result<Release> {
    let url = std::env::var(URL_ENV).unwrap_or_else(|_| MANIFEST_URL.into());
    let body = match agent(Some(MANIFEST_TIMEOUT)).get(&url).call() {
        Ok(mut res) => res
            .body_mut()
            .read_to_string()
            .with_context(|| format!("read {url}"))?,
        Err(ureq::Error::StatusCode(404)) => bail!("no release published yet ({url})"),
        Err(e) => return Err(e).with_context(|| format!("GET {url}")),
    };
    let release = Release::parse(&body)?;
    debug!(version = %release.version, commit = %release.commit, "latest release");
    Ok(release)
}

/// What a workstation-connect binary says it is.
#[derive(Debug, Clone, PartialEq)]
pub struct Build {
    /// `v<n>`
    pub version: String,
    /// Full sha.
    pub commit: String,
}

pub fn build(bin: &Path) -> Result<Build> {
    let version = ask(bin, "--version")?;
    Ok(Build {
        version: version.rsplit(' ').next().unwrap_or_default().to_string(),
        commit: ask(bin, "--build-commit")?,
    })
}

fn ask(bin: &Path, flag: &str) -> Result<String> {
    let out = std::process::Command::new(bin)
        .arg(flag)
        .output()
        .with_context(|| format!("run {}", bin.display()))?;
    if !out.status.success() {
        bail!(
            "{} {flag}: {}: {}",
            bin.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Downloads next to `bin` (same filesystem), checks it and that it runs here, then renames it
/// over `bin`: a bad download or a binary this system can't load never replaces a working one.
pub fn install_blocking(release: &Release, bin: &Path) -> Result<()> {
    let part = Part(bin.with_file_name(".workstation-connect.new"));
    download(release, &part.0)?;
    let commit = ask(&part.0, "--build-commit").context("the downloaded binary doesn't run here")?;
    if commit != release.commit {
        bail!(
            "downloaded build is {commit}, the release says {}",
            release.commit
        );
    }
    std::fs::rename(&part.0, bin).with_context(|| format!("replace {}", bin.display()))?;
    info!(version = %release.version, bin = %bin.display(), "release installed");
    Ok(())
}

/// Temporary download, removed unless it was renamed into place.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.0) {
            Ok(()) => debug!(path = %self.0.display(), "partial download removed"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!("remove {}: {e}", self.0.display()),
        }
    }
}

fn download(release: &Release, to: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let t = Instant::now();
    let url = &release.url;
    info!(%url, size = release.size, "update: downloading");
    let res = agent(None)
        .get(url)
        .call()
        .with_context(|| format!("GET {url}"))?;
    // One byte more than expected is enough to notice a wrong size.
    let mut body = res.into_body().into_reader().take(release.size + 1);
    let mut file =
        std::fs::File::create(to).with_context(|| format!("create {}", to.display()))?;
    let (mut hash, mut size) = (Sha256::new(), 0u64);
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = body
            .read(&mut buf)
            .with_context(|| format!("read {url}"))?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hash.update(&buf[..n]);
        file.write_all(&buf[..n])
            .with_context(|| format!("write {}", to.display()))?;
    }
    let sha256 = hex::encode(hash.finalize());
    if size != release.size || sha256 != release.sha256 {
        bail!(
            "{url}: got {size} bytes, sha256 {sha256}; expected {} bytes, {}",
            release.size,
            release.sha256
        );
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod {}", to.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", to.display()))?;
    info!(
        size,
        elapsed_ms = t.elapsed().as_millis() as u64,
        "update: downloaded and verified"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0123456789abcdef0123456789abcdef01234567";
    const B: &str = "fedcba9876543210fedcba9876543210fedcba98";

    /// Serves `body` once over HTTP; returns its url.
    fn serve(body: Vec<u8>) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0; 4096]).unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            s.write_all(head.as_bytes()).unwrap();
            let _ = s.write_all(&body);
        });
        format!("http://{addr}/workstation-connect")
    }

    /// A fake binary answering `--build-commit` with `commit`, and its release.
    fn fake(commit: &str) -> Release {
        let body = format!("#!/bin/sh\necho {commit}\n").into_bytes();
        Release {
            version: "v2".into(),
            commit: A.into(),
            sha256: hex::encode(Sha256::digest(&body)),
            size: body.len() as u64,
            url: serve(body),
        }
    }

    #[test]
    fn parses_manifest() {
        let json = |version: &str, commit: &str| {
            format!(
                r#"{{"version":"{version}","commit":"{commit}","url":"https://x/b","sha256":"ab","size":5}}"#
            )
        };
        let r = Release::parse(&json("v12", A)).unwrap();
        assert_eq!((r.version.as_str(), r.size), ("v12", 5));
        assert!(Release::parse(&json("12", A)).is_err());
        assert!(Release::parse(&json("v12", "abc")).is_err());
        assert!(Release::parse("Not Found").is_err());
    }

    #[test]
    fn newer_by_number() {
        let r = Release {
            version: "v12".into(),
            ..fake(A)
        };
        assert!(r.newer_than("v9"));
        assert!(!r.newer_than("v12"));
        assert!(!r.newer_than("v13"));
        assert!(r.newer_than("unknown"));
    }

    /// One test on purpose: a parallel fork can hold the new file open for writing (ETXTBSY on exec).
    #[test]
    fn only_a_good_download_replaces_the_binary() {
        let dir = std::env::temp_dir().join(format!("wsc-release-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("workstation-connect");
        std::fs::write(&bin, "old").unwrap();
        let files = || std::fs::read_dir(&dir).unwrap().count();
        let untouched = || std::fs::read_to_string(&bin).unwrap() == "old" && files() == 1;

        let wrong_hash = Release {
            sha256: "00".into(),
            ..fake(A)
        };
        assert!(install_blocking(&wrong_hash, &bin).is_err());
        assert!(untouched());
        let real = fake(A);
        let truncated = Release {
            size: real.size + 1,
            ..real
        };
        assert!(install_blocking(&truncated, &bin).is_err());
        assert!(untouched());
        assert!(
            install_blocking(&fake(B), &bin).is_err(),
            "built from another commit"
        );
        assert!(untouched());

        install_blocking(&fake(A), &bin).unwrap();
        assert_eq!(ask(&bin, "--build-commit").unwrap(), A);
        assert_eq!(files(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
