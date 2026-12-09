use crate::{semver::Version, sha256};
use serde::{Deserialize, Serialize};
use std::{
    env, fs, io,
    os::windows::fs::MetadataExt,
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

pub fn allow_insecure_http() -> bool {
    env::var("NODE_ROUTE_ALLOW_INSECURE_HTTP").is_ok_and(|v| v.trim() == "1")
}

pub fn validate_mirror_url(raw: &str, allow_http: bool) -> io::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_MIRROR.to_owned());
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(io::Error::other(
            "NODE_ROUTE_MIRROR must not contain whitespace or control characters",
        ));
    }
    let (scheme, rest) = trimmed.split_once("://").ok_or_else(|| {
        io::Error::other(format!(
            "NODE_ROUTE_MIRROR must start with https:// (got {trimmed:?})"
        ))
    })?;
    let scheme_lower = scheme.to_ascii_lowercase();
    match scheme_lower.as_str() {
        "https" => {}
        "http" => {
            if !allow_http {
                return Err(io::Error::other(
                    "NODE_ROUTE_MIRROR must use https://; set NODE_ROUTE_ALLOW_INSECURE_HTTP=1 only if you explicitly trust plain HTTP",
                ));
            }
        }
        _ => {
            return Err(io::Error::other(format!(
                "NODE_ROUTE_MIRROR must use https:// (unsupported scheme {scheme:?})"
            )));
        }
    }
    if rest.contains('?') || rest.contains('#') || rest.contains('\\') {
        return Err(io::Error::other(
            "NODE_ROUTE_MIRROR must not contain query (?), fragment (#), or backslash (\\)",
        ));
    }
    let (authority, path_suffix) = match rest.split_once('/') {
        Some((auth, path)) => (auth, Some(path)),
        None => (rest, None),
    };
    if authority.contains('@') {
        return Err(io::Error::other(
            "NODE_ROUTE_MIRROR must not embed userinfo credentials (user:pass@)",
        ));
    }
    let (host, port_opt) = if let Some(after_open) = authority.strip_prefix('[') {
        // IPv6 literal, e.g. [::1] or [::1]:8080
        let Some((ipv6_host, after_close)) = after_open.split_once(']') else {
            return Err(io::Error::other(
                "NODE_ROUTE_MIRROR has an unclosed IPv6 host bracket",
            ));
        };
        let port = if after_close.is_empty() {
            None
        } else if let Some(p) = after_close.strip_prefix(':') {
            Some(p)
        } else {
            return Err(io::Error::other(
                "NODE_ROUTE_MIRROR has invalid characters after IPv6 host",
            ));
        };
        (ipv6_host, port)
    } else if let Some((h, p)) = authority.split_once(':') {
        if p.contains(':') {
            return Err(io::Error::other(
                "NODE_ROUTE_MIRROR has an invalid host:port authority",
            ));
        }
        (h, Some(p))
    } else {
        (authority, None)
    };
    if host.is_empty() {
        return Err(io::Error::other(
            "NODE_ROUTE_MIRROR must include a non-empty host",
        ));
    }
    if let Some(port_str) = port_opt {
        let port: u16 = port_str.parse().map_err(|_| {
            io::Error::other(format!("NODE_ROUTE_MIRROR has invalid port {port_str:?}"))
        })?;
        if port == 0 {
            return Err(io::Error::other("NODE_ROUTE_MIRROR port must be 1..=65535"));
        }
    }
    let authority_lower = authority.to_ascii_lowercase();
    let trimmed_path = path_suffix.map(|p| p.trim_end_matches('/')).unwrap_or("");
    if trimmed_path.is_empty() {
        Ok(format!("{scheme_lower}://{authority_lower}"))
    } else {
        Ok(format!("{scheme_lower}://{authority_lower}/{trimmed_path}"))
    }
}

pub fn mirror_url() -> io::Result<String> {
    let raw = env::var("NODE_ROUTE_MIRROR").unwrap_or_default();
    validate_mirror_url(&raw, allow_insecure_http())
}

