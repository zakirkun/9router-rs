//! Self-update for the shipped binary: version check against GitHub Releases, verified
//! download, in-place binary swap, relaunch.
//!
//! The reference (`cli/cli.js` + `src/lib/updater/updater.js`) shells out to
//! `npm i -g 9router@latest`; a single static binary replaces itself instead.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// GitHub repository publishing the release archives.
pub const UPDATE_REPO: &str = "zakirkun/9router-rs";
const USER_AGENT: &str = "ninerouter-updater";

/// Compare dotted versions: `1` when `a > b`, `-1` when `a < b`, `0` when equal.
pub fn compare_semver(a: &str, b: &str) -> i8 {
    let parse = |s: &str| -> [u64; 3] {
        let mut out = [0u64; 3];
        for (i, part) in s.trim_start_matches('v').split('.').take(3).enumerate() {
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            out[i] = digits.parse::<u64>().unwrap_or(0);
        }
        out
    };
    let (pa, pb) = (parse(a), parse(b));
    for i in 0..3 {
        match pa[i].cmp(&pb[i]) {
            std::cmp::Ordering::Greater => return 1,
            std::cmp::Ordering::Less => return -1,
            std::cmp::Ordering::Equal => {}
        }
    }
    0
}

/// Release target triple for this build (`NINEROUTER_TARGET` overrides).
pub fn release_target() -> Option<String> {
    if let Ok(t) = std::env::var("NINEROUTER_TARGET") {
        let t = t.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    Some(
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") if cfg!(target_env = "musl") => "x86_64-unknown-linux-musl",
            ("linux", "aarch64") if cfg!(target_env = "musl") => "aarch64-unknown-linux-musl",
            ("linux", "arm") if cfg!(target_env = "musl") => "armv7-unknown-linux-musleabihf",
            ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
            ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
            ("linux", "arm") => "armv7-unknown-linux-gnueabihf",
            ("macos", "x86_64") => "x86_64-apple-darwin",
            ("macos", "aarch64") => "aarch64-apple-darwin",
            ("windows", "x86_64") => "x86_64-pc-windows-msvc",
            ("windows", "aarch64") => "aarch64-pc-windows-msvc",
            _ => return None,
        }
        .to_string(),
    )
}

fn repo() -> String {
    std::env::var("NINEROUTER_REPO")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| UPDATE_REPO.to_string())
}

fn archive_name(tag: &str, target: &str) -> String {
    let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    format!("9router.rs-{tag}-{target}.{ext}")
}

/// Latest published release tag (e.g. `v0.6.5`), via the `/releases/latest` redirect.
pub async fn latest_tag(client: &reqwest::Client) -> Option<String> {
    let url = format!("https://github.com/{}/releases/latest", repo());
    let resp = client
        .head(&url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await
        .ok()?;
    let resp = resp.error_for_status().ok()?;
    let (_, tag) = resp.url().path().rsplit_once("/releases/tag/")?;
    let version = tag.strip_prefix('v')?;
    (version.split('.').count() == 3 && version.split('.').all(|s| s.parse::<u64>().is_ok()))
        .then(|| tag.to_string())
}

/// `Some(latest)` when a newer release exists, `None` otherwise.
pub async fn check(client: &reqwest::Client, current: &str) -> Option<String> {
    let tag = latest_tag(client).await?;
    (compare_semver(&tag, current) > 0).then_some(tag)
}

fn read_expected_sum(sums: &str, archive: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if name.trim_start_matches('*') == archive {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn hex_sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn download(client: &reqwest::Client, url: &str) -> Result<bytes::Bytes, String> {
    let resp = client
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download failed: HTTP {}", resp.status().as_u16()));
    }
    resp.bytes()
        .await
        .map_err(|e| format!("download failed: {e}"))
}

fn verify_archive(sums: &str, archive: &str, bytes: &[u8]) -> Result<(), String> {
    let expected = read_expected_sum(sums, archive)
        .ok_or_else(|| format!("SHA256SUMS.txt lists no entry for {archive}"))?;
    if hex_sha256(bytes) != expected {
        return Err(format!("checksum mismatch for {archive}"));
    }
    Ok(())
}

/// Extract only the executable packaged at the archive root by release.yml.
fn extract(archive: &Path, dir: &Path) -> Result<PathBuf, String> {
    let binary = if cfg!(windows) {
        "9router.rs.exe"
    } else {
        "./9router.rs"
    };
    let status = std::process::Command::new("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .arg(binary)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("tar is required to unpack the release archive: {e}"))?;
    let path = dir.join(binary);
    if !status.success()
        || !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
    {
        return Err(format!("tar could not unpack {}", archive.display()));
    }
    Ok(path)
}

/// Download, verify and extract `tag` into `work_dir`, returning the staged binary.
async fn stage(client: &reqwest::Client, tag: &str, work_dir: &Path) -> Result<PathBuf, String> {
    let target =
        release_target().ok_or_else(|| "no release archive for this platform".to_string())?;
    let archive = archive_name(tag, &target);
    let base = format!("https://github.com/{}/releases/download/{tag}", repo());
    let manifest = download(client, &format!("{base}/SHA256SUMS.txt")).await?;
    let sums = std::str::from_utf8(&manifest).map_err(|_| "invalid SHA256SUMS.txt")?;
    let bytes = download(client, &format!("{base}/{archive}")).await?;
    verify_archive(sums, &archive, &bytes)?;
    let archive_path = work_dir.join(if cfg!(windows) {
        "release.zip"
    } else {
        "release.tar.gz"
    });
    tokio::fs::write(&archive_path, bytes)
        .await
        .map_err(|e| format!("cannot stage archive: {e}"))?;
    let dir = work_dir.to_path_buf();
    tokio::task::spawn_blocking(move || extract(&archive_path, &dir))
        .await
        .map_err(|e| format!("cannot unpack archive: {e}"))?
}

/// Stage on the same filesystem so installation never copies over a live binary.
pub fn replace_binary(staged: &Path, current: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("cannot make staged binary executable: {e}"))?;
    }
    // Windows cannot overwrite a running image. Keep a unique backup until the swap succeeds.
    #[cfg(windows)]
    let old = current.with_extension(format!("exe.{}.old", uuid::Uuid::new_v4()));
    #[cfg(windows)]
    std::fs::rename(current, &old).map_err(|e| format!("cannot move running binary: {e}"))?;
    if let Err(e) = std::fs::rename(staged, current) {
        #[cfg(windows)]
        std::fs::rename(&old, current).map_err(|restore| {
            format!(
                "install failed ({e}); restore {} manually: {restore}",
                old.display()
            )
        })?;
        return Err(format!("cannot install new binary: {e}"));
    }
    #[cfg(windows)]
    let _ = std::fs::remove_file(&old);
    Ok(())
}

/// Spawn the freshly installed binary detached with the server's own arguments.
pub fn relaunch(current: &Path) -> Result<(), String> {
    let mut cmd = std::process::Command::new(current);
    cmd.args(
        std::env::args_os()
            .skip(1)
            .filter(|arg| arg != "--skip-update"),
    );
    cmd.arg("--skip-update");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot relaunch {}: {e}", current.display()))
}

/// Suppress automatic checks while allowing explicit updates.
pub fn checks_disabled() -> bool {
    std::env::var("NINEROUTER_DISABLE_UPDATE_CHECK")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Build a client suitable for release downloads (no proxying from provider config).
pub fn build_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))
}

