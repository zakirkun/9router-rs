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
    let final_url = resp.url().as_str();
    let tag = final_url.rsplit("/releases/tag/").next()?.trim();
    (!tag.is_empty() && tag != final_url).then(|| tag.to_string())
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

/// Download `url` into `path`, returning the bytes hash along the way.
async fn download(client: &reqwest::Client, url: &str, path: &Path) -> Result<Vec<u8>, String> {
    let resp = client
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download failed: HTTP {}", resp.status().as_u16()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("download failed: {e}"))?
        .to_vec();
    std::fs::write(path, &bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(bytes)
}

/// Extract `archive` into `dir` with the platform archiver (bsdtar on Windows 10+).
fn extract(archive: &Path, dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let status = std::process::Command::new("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("tar is required to unpack the release archive: {e}"))?;
    if !status.success() {
        return Err(format!("tar could not unpack {}", archive.display()));
    }
    Ok(())
}

fn find_binary_recursive(dir: &Path) -> Option<PathBuf> {
    let want = if cfg!(windows) {
        "9router.rs.exe"
    } else {
        "9router.rs"
    };
    fn walk(dir: &Path, want: &str) -> Option<PathBuf> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = walk(&path, want) {
                    return Some(found);
                }
            } else if path.file_name().and_then(|n| n.to_str()) == Some(want) {
                return Some(path);
            }
        }
        None
    }
    walk(dir, want)
}

/// Download, verify and extract `tag` into `work_dir`, returning the staged binary.
pub async fn stage(
    client: &reqwest::Client,
    tag: &str,
    work_dir: &Path,
) -> Result<PathBuf, String> {
    let target =
        release_target().ok_or_else(|| "no release archive for this platform".to_string())?;
    let archive = archive_name(tag, &target);
    let base = format!("https://github.com/{}/releases/download/{tag}", repo());
    std::fs::create_dir_all(work_dir).map_err(|e| format!("cannot create work dir: {e}"))?;

    let archive_path = work_dir.join(&archive);
    let bytes = download(client, &format!("{base}/{archive}"), &archive_path).await?;

    // Checksums are best-effort: a release without SHA256SUMS.txt still installs, but a
    // published checksum that does not match aborts before anything is replaced.
    let sums_path = work_dir.join("SHA256SUMS.txt");
    if download(client, &format!("{base}/SHA256SUMS.txt"), &sums_path)
        .await
        .is_ok()
    {
        let sums = std::fs::read_to_string(&sums_path).unwrap_or_default();
        match read_expected_sum(&sums, &archive) {
            Some(expected) => {
                let actual = hex_sha256(&bytes);
                if actual != expected {
                    return Err(format!(
                        "checksum mismatch for {archive}: expected {expected}, got {actual}"
                    ));
                }
            }
            None => tracing::warn!(archive, "SHA256SUMS.txt lists no entry for the archive"),
        }
    }

    let extract_dir = work_dir.join("extract");
    extract(&archive_path, &extract_dir)?;
    find_binary_recursive(&extract_dir)
        .ok_or_else(|| format!("{archive} contains no 9router.rs binary"))
}

/// Swap the running executable for `staged`. Windows cannot replace a running image,
/// so the old file is renamed aside first (`install.ps1` does the same).
pub fn replace_binary(staged: &Path, current: &Path) -> Result<(), String> {
    let old = current.with_extension(if cfg!(windows) { "exe.old" } else { "old" });
    let _ = std::fs::remove_file(&old);
    std::fs::rename(current, &old).map_err(|e| {
        format!(
            "cannot replace running {} ({}); stop other instances and retry",
            current.display(),
            e
        )
    })?;
    if let Err(e) = std::fs::copy(staged, current) {
        let _ = std::fs::rename(&old, current);
        return Err(format!("cannot install new binary: {e}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(current) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(current, perms);
        }
    }
    let _ = std::fs::remove_file(&old);
    Ok(())
}

/// Environment the relaunched child gets, so it does not re-run the update.
fn relaunch_env() -> Vec<(String, String)> {
    vec![("NINEROUTER_UPDATED".to_string(), "1".to_string())]
}

/// Spawn the freshly installed binary detached with the server's own arguments.
pub fn relaunch(current: &Path) -> Result<(), String> {
    let mut cmd = std::process::Command::new(current);
    for arg in std::env::args().skip(1) {
        if arg == "--skip-update" {
            continue;
        }
        cmd.arg(arg);
    }
    cmd.arg("--skip-update");
    for (k, v) in relaunch_env() {
        cmd.env(k, v);
    }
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

/// User-facing check result.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheck {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub has_update: bool,
}

/// `None` when automatic checks are disabled for this process.
pub fn checks_disabled() -> bool {
    std::env::var("NINEROUTER_DISABLE_UPDATE_CHECK")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        || std::env::var("NINEROUTER_UPDATED").is_ok()
}

/// Build a client suitable for release downloads (no proxying from provider config).
pub fn build_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))
}

/// Run the full self-update. Returns `(updated, from, to)`.
pub async fn run(force: bool) -> Result<(bool, String, String), String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let client = build_client()?;
    let tag = latest_tag(&client)
        .await
        .ok_or_else(|| "could not resolve the latest release".to_string())?;
    if !force && compare_semver(&tag, &current) <= 0 {
        return Ok((false, current, tag));
    }
    let current_exe = std::env::current_exe().map_err(|e| format!("cannot locate binary: {e}"))?;
    let work_dir = std::env::temp_dir().join(format!("ninerouter-update-{}", std::process::id()));
    let staged = stage(&client, &tag, &work_dir).await?;
    replace_binary(&staged, &current_exe)?;
    let _ = std::fs::remove_dir_all(&work_dir);
    Ok((true, current, tag))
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
    }

    #[test]
    fn hex_digest_matches_known_vector() {
        assert_eq!(
            hex_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