/// Official `https://nodejs.org/dist` is the default trust anchor for `SHASUMS256.txt`
/// even when the archive itself is downloaded from a third-party mirror, so a mirror
/// cannot silently tamper with both the zip and its checksum manifest.
pub fn resolve_shasum_origin(mirror: &str, trust_mirror_shasum: bool) -> String {
    if trust_mirror_shasum {
        mirror.to_owned()
    } else {
        DEFAULT_MIRROR.to_owned()
    }
}

fn shasum_origin(mirror: &str) -> (String, bool) {
    let trust_mirror = env::var("NODE_ROUTE_SHASUM_FROM_MIRROR").is_ok_and(|v| v.trim() == "1");
    (resolve_shasum_origin(mirror, trust_mirror), trust_mirror)
}

pub fn system_tool(name: &str) -> io::Result<PathBuf> {
    let sys_root = PathBuf::from(env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()));
    if !sys_root.is_absolute() {
        return Err(io::Error::other("SystemRoot must be an absolute path"));
    }
    Ok(sys_root.join("System32").join(name))
}

fn proto_spec(allow_http: bool) -> &'static str {
    if allow_http { "=http,https" } else { "=https" }
}

fn fetch_curl_args(url: &str, max_time: &str, proto: &'static str) -> Vec<String> {
    vec![
        "-q".into(),
        "-g".into(),
        "-fsSL".into(),
        "--compressed".into(),
        "--proto".into(),
        proto.into(),
        "--proto-redir".into(),
        proto.into(),
        "--retry".into(),
        "2".into(),
        "--connect-timeout".into(),
        "15".into(),
        "--max-time".into(),
        max_time.into(),
        "--".into(),
        url.into(),
    ]
}

pub fn fetch_bytes(url: &str, max_time_secs: u32, allow_http: bool) -> io::Result<Vec<u8>> {
    let curl = system_tool("curl.exe")?;
    let max_time = max_time_secs.to_string();
    let proto = proto_spec(allow_http);
    let args = fetch_curl_args(url, &max_time, proto);
    let output = Command::new(&curl)
        .args(&args)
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

fn download_file(url: &str, dest: &Path, allow_http: bool) -> io::Result<()> {
    let curl = system_tool("curl.exe")?;
    let proto = proto_spec(allow_http);
    let status = Command::new(&curl)
        .args([
            "-q",
            "-g",
            "-fSL",
            "--proto",
            proto,
            "--proto-redir",
            proto,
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
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut matched: Option<String> = None;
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
            if parts.next().is_some() {
                return Err(io::Error::other(format!(
                    "malformed line for {filename} in SHASUMS256.txt"
                )));
            }
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(io::Error::other(format!(
                    "invalid SHA-256 hash for {filename} in SHASUMS256.txt"
                )));
            }
            let lower = hash.to_ascii_lowercase();
            if let Some(prev) = &matched {
                if *prev != lower {
                    return Err(io::Error::other(format!(
                        "conflicting duplicate SHA-256 entries for {filename} in SHASUMS256.txt"
                    )));
                }
            } else {
                matched = Some(lower);
            }
        }
    }
    matched.ok_or_else(|| io::Error::other(format!("{filename} not found in SHASUMS256.txt")))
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

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

fn validate_managed_directory(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "managed storage must be a regular directory: {}",
            path.display()
        )))
    }
}

pub fn create_managed_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => validate_managed_directory(path),
        Err(err) => Err(err),
    }
}

pub const INSTALL_RECEIPT_FILE: &str = ".node-router-install.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallReceipt {
    pub version: String,
    pub arch: String,
    pub archive: String,
    pub sha256: String,
    pub shasum_origin: String,
    pub verified_by_official: bool,
}

fn validate_regular_file(path: &Path, label: &str) -> io::Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            io::Error::new(io::ErrorKind::NotFound, format!("missing {label}"))
        } else {
            io::Error::other(format!("failed to inspect {label}: {err}"))
        }
    })?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(format!("non-regular {label}")));
    }
    Ok(())
}