/// Preserve the install path: current_exe() may point at a deleted inode after replacement.
pub async fn run(force: bool) -> Result<(Option<PathBuf>, String, String), String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let client = build_client()?;
    let tag = latest_tag(&client)
        .await
        .ok_or_else(|| "could not resolve the latest release".to_string())?;
    if !force && compare_semver(&tag, &current) <= 0 {
        return Ok((None, current, tag));
    }
    let current_exe = std::env::current_exe().map_err(|e| format!("cannot locate binary: {e}"))?;
    let parent = current_exe
        .parent()
        .ok_or("cannot locate installation directory")?;
    let work_dir = tempfile::tempdir_in(parent)
        .map_err(|e| format!("cannot stage update in {}: {e}", parent.display()))?;
    let staged = stage(&client, &tag, work_dir.path()).await?;
    replace_binary(&staged, &current_exe)?;
    Ok((Some(current_exe), current, tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_dotted_versions() {
        assert_eq!(compare_semver("0.6.5", "0.6.4"), 1);
        assert_eq!(compare_semver("v0.6.4", "0.7.0"), -1);
        assert_eq!(compare_semver("1.0.0", "1.0.0"), 0);
        assert_eq!(compare_semver("0.10.0", "0.9.9"), 1);
    }

    #[test]
    fn resolves_published_asset_names() {
        let name = archive_name("v0.6.5", "x86_64-pc-windows-msvc");
        assert!(name.starts_with("9router.rs-v0.6.5-x86_64-pc-windows-msvc."));
        assert!(release_target().is_some());
    }

    #[test]
    fn reads_the_archive_checksum() {
        let sums = "aaa  other.zip\nBBB 9router.rs-v0.6.5-x86_64-pc-windows-msvc.zip\n";
        assert_eq!(
            read_expected_sum(sums, "9router.rs-v0.6.5-x86_64-pc-windows-msvc.zip").as_deref(),
            Some("bbb")
        );
        assert_eq!(read_expected_sum(sums, "missing.zip"), None);
        let sums = format!("{}  release.zip\n", hex_sha256(b"release"));
        assert!(verify_archive(&sums, "release.zip", b"release").is_ok());
        assert!(verify_archive(&sums, "release.zip", b"corrupt").is_err());
        assert!(verify_archive(&sums, "missing.zip", b"release").is_err());
    }

    #[test]
    fn failed_swap_preserves_installed_binary() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let current = dir.path().join("9router.rs");
        let staged = dir.path().join("staged");
        std::fs::write(&current, b"installed")?;
        assert!(replace_binary(&staged, &current).is_err());
        assert_eq!(std::fs::read(&current)?, b"installed");
        std::fs::write(&staged, b"updated")?;
        assert!(replace_binary(&staged, &current).is_ok());
        assert_eq!(std::fs::read(&current)?, b"updated");
        Ok(())
    }

    #[test]
    fn hex_digest_matches_known_vector() {
        assert_eq!(
            hex_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
