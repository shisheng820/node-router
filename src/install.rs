use crate::{semver::Version, sha256};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
};

pub const DEFAULT_MIRROR: &str = "https://nodejs.org/dist";

#[cfg(target_arch = "aarch64")]
pub const WIN_ARCH: &str = "arm64";
#[cfg(target_arch = "x86_64")]
pub const WIN_ARCH: &str = "x64";
#[cfg(target_arch = "x86")]
pub const WIN_ARCH: &str = "x86";
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64", target_arch = "x86")))]
compile_error!("node-router supports Windows x86_64, aarch64, and x86 only");

pub fn target_zip_key() -> &'static str {
    match WIN_ARCH {
        "arm64" => "win-arm64-zip",
        "x86" => "win-x86-zip",
        _ => "win-x64-zip",
    }
}

pub fn mirror_url() -> io::Result<String> {
    let raw = match env::var("NODE_ROUTE_MIRROR") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
        _ => DEFAULT_MIRROR.to_owned(),
    };
    if !raw.starts_with("https://") && !raw.starts_with("http://") {
        return Err(io::Error::other(format!(
            "NODE_ROUTE_MIRROR must start with https:// or http:// (got {raw:?})"
        )));
    }
    Ok(raw.trim_end_matches('/').to_owned())
}

pub fn system_tool(name: &str) -> io::Result<PathBuf> {
    let sys_root = PathBuf::from(env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()));
    if !sys_root.is_absolute() {
        return Err(io::Error::other("SystemRoot must be an absolute path"));
    }
    Ok(sys_root.join("System32").join(name))
}

pub fn fetch_bytes(url: &str, max_time_secs: u32) -> io::Result<Vec<u8>> {
    let curl = system_tool("curl.exe")?;
    let max_time = max_time_secs.to_string();
    let output = Command::new(&curl)
        .args([
            "-q",
            "-fsSL",
            "--retry",
            "2",
            "--connect-timeout",
            "15",
            "--max-time",
            &max_time,
            "--",
            url,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| io::Error::other(format!("failed to run {}: {err}", curl.display())))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        return Err(io::Error::other(format!(
            "failed to fetch {url}: {}",
            if msg.is_empty() {
                format!("curl exited with {}", output.status)
            } else {
                msg.to_owned()
            }
        )));
    }
    Ok(output.stdout)
}

fn download_file(url: &str, dest: &Path) -> io::Result<()> {
    let curl = system_tool("curl.exe")?;
    let status = Command::new(&curl)
        .args([
            "-q",
            "-fSL",
            "--retry",
            "2",
            "--connect-timeout",
            "15",
            "--max-time",
            "600",
            "-o",
        ])
        .arg(dest)
        .args(["--", url])
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr()))
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| io::Error::other(format!("failed to run {}: {err}", curl.display())))?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "failed to download {url} (curl exited with {status})"
        )));
    }
    Ok(())
}

fn extract_zip(zip_path: &Path, dest_dir: &Path) -> io::Result<()> {
    let tar = system_tool("tar.exe")?;
    let status = Command::new(&tar)
        .arg("-xf")
        .arg(zip_path)
        .arg("-C")
        .arg(dest_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr()))
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| io::Error::other(format!("failed to run {}: {err}", tar.display())))?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "failed to extract {} (tar exited with {status})",
            zip_path.display()
        )));
    }
    Ok(())
}

pub fn parse_shasum(text: &str, filename: &str) -> io::Result<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let name = name.strip_prefix('*').unwrap_or(name);
        if name == filename {
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(io::Error::other(format!(
                    "invalid SHA-256 hash for {filename} in SHASUMS256.txt"
                )));
            }
            return Ok(hash.to_ascii_lowercase());
        }
    }
    Err(io::Error::other(format!(
        "{filename} not found in SHASUMS256.txt"
    )))
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn sdk_dir(root: &Path, version: &Version) -> PathBuf {
    root.join("versions").join(format!("v{version}"))
}

pub fn install_version(root: &Path, version: &Version) -> io::Result<PathBuf> {
    let versions_dir = root.join("versions");
    let locks_dir = root.join("locks");
    fs::create_dir_all(&versions_dir)?;
    fs::create_dir_all(&locks_dir)?;

    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks_dir.join(format!("v{version}.lock")))?;
    lock.lock()?;

    let final_dir = sdk_dir(root, version);
    if final_dir.join("node.exe").is_file() {
        return Ok(final_dir);
    }

    let mirror = mirror_url()?;
    let stem = format!("node-v{version}-win-{WIN_ARCH}");
    let archive_name = format!("{stem}.zip");
    let base_url = format!("{mirror}/v{version}");

    let shasums_bytes = fetch_bytes(&format!("{base_url}/SHASUMS256.txt"), 30)?;
    let shasums_text = String::from_utf8(shasums_bytes)
        .map_err(|err| io::Error::other(format!("invalid UTF-8 in SHASUMS256.txt: {err}")))?;
    let expected_sha = parse_shasum(&shasums_text, &archive_name)?;

    let staging = TempDirGuard(versions_dir.join(format!(".tmp-v{version}-{}", process::id())));
    if staging.0.exists() {
        fs::remove_dir_all(&staging.0)?;
    }
    fs::create_dir_all(&staging.0)?;

    let zip_path = staging.0.join(&archive_name);
    eprintln!("node-router: downloading Node.js v{version} ({WIN_ARCH}) from {mirror}...");
    download_file(&format!("{base_url}/{archive_name}"), &zip_path)?;

    eprintln!("node-router: verifying SHA-256...");
    let actual_sha = sha256::hash_file(&zip_path)?;
    if actual_sha != expected_sha {
        return Err(io::Error::other(format!(
            "SHA-256 mismatch for {archive_name}: expected {expected_sha}, got {actual_sha}"
        )));
    }

    eprintln!("node-router: extracting Node.js v{version}...");
    extract_zip(&zip_path, &staging.0)?;

    let extracted_dir = staging.0.join(&stem);
    if !extracted_dir.join("node.exe").is_file() {
        return Err(io::Error::other(format!(
            "extracted archive is missing {stem}\\node.exe"
        )));
    }

    if final_dir.exists() {
        fs::remove_dir_all(&final_dir)?;
    }
    fs::rename(&extracted_dir, &final_dir).map_err(|err| {
        io::Error::other(format!(
            "failed to move extracted Node.js v{version} into {}: {err}",
            final_dir.display()
        ))
    })?;

    eprintln!(
        "node-router: installed Node.js v{version} -> {}",
        final_dir.display()
    );
    Ok(final_dir)
}

pub fn uninstall_version(root: &Path, version: &Version) -> io::Result<()> {
    let dir = sdk_dir(root, version);
    if !dir.exists() {
        return Err(io::Error::other(format!(
            "Node.js v{version} is not installed in {}",
            root.join("versions").display()
        )));
    }
    let locks_dir = root.join("locks");
    fs::create_dir_all(&locks_dir)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks_dir.join(format!("v{version}.lock")))?;
    lock.lock()?;
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|err| {
            io::Error::other(format!(
                "failed to remove {} (is node.exe still running?): {err}",
                dir.display()
            ))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shasums_file() {
        let sample = "\
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  node-v22.22.2-win-x64.zip
fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210 *node-v22.22.2-win-arm64.zip
";
        assert_eq!(
            parse_shasum(sample, "node-v22.22.2-win-x64.zip").unwrap(),
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
        assert_eq!(
            parse_shasum(sample, "node-v22.22.2-win-arm64.zip").unwrap(),
            "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
        );
        assert!(parse_shasum(sample, "missing.zip").is_err());
    }
}