/// Validate that `dir` is a regular (non-reparse-point) SDK directory containing
/// regular `node.exe`, `npm-cli.js`, and `npx-cli.js` files.
pub fn validate_sdk_dir(dir: &Path) -> io::Result<()> {
    validate_managed_directory(dir)?;
    validate_regular_file(&dir.join("node.exe"), "node.exe")?;
    validate_regular_file(
        &dir.join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js"),
        r"node_modules\npm\bin\npm-cli.js",
    )?;
    validate_regular_file(
        &dir.join("node_modules")
            .join("npm")
            .join("bin")
            .join("npx-cli.js"),
        r"node_modules\npm\bin\npx-cli.js",
    )?;
    Ok(())
}

pub fn is_valid_sdk_dir(dir: &Path) -> bool {
    validate_sdk_dir(dir).is_ok()
}

pub fn write_install_receipt(dir: &Path, receipt: &InstallReceipt) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(receipt)
        .map_err(|err| io::Error::other(format!("failed to serialize install receipt: {err}")))?;
    let mut data = json;
    data.push(b'\n');
    crate::win::write_config_atomic(&dir.join(INSTALL_RECEIPT_FILE), &data)
}

pub fn read_install_receipt(dir: &Path) -> io::Result<Option<InstallReceipt>> {
    let path = dir.join(INSTALL_RECEIPT_FILE);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(format!(
            "non-regular install receipt at {}",
            path.display()
        )));
    }
    let bytes = fs::read(&path)?;
    let receipt: InstallReceipt = serde_json::from_slice(&bytes).map_err(|err| {
        io::Error::other(format!(
            "invalid install receipt at {}: {err}",
            path.display()
        ))
    })?;
    Ok(Some(receipt))
}

#[cfg(test)]
pub fn write_fake_sdk(dir: &Path) {
    let npm_bin = dir.join("node_modules").join("npm").join("bin");
    fs::create_dir_all(&npm_bin).unwrap();
    fs::write(dir.join("node.exe"), b"MZ").unwrap();
    fs::write(npm_bin.join("npm-cli.js"), b"// npm").unwrap();
    fs::write(npm_bin.join("npx-cli.js"), b"// npx").unwrap();
}

fn create_staging(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let pid = process::id();
    for attempt in 0..64u32 {
        let staging = parent.join(format!("{name}-{pid}-{attempt}"));
        match fs::create_dir(&staging) {
            Ok(()) => return Ok(staging),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::other(format!(
        "no free staging directory in {}",
        parent.display()
    )))
}

fn cleanup_stale_install_staging(versions_dir: &Path, version: &Version) -> usize {
    let prefixes = [format!(".t-v{version}-"), format!(".tmp-v{version}-")];
    let mut cleaned = 0;
    let Ok(entries) = fs::read_dir(versions_dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !prefixes.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let path = entry.path();
        if validate_managed_directory(&path).is_ok() && fs::remove_dir_all(&path).is_ok() {
            cleaned += 1;
        }
    }
    cleaned
}

pub fn list_stale_staging_dirs(root: &Path) -> Vec<PathBuf> {
    let versions_dir = root.join("versions");
    let Ok(entries) = fs::read_dir(&versions_dir) else {
        return Vec::new();
    };
    let mut stale = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with(".t-v")
            || name.starts_with(".tmp-v")
            || name.starts_with(".u-v")
            || name.starts_with(".uninstall-v")
        {
            stale.push(entry.path());
        }
    }
    stale.sort();
    stale
}

#[derive(Debug, Clone)]
pub struct InstallResult {
    pub dir: PathBuf,
    pub already_installed: bool,
}

pub fn install_version(root: &Path, version: &Version) -> io::Result<PathBuf> {
    install_version_with_status(root, version).map(|res| res.dir)
}

pub fn install_version_with_status(root: &Path, version: &Version) -> io::Result<InstallResult> {
    let versions_dir = root.join("versions");
    let locks_dir = root.join("locks");
    fs::create_dir_all(root)?;
    create_managed_directory(&versions_dir)?;
    create_managed_directory(&locks_dir)?;

    let _lock = crate::win::open_lock(&locks_dir.join(format!("v{version}.lock")))?;

    let final_dir = sdk_dir(root, version);
    if is_valid_sdk_dir(&final_dir) {
        return Ok(InstallResult {
            dir: final_dir,
            already_installed: true,
        });
    }
    match fs::symlink_metadata(&final_dir) {
        Ok(_) => {
            let detail = validate_sdk_dir(&final_dir)
                .err()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default();
            return Err(io::Error::other(format!(
                "refusing to replace incomplete Node.js SDK at {}{detail}; move it aside or remove it and retry",
                final_dir.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    // Safe to clean any leftover interrupted staging dirs for this version while holding its lock.
    cleanup_stale_install_staging(&versions_dir, version);

    let allow_http = allow_insecure_http();
    let mirror = mirror_url()?;
    let (shasum_base, using_mirror_shasum) = shasum_origin(&mirror);
    let stem = format!("node-v{version}-win-{WIN_ARCH}");
    let archive_name = format!("{stem}.zip");
    let download_base = format!("{mirror}/v{version}");
    let shasum_url = format!("{shasum_base}/v{version}/SHASUMS256.txt");
    // Official nodejs.org checksum fetches are always strictly HTTPS even if HTTP mirror is enabled
    let shasum_allow_http = using_mirror_shasum && allow_http;

    if using_mirror_shasum && mirror != DEFAULT_MIRROR {
        eprintln!(
            "node-router: warning: using mirror SHASUMS256.txt from {shasum_base} (NODE_ROUTE_SHASUM_FROM_MIRROR=1)"
        );
    }
    let shasums_bytes = fetch_bytes(&shasum_url, 30, shasum_allow_http).map_err(|err| {
        if !using_mirror_shasum && mirror != DEFAULT_MIRROR {
            io::Error::other(format!(
                "{err} (official checksum verification requires access to {DEFAULT_MIRROR}; for air-gapped mirrors set NODE_ROUTE_SHASUM_FROM_MIRROR=1)"
            ))
        } else {
            err
        }
    })?;
    let shasums_text = String::from_utf8(shasums_bytes)
        .map_err(|err| io::Error::other(format!("invalid UTF-8 in SHASUMS256.txt: {err}")))?;
    let expected_sha = parse_shasum(&shasums_text, &archive_name)?;

    let staging = TempDirGuard(create_staging(&versions_dir, &format!(".t-v{version}"))?);

    let zip_path = staging.0.join(&archive_name);
    eprintln!("node-router: downloading Node.js v{version} ({WIN_ARCH}) from {mirror}...");
    download_file(
        &format!("{download_base}/{archive_name}"),
        &zip_path,
        allow_http,
    )?;

    eprintln!("node-router: verifying SHA-256 against {shasum_base}...");
    let actual_sha = sha256::hash_file(&zip_path)?;
    if actual_sha != expected_sha {
        return Err(io::Error::other(format!(
            "SHA-256 mismatch for {archive_name}: expected {expected_sha}, got {actual_sha}"
        )));
    }

    eprintln!("node-router: extracting Node.js v{version}...");
    extract_zip(&zip_path, &staging.0)?;

    let extracted_dir = staging.0.join(&stem);
    validate_sdk_dir(&extracted_dir).map_err(|err| {
        io::Error::other(format!(
            "extracted archive is incomplete or invalid ({stem}): {err}"
        ))
    })?;

    let receipt = InstallReceipt {
        version: version.to_string(),
        arch: WIN_ARCH.to_owned(),
        archive: archive_name.clone(),
        sha256: actual_sha,
        shasum_origin: shasum_base.clone(),
        verified_by_official: !using_mirror_shasum || shasum_base == DEFAULT_MIRROR,
    };
    write_install_receipt(&extracted_dir, &receipt)?;

    crate::win::rename_with_retry(&extracted_dir, &final_dir).map_err(|err| {
        io::Error::other(format!(
            "failed to move extracted Node.js v{version} into {}: {err}",
            final_dir.display()
        ))
    })?;

    eprintln!(
        "node-router: installed Node.js v{version} -> {}",
        final_dir.display()
    );
    Ok(InstallResult {
        dir: final_dir,
        already_installed: false,
    })
}

pub fn uninstall_version(root: &Path, version: &Version) -> io::Result<()> {
    let versions_dir = root.join("versions");
    let not_installed = || {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "Node.js v{version} is not installed in {}",
                versions_dir.display()
            ),
        )
    };
    validate_managed_directory(&versions_dir).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            not_installed()
        } else {
            err
        }
    })?;
    let dir = sdk_dir(root, version);
    // Avoid creating a lock file for a non-existent version before checking presence.
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(not_installed()),
        Err(err) => {
            return Err(io::Error::other(format!(
                "failed to inspect {}: {err}",
                dir.display()
            )));
        }
    }
    let locks_dir = root.join("locks");
    create_managed_directory(&locks_dir)?;
    let _lock = crate::win::open_lock(&locks_dir.join(format!("v{version}.lock")))?;
    let meta = fs::symlink_metadata(&dir).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            not_installed()
        } else {
            io::Error::other(format!("failed to inspect {}: {err}", dir.display()))
        }
    })?;
    if !crate::is_directory_entry(&meta) {
        return Err(io::Error::other(format!(
            "refusing to uninstall {}: expected an SDK directory",
            dir.display()
        )));
    }

    // Remove the version from the index before any recursive deletion.
    let staging = create_staging(&versions_dir, &format!(".u-v{version}"))?;
    let retired = staging.join("sdk");
    if let Err(err) = fs::rename(&dir, &retired) {
        let _ = fs::remove_dir(&staging);
        return Err(io::Error::other(format!(
            "failed to move {} out of the installed versions (is Node running?): {err}",
            dir.display()
        )));
    }

    let cleanup = if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        fs::remove_dir(&retired).and_then(|()| fs::remove_dir(&staging))
    } else {
        fs::remove_dir_all(&staging)
    };
    if let Err(err) = cleanup {
        eprintln!(
            "node-router: warning: Node.js v{version} is no longer selectable; remove the remaining files at {} after closing processes using them: {err}",
            staging.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn uninstall_preserves_files_on_rename_failure() {
        let root = TempDirGuard(
            env::temp_dir().join(format!("node-router-test-uninstall-{}", process::id())),
        );
        let version = Version::new(22, 22, 2);
        let sdk = sdk_dir(&root.0, &version);
        fs::create_dir_all(&sdk).unwrap();
        fs::write(sdk.join("node.exe"), b"test runtime").unwrap();
        fs::write(sdk.join("a-required.txt"), b"test dependency").unwrap();

        let busy = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS opens a directory handle.
            .open(&sdk)
            .unwrap();
        assert!(uninstall_version(&root.0, &version).is_err());
        assert!(sdk.join("node.exe").is_file());
        assert!(sdk.join("a-required.txt").is_file());
        drop(busy);

        uninstall_version(&root.0, &version).unwrap();
        assert!(!sdk.exists());
        assert_eq!(fs::read_dir(root.0.join("versions")).unwrap().count(), 0);
    }

    #[test]
    fn uninstall_missing_version_does_not_create_lock_file() {
        let root = TempDirGuard(
            env::temp_dir().join(format!("node-router-test-uninstall-miss-{}", process::id())),
        );
        fs::create_dir_all(root.0.join("versions")).unwrap();
        let missing = Version::new(99, 99, 99);
        let err = uninstall_version(&root.0, &missing).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!root.0.join("locks").join("v99.99.99.lock").exists());
    }

    #[test]
    fn install_does_not_replace_an_incomplete_sdk_directory() {
        let root = TempDirGuard(
            env::temp_dir().join(format!("node-router-test-incomplete-sdk-{}", process::id())),
        );
        let version = Version::new(22, 22, 2);
        let sdk = sdk_dir(&root.0, &version);
        fs::create_dir_all(&sdk).unwrap();
        let marker = sdk.join("retained.txt");
        fs::write(&marker, b"retained").unwrap();

        let err = install_version(&root.0, &version).unwrap_err();
        assert!(err.to_string().contains("incomplete Node.js SDK"), "{err}");
        assert_eq!(fs::read(marker).unwrap(), b"retained");
    }

    #[test]
    fn managed_storage_rejects_directory_links() {
        let root = TempDirGuard(
            env::temp_dir().join(format!("node-router-test-storage-link-{}", process::id())),
        );
        let version = Version::new(22, 22, 2);
        let target = root.0.join("other");
        let versions = root.0.join("versions");
        fs::create_dir_all(&target).unwrap();
        match std::os::windows::fs::symlink_dir(&target, &versions) {
            Err(err) if err.raw_os_error() == Some(1314) => return,
            result => result.unwrap(),
        }
        let fixture = target.join(format!("v{version}"));
        fs::create_dir(&fixture).unwrap();
        let marker = fixture.join("node.exe");
        fs::write(&marker, b"retained").unwrap();

        assert!(
            install_version(&root.0, &version)
                .unwrap_err()
                .to_string()
                .contains("managed storage")
        );
        assert!(
            uninstall_version(&root.0, &version)
                .unwrap_err()
                .to_string()
                .contains("managed storage")
        );
        assert_eq!(fs::read(marker).unwrap(), b"retained");
    }

    #[test]
    fn parses_shasums_file() {
        let sample = "\u{feff}\
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  node-v22.22.2-win-x64.zip\r\n\
FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210 *node-v22.22.2-win-arm64.zip\r\n\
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

        // Reject trailing tokens
        let trailing = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  node-v22.22.2-win-x64.zip  extra\n";
        assert!(parse_shasum(trailing, "node-v22.22.2-win-x64.zip").is_err());

        // Reject conflicting duplicate entries
        let dup_conflict = "\
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  node-v22.22.2-win-x64.zip\n\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  node-v22.22.2-win-x64.zip\n";
        assert!(parse_shasum(dup_conflict, "node-v22.22.2-win-x64.zip").is_err());
    }

    #[test]
    fn mirror_url_enforces_https_and_separates_shasum_trust() {
        assert_eq!(validate_mirror_url("", false).unwrap(), DEFAULT_MIRROR);
        assert_eq!(
            validate_mirror_url("https://npmmirror.com/mirrors/node/", false).unwrap(),
            "https://npmmirror.com/mirrors/node"
        );
        // Case-insensitive scheme and host normalized to lowercase
        assert_eq!(
            validate_mirror_url("HTTPS://NODEJS.ORG/dist/", false).unwrap(),
            DEFAULT_MIRROR
        );
        assert_eq!(
            validate_mirror_url("HTTP://127.0.0.1:8080/", true).unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            validate_mirror_url("http://[::1]:8080/dist", true).unwrap(),
            "http://[::1]:8080/dist"
        );
        // Plain HTTP rejected unless opted in
        assert!(validate_mirror_url("http://127.0.0.1:8080", false).is_err());
        assert!(validate_mirror_url("HTTP://127.0.0.1:8080", false).is_err());
        // Reject non-http(s), empty host, bad ports, IPv6 junk, backslash, query, fragment, whitespace, and credentials
        for bad in [
            "file:///C:/temp",
            "https://",
            "https:///dist",
            "https://:8080/dist",
            "https://nodejs.org:0/dist",
            "https://nodejs.org:notaport/dist",
            "https://nodejs.org:99999/dist",
            "https://[]/dist",
            "https://[::1/dist",
            "https://[::1]garbage/dist",
            "https://nodejs.org\\dist",
            "https://nodejs.org/dist?token=abc",
            "https://nodejs.org/dist#frag",
            "https://user:secret@nodejs.org/dist",
            "https://nodejs.org/my dist",
        ] {
            assert!(
                validate_mirror_url(bad, true).is_err(),
                "expected error for {bad:?}"
            );
        }

        // Checksums default to official nodejs.org even when mirror is third-party
        assert_eq!(
            resolve_shasum_origin("https://npmmirror.com/mirrors/node", false),
            DEFAULT_MIRROR
        );
        assert_eq!(
            resolve_shasum_origin("https://npmmirror.com/mirrors/node", true),
            "https://npmmirror.com/mirrors/node"
        );
        assert_eq!(proto_spec(false), "=https");
        assert_eq!(proto_spec(true), "=http,https");
        let curl_args = fetch_curl_args("https://nodejs.org/dist/index.json", "30", "=https");
        assert_eq!(curl_args[0], "-q");
        assert!(curl_args.contains(&"--compressed".to_owned()));
    }

    #[test]
    fn create_staging_retries_on_collision_and_cleans_stale_version_dirs() {
        let root = TempDirGuard(
            env::temp_dir().join(format!("node-router-test-staging-{}", process::id())),
        );
        let versions = root.0.join("versions");
        fs::create_dir_all(&versions).unwrap();

        let s1 = create_staging(&versions, ".t-v22.22.2").unwrap();
        let s2 = create_staging(&versions, ".t-v22.22.2").unwrap();
        assert_ne!(s1, s2);
        assert!(s1.is_dir() && s2.is_dir());

        let legacy_tmp = versions.join(".tmp-v22.22.2-999-12345");
        let other_ver = versions.join(".t-v20.19.0-999-0");
        fs::create_dir(&legacy_tmp).unwrap();
        fs::create_dir(&other_ver).unwrap();

        assert_eq!(list_stale_staging_dirs(&root.0).len(), 4);
        let cleaned = cleanup_stale_install_staging(&versions, &Version::new(22, 22, 2));
        assert_eq!(cleaned, 3);
        assert!(!s1.exists() && !s2.exists() && !legacy_tmp.exists());
        assert!(other_ver.exists());
        assert_eq!(list_stale_staging_dirs(&root.0), vec![other_ver]);
    }

    #[test]
    fn validate_sdk_dir_requires_npm_and_npx_and_receipt_roundtrips() {
        let root = TempDirGuard(
            env::temp_dir().join(format!("node-router-test-sdk-valid-{}", process::id())),
        );
        let sdk = sdk_dir(&root.0, &Version::new(22, 23, 5));
        fs::create_dir_all(&sdk).unwrap();
        // Only node.exe without npm/npx must be treated as incomplete
        fs::write(sdk.join("node.exe"), b"MZ").unwrap();
        assert!(!is_valid_sdk_dir(&sdk));
        let err = validate_sdk_dir(&sdk).unwrap_err();
        assert!(err.to_string().contains("npm-cli.js"), "{err}");

        // install_version must refuse to reuse a node.exe-only incomplete directory
        let install_err = install_version(&root.0, &Version::new(22, 23, 5)).unwrap_err();
        assert!(
            install_err.to_string().contains("incomplete Node.js SDK"),
            "{install_err}"
        );

        // Complete SDK passes validation and receipt roundtrips cleanly
        write_fake_sdk(&sdk);
        assert!(is_valid_sdk_dir(&sdk));
        assert_eq!(read_install_receipt(&sdk).unwrap(), None);

        let receipt = InstallReceipt {
            version: "22.23.5".into(),
            arch: WIN_ARCH.into(),
            archive: format!("node-v22.23.5-win-{WIN_ARCH}.zip"),
            sha256: "a".repeat(64),
            shasum_origin: DEFAULT_MIRROR.into(),
            verified_by_official: true,
        };
        write_install_receipt(&sdk, &receipt).unwrap();
        assert_eq!(read_install_receipt(&sdk).unwrap(), Some(receipt));
    }
}
