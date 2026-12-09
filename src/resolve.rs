use crate::{
    install,
    semver::{Range, Version},
    win,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    env, fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LtsTarget {
    Any,
    Name(String),
    Offset(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Range(Range),
    Lts(LtsTarget),
    Latest,
}

#[derive(Debug, Clone)]
pub struct ResolvedSdk {
    pub version: Version,
    pub dir: PathBuf,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LtsField {
    Name(String),
    Bool(#[allow(dead_code)] bool),
}

#[derive(Deserialize)]
pub struct ReleaseEntry {
    pub version: String,
    #[serde(default)]
    lts: Option<LtsField>,
    #[serde(default)]
    files: Vec<String>,
}

impl ReleaseEntry {
    pub fn parsed_version(&self) -> Option<Version> {
        Version::parse(&self.version).ok()
    }

    pub fn lts_name(&self) -> Option<&str> {
        match &self.lts {
            Some(LtsField::Name(name)) if !name.is_empty() => Some(name.as_str()),
            _ => None,
        }
    }

    pub fn has_file(&self, key: &str) -> bool {
        self.files.iter().any(|f| f == key)
    }
}

pub fn parse_request(input: &str) -> io::Result<Request> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(io::Error::other("empty Node version request"));
    }
    if trimmed.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
        return Err(io::Error::other(format!(
            "Node version request must not contain newlines or control characters: {input:?}"
        )));
    }
    if trimmed.eq_ignore_ascii_case("node") || trimmed.eq_ignore_ascii_case("latest") {
        return Ok(Request::Latest);
    }
    if trimmed.len() > 4
        && trimmed
            .as_bytes()
            .get(..4)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"lts/"))
    {
        let rest = &trimmed[4..];
        if rest == "*" {
            return Ok(Request::Lts(LtsTarget::Any));
        }
        if let Some(offset_str) = rest.strip_prefix('-')
            && !offset_str.is_empty()
            && offset_str.bytes().all(|b| b.is_ascii_digit())
            && let Ok(offset) = offset_str.parse::<usize>()
            && offset > 0
        {
            return Ok(Request::Lts(LtsTarget::Offset(offset)));
        }
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Ok(Request::Lts(LtsTarget::Name(rest.to_ascii_lowercase())));
        }
        return Err(io::Error::other(format!(
            "invalid LTS specifier {trimmed:?}"
        )));
    }
    let range = Range::parse(trimmed).map_err(io::Error::other)?;
    Ok(Request::Range(range))
}

fn resolve_lts_codename(target: &LtsTarget, releases: &[ReleaseEntry]) -> Option<String> {
    match target {
        LtsTarget::Any => None,
        LtsTarget::Name(name) => Some(name.clone()),
        LtsTarget::Offset(offset) => {
            // Collect each distinct LTS codename with its highest release version,
            // then sort descending so offset=1 is the previous LTS line.
            let mut highest_by_line: HashMap<String, Version> = HashMap::new();
            for entry in releases {
                let Some(line) = entry.lts_name() else {
                    continue;
                };
                let Some(ver) = entry.parsed_version() else {
                    continue;
                };
                let key = line.to_ascii_lowercase();
                highest_by_line
                    .entry(key)
                    .and_modify(|cur| {
                        if ver > *cur {
                            *cur = ver.clone();
                        }
                    })
                    .or_insert(ver);
            }
            let mut lines: Vec<(String, Version)> = highest_by_line.into_iter().collect();
            lines.sort_by(|a, b| b.1.cmp(&a.1));
            lines.get(*offset).map(|(name, _)| name.clone())
        }
    }
}

pub fn matches_release(
    request: &Request,
    version: &Version,
    release: Option<&ReleaseEntry>,
    resolved_offset_name: Option<&str>,
) -> bool {
    match request {
        Request::Latest => !version.is_prerelease(),
        Request::Range(range) => range.satisfies(version),
        Request::Lts(target) => {
            let Some(lts_name) = release.and_then(ReleaseEntry::lts_name) else {
                return false;
            };
            match target {
                LtsTarget::Any => true,
                LtsTarget::Name(expected) => lts_name.eq_ignore_ascii_case(expected),
                LtsTarget::Offset(_) => {
                    resolved_offset_name.is_some_and(|name| lts_name.eq_ignore_ascii_case(name))
                }
            }
        }
    }
}

pub fn decode_version_file(bytes: &[u8], path: &Path) -> io::Result<String> {
    let text = if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        decode_utf16(rest, true, path)?
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        decode_utf16(rest, false, path)?
    } else {
        let rest = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        String::from_utf8(rest.to_vec()).map_err(|err| {
            io::Error::other(format!("invalid UTF-8 in {}: {err}", path.display()))
        })?
    };

    for line in text.lines() {
        let content = line.split('#').next().unwrap_or("").trim();
        if !content.is_empty() {
            return Ok(content.to_owned());
        }
    }
    Err(io::Error::other(format!(
        "no Node version specified in {}",
        path.display()
    )))
}

fn decode_utf16(bytes: &[u8], little_endian: bool, path: &Path) -> io::Result<String> {
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(io::Error::other(format!(
            "invalid UTF-16 byte length in {}",
            path.display()
        )));
    }
    let units: Vec<u16> = chunks
        .iter()
        .map(|&chunk| {
            if little_endian {
                u16::from_le_bytes(chunk)
            } else {
                u16::from_be_bytes(chunk)
            }
        })
        .collect();
    String::from_utf16(&units)
        .map_err(|err| io::Error::other(format!("invalid UTF-16 in {}: {err}", path.display())))
}

#[derive(Debug, Default)]
pub struct InstalledScan {
    pub installed: Vec<Version>,
    pub incomplete: Vec<(PathBuf, String)>,
}

pub fn list_installed_scan(root: &Path) -> io::Result<InstalledScan> {
    let versions_dir = root.join("versions");
    let entries = match fs::read_dir(&versions_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(InstalledScan::default()),
        Err(err) => {
            return Err(io::Error::other(format!(
                "failed to read {}: {err}",
                versions_dir.display()
            )));
        }
    };
    let mut installed = Vec::new();
    let mut incomplete = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(ver_str) = name.strip_prefix('v') else {
            continue;
        };
        let Ok(version) = Version::parse(ver_str) else {
            continue;
        };
        if name != format!("v{version}") {
            continue;
        }
        let path = entry.path();
        match install::validate_sdk_dir(&path) {
            Ok(()) => installed.push(version),
            Err(err) => incomplete.push((path, err.to_string())),
        }
    }
    installed.sort();
    incomplete.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(InstalledScan {
        installed,
        incomplete,
    })
}

pub fn list_installed(root: &Path) -> io::Result<Vec<Version>> {
    list_installed_scan(root).map(|scan| scan.installed)
}

pub fn cached_releases_age_days(root: &Path) -> Option<u64> {
    for path in cached_index_paths(root) {
        if let Ok(meta) = fs::metadata(&path)
            && let Ok(modified) = meta.modified()
            && let Ok(age) = SystemTime::now().duration_since(modified)
        {
            return Some(age.as_secs() / 86_400);
        }
    }
    None
}

fn cached_index_paths(root: &Path) -> Vec<PathBuf> {
    let mut paths = vec![root.join("node-releases.json")];
    if let Ok(exe) = env::current_exe() {
        let beside = exe.with_file_name("node-releases.json");
        if beside != paths[0] {
            paths.push(beside);
        }
    }
    paths
}

pub fn load_cached_releases(root: &Path) -> io::Result<Vec<ReleaseEntry>> {
    let paths = cached_index_paths(root);
    let mut last_err = None;
    for path in &paths {
        match fs::read(path) {
            Ok(data) => {
                return serde_json::from_slice(&data).map_err(|err| {
                    io::Error::other(format!("invalid JSON in {}: {err}", path.display()))
                });
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                last_err = Some(err);
                continue;
            }
            Err(err) => {
                return Err(io::Error::other(format!(
                    "failed to read {}: {err}",
                    path.display()
                )));
            }
        }
    }
    let detail = last_err
        .map(|e| format!(": {e}"))
        .unwrap_or_else(String::new);
    let mut msg =
        format!("LTS selection requires node-releases.json; run `node-router refresh`{detail}");
    if is_legacy_vfox_cache(root) {
        msg.push_str("\nhint: ");
        msg.push_str(&legacy_vfox_hint(root));
    }
    Err(io::Error::other(msg))
}

fn write_cached_releases(root: &Path, data: &[u8]) -> io::Result<()> {
    fs::create_dir_all(root)?;
    let locks_dir = root.join("locks");
    install::create_managed_directory(&locks_dir)?;
    let _lock = win::open_lock(&locks_dir.join("releases.lock"))?;
    win::write_config_atomic(&root.join("node-releases.json"), data)
}

pub fn latest_lts_release(releases: &[ReleaseEntry]) -> Option<&ReleaseEntry> {
    releases
        .iter()
        .filter_map(|r| {
            r.lts_name()?;
            let ver = r.parsed_version()?;
            Some((ver, r))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, r)| r)
}

/// Highest downloadable Windows stable release on the exact same `major` line.
pub fn latest_same_major_release(releases: &[ReleaseEntry], major: u64) -> Option<Version> {
    let target = install::target_zip_key();
    releases
        .iter()
        .filter_map(|entry| {
            if !entry.has_file(target) {
                return None;
            }
            let ver = entry.parsed_version()?;
            (!ver.is_prerelease() && ver.major == major).then_some(ver)
        })
        .max()
}

/// For each installed major line (highest version per major), return `(installed, latest_remote)`
/// whenever a newer stable Windows release exists on the **same major line** (never cross-major).
pub fn same_major_updates(
    installed: &[Version],
    releases: &[ReleaseEntry],
) -> Vec<(Version, Version)> {
    let mut highest_by_major: BTreeMap<u64, Version> = BTreeMap::new();
    for ver in installed {
        highest_by_major
            .entry(ver.major)
            .and_modify(|cur| {
                if ver > cur {
                    *cur = ver.clone();
                }
            })
            .or_insert_with(|| ver.clone());
    }
    let mut updates = Vec::new();
    for (major, local) in highest_by_major.into_iter().rev() {
        if let Some(remote) = latest_same_major_release(releases, major)
            && remote > local
        {
            updates.push((local, remote));
        }
    }
    updates
}

pub fn fetch_and_cache_releases(
    root: &Path,
    require_cache_write: bool,
) -> io::Result<Vec<ReleaseEntry>> {
    let allow_http = install::allow_insecure_http();
    let mirror = install::mirror_url()?;
    let url = format!("{mirror}/index.json");
    let data = install::fetch_bytes(&url, 30, allow_http)?;
    let releases: Vec<ReleaseEntry> = serde_json::from_slice(&data)
        .map_err(|err| io::Error::other(format!("invalid release index from {url}: {err}")))?;

    let target = root.join("node-releases.json");
    if let Err(err) = write_cached_releases(root, &data)
        && require_cache_write
    {
        return Err(io::Error::other(format!(
            "failed to write {}: {err}",
            target.display()
        )));
    }
    Ok(releases)
}

fn find_matching_installed(
    installed: &[Version],
    request: &Request,
    releases: &[ReleaseEntry],
) -> Option<Version> {
    let offset_name = match request {
        Request::Lts(target @ LtsTarget::Offset(_)) => resolve_lts_codename(target, releases),
        _ => None,
    };
    let release_map: HashMap<Version, &ReleaseEntry> = if matches!(request, Request::Lts(_)) {
        releases
            .iter()
            .filter_map(|entry| entry.parsed_version().map(|v| (v, entry)))
            .collect()
    } else {
        HashMap::new()
    };

    installed
        .iter()
        .filter(|version| {
            let entry = release_map.get(version).copied();
            matches_release(request, version, entry, offset_name.as_deref())
        })
        .max()
        .cloned()
}

fn find_matching_remote(request: &Request, releases: &[ReleaseEntry]) -> Option<Version> {
    let target = install::target_zip_key();
    let offset_name = match request {
        Request::Lts(t @ LtsTarget::Offset(_)) => resolve_lts_codename(t, releases),
        _ => None,
    };
    releases
        .iter()
        .filter_map(|entry| {
            if !entry.has_file(target) {
                return None;
            }
            let version = entry.parsed_version()?;
            matches_release(request, &version, Some(entry), offset_name.as_deref())
                .then_some(version)
        })
        .max()
}

/// Detect if `root` points to a legacy vfox cache directory (has `nodejs\v-*`
/// but no self-contained `versions\` directory) so we can show an actionable
/// migration hint instead of a generic "not installed" error.
pub fn is_legacy_vfox_cache(root: &Path) -> bool {
    if root.join("versions").exists() {
        return false;
    }
    let nodejs_dir = root.join("nodejs");
    fs::read_dir(nodejs_dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("v-"))
        })
    })
}

pub fn legacy_vfox_hint(root: &Path) -> String {
    format!(
        "{} looks like a legacy vfox cache (nodejs\\v-*). node-router v0.2+ is self-contained and stores SDKs under <root>\\versions\\v<version>; unset NODE_ROUTE_ROOT (or point it to your NodeRouter data root) and run `node-router install <version>` or migrate your existing SDK",
        root.display()
    )
}

pub fn resolve_installed_with_cache(
    root: &Path,
    input: &str,
    installed: &[Version],
    releases_cache: &mut Option<io::Result<Vec<ReleaseEntry>>>,
) -> io::Result<Option<ResolvedSdk>> {
    let request = parse_request(input)?;
    let releases: &[ReleaseEntry] = if matches!(request, Request::Lts(_)) {
        let cached = releases_cache.get_or_insert_with(|| load_cached_releases(root));
        match cached {
            Ok(list) => list.as_slice(),
            Err(err) => return Err(io::Error::new(err.kind(), err.to_string())),
        }
    } else {
        &[]
    };
    Ok(
        find_matching_installed(installed, &request, releases).map(|version| ResolvedSdk {
            dir: install::sdk_dir(root, &version),
            version,
        }),
    )
}

pub fn resolve_installed_only(root: &Path, input: &str) -> io::Result<Option<ResolvedSdk>> {
    let installed = list_installed(root)?;
    let mut cache = None;
    resolve_installed_with_cache(root, input, &installed, &mut cache)
}

/// Parse `input` if it specifies a single exact SemVer version (`22.23.5`, `v22.23.5`, `=22.23.5`).
pub fn parse_exact_version_spec(input: &str) -> Option<Version> {
    let trimmed = input.trim();
    let stripped = trimmed.strip_prefix('=').unwrap_or(trimmed).trim();
    Version::parse(stripped).ok()
}

/// Derive the default spec to persist on first install or `install --default`:
/// - Exact version (`22.23.5`, `v22.23.5`, `=22.23.5`) -> exact resolved version (`22.23.5`)
/// - Symbolic LTS/latest (`lts/*`, `lts/-1`, `lts/lithium`, `node`, `latest`) -> resolved major line (`26`)
///   so default tracks security patches on that major line without cross-major jumps or runtime JSON reads
/// - Explicit range (`22`, `^22.20`, `22.x`, etc.) -> trimmed range spec as requested
pub fn derive_default_spec(input: &str, resolved: &Version) -> io::Result<String> {
    let trimmed = input.trim();
    let request = parse_request(trimmed)?;
    if parse_exact_version_spec(trimmed).is_some() {
        return Ok(resolved.to_string());
    }
    match request {
        Request::Lts(_) | Request::Latest => Ok(resolved.major.to_string()),
        Request::Range(_) => Ok(trimmed.to_owned()),
    }
}

/// If `input` requests a single exact SemVer version (e.g. `22.22.2`, `v22.22.2`,
/// or `=22.22.2`) that is already installed locally as a valid SDK, return it without a network lookup.
pub fn exact_installed_version(root: &Path, input: &str) -> Option<Version> {
    let version = parse_exact_version_spec(input)?;
    let dir = install::sdk_dir(root, &version);
    install::is_valid_sdk_dir(&dir).then_some(version)
}

/// If `input` requests an exact version whose directory exists under `versions\` but fails
/// SDK integrity checks, return `(path, reason)` so errors explain the real cause.
pub fn exact_incomplete_sdk_dir(root: &Path, input: &str) -> Option<(PathBuf, String)> {
    let version = parse_exact_version_spec(input)?;
    let dir = install::sdk_dir(root, &version);
    fs::symlink_metadata(&dir).ok()?;
    install::validate_sdk_dir(&dir)
        .err()
        .map(|err| (dir, err.to_string()))
}

pub fn resolve_remote_with_releases(
    root: &Path,
    input: &str,
) -> io::Result<(Version, Vec<ReleaseEntry>, Option<String>)> {
    let request = parse_request(input)?;
    let releases = fetch_and_cache_releases(root, false)?;
    let selected = find_matching_remote(&request, &releases).ok_or_else(|| {
        io::Error::other(format!(
            "no downloadable Windows ({}) Node.js release matches {input:?}",
            install::WIN_ARCH
        ))
    })?;
    let lts_name = releases
        .iter()
        .find(|r| r.parsed_version().as_ref() == Some(&selected))
        .and_then(ReleaseEntry::lts_name)
        .map(str::to_owned);
    Ok((selected, releases, lts_name))
}

pub fn resolve(root: &Path, input: &str, source_label: &str) -> io::Result<ResolvedSdk> {
    let request = parse_request(input).map_err(|err| {
        io::Error::other(format!("invalid Node version from {source_label}: {err}"))
    })?;
    let auto = env::var("NODE_ROUTE_AUTO_INSTALL").is_ok_and(|v| v.trim() == "1");

    let mut fetched_online: Option<Vec<ReleaseEntry>> = None;
    let releases = if matches!(request, Request::Lts(_)) {
        match load_cached_releases(root) {
            Ok(releases) => releases,
            Err(_) if auto => {
                let fresh = fetch_and_cache_releases(root, false)?;
                fetched_online = Some(fresh);
                Vec::new()
            }
            Err(err) => return Err(err),
        }
    } else {
        Vec::new()
    };

    let active_releases: &[ReleaseEntry] = fetched_online.as_deref().unwrap_or(&releases);
    let installed = list_installed(root)?;
    if let Some(version) = find_matching_installed(&installed, &request, active_releases) {
        return Ok(ResolvedSdk {
            dir: install::sdk_dir(root, &version),
            version,
        });
    }

    if !auto {
        let trimmed = input.trim();
        let mut msg = if let Some((dir, reason)) = exact_incomplete_sdk_dir(root, trimmed) {
            format!(
                "Node.js {trimmed:?} (from {source_label}) has an incomplete SDK at {} ({reason}); remove it and run `node-router install {trimmed}`",
                dir.display()
            )
        } else {
            format!(
                "no installed Node.js matches {trimmed:?} (from {source_label}); run `node-router install {trimmed}` or set NODE_ROUTE_AUTO_INSTALL=1"
            )
        };
        if is_legacy_vfox_cache(root) {
            msg.push_str("\nhint: ");
            msg.push_str(&legacy_vfox_hint(root));
        }
        return Err(io::Error::other(msg));
    }

    let remote_releases = match fetched_online {
        Some(r) => r,
        None => fetch_and_cache_releases(root, false)?,
    };
    let selected = find_matching_remote(&request, &remote_releases).ok_or_else(|| {
        io::Error::other(format!(
            "no downloadable Windows ({}) Node.js release matches {input:?} (from {source_label})",
            install::WIN_ARCH
        ))
    })?;
    let dir = install::install_version(root, &selected)?;
    Ok(ResolvedSdk {
        version: selected,
        dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;

    fn sample_releases() -> Vec<ReleaseEntry> {
        serde_json::from_str(
            r#"[
                {"version":"v24.2.0","lts":false,"files":["win-x64-zip","win-arm64-zip","win-x86-zip"]},
                {"version":"v22.22.2","lts":"Jod","files":["win-x64-zip","win-arm64-zip","win-x86-zip"]},
                {"version":"v22.22.1","lts":"Jod","files":["win-x64-zip","win-arm64-zip","win-x86-zip"]},
                {"version":"v20.19.0","lts":"Iron","files":["win-x64-zip","win-arm64-zip","win-x86-zip"]},
                {"version":"v18.20.8","lts":"Hydrogen","files":["win-x64-zip","win-arm64-zip","win-x86-zip"]}
            ]"#,
        )
        .unwrap()
    }

    #[test]
    fn parses_lts_case_insensitively_and_aliases() {
        assert_eq!(
            parse_request("lts/*").unwrap(),
            Request::Lts(LtsTarget::Any)
        );
        assert_eq!(
            parse_request("  LTS/*  ").unwrap(),
            Request::Lts(LtsTarget::Any)
        );
        assert_eq!(
            parse_request("LTS/Jod ").unwrap(),
            Request::Lts(LtsTarget::Name("jod".into()))
        );
        assert_eq!(
            parse_request("lts/-1").unwrap(),
            Request::Lts(LtsTarget::Offset(1))
        );
        assert_eq!(parse_request("node").unwrap(), Request::Latest);
        assert_eq!(parse_request("LATEST").unwrap(), Request::Latest);
        assert!(parse_request("lts/-0").is_err());
        assert!(parse_request("lts/").is_err());
        assert!(parse_request("lts/jod bad").is_err());
        assert!(parse_request("../bad").is_err());
        assert!(parse_request("   ").is_err());
        // Multi-byte UTF-8 input must return Err instead of panicking on slice boundary
        assert!(parse_request("中文").is_err());
        assert!(parse_request("中文版本").is_err());
        // Multiline / control characters must be rejected so `<root>\default` cannot be truncated
        assert!(parse_request(">=22\n<23").is_err());
        assert!(parse_request("22\r\n24").is_err());
        assert!(parse_request("lts/jod\n20").is_err());
    }

    #[test]
    fn latest_lts_picks_highest_semver_even_when_unsorted_by_version() {
        // Real nodejs.org index.json is sorted by release date, so an older LTS line
        // patched after a newer LTS line can appear earlier in the array.
        let releases: Vec<ReleaseEntry> = serde_json::from_str(
            r#"[
                {"version":"v20.19.1","lts":"Iron","files":["win-x64-zip"]},
                {"version":"v24.2.0","lts":false,"files":["win-x64-zip"]},
                {"version":"v22.22.2","lts":"Jod","files":["win-x64-zip"]}
            ]"#,
        )
        .unwrap();
        let latest = latest_lts_release(&releases).unwrap();
        assert_eq!(latest.version, "v22.22.2");
        assert_eq!(latest.lts_name(), Some("Jod"));
    }

    #[test]
    fn release_entry_tolerates_null_or_missing_lts_field() {
        let releases: Vec<ReleaseEntry> = serde_json::from_str(
            r#"[
                {"version":"v25.0.0","lts":null,"files":["win-x64-zip"]},
                {"version":"v24.1.0","files":["win-x64-zip"]},
                {"version":"v22.22.2","lts":"Jod","files":["win-x64-zip"]}
            ]"#,
        )
        .unwrap();
        assert_eq!(releases[0].lts_name(), None);
        assert_eq!(releases[1].lts_name(), None);
        assert_eq!(releases[2].lts_name(), Some("Jod"));
    }

    #[test]
    fn resolve_installed_with_cache_reuses_loaded_releases_and_detects_exact_local() {
        let root = env::temp_dir().join(format!("node-router-test-cache-res-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        let sdk22 = install::sdk_dir(&root, &Version::new(22, 22, 2));
        install::write_fake_sdk(&sdk22);

        assert_eq!(
            exact_installed_version(&root, "22.22.2"),
            Some(Version::new(22, 22, 2))
        );
        assert_eq!(
            exact_installed_version(&root, "=v22.22.2"),
            Some(Version::new(22, 22, 2))
        );
        assert_eq!(exact_installed_version(&root, "22"), None);
        assert_eq!(exact_installed_version(&root, "lts/*"), None);
        assert_eq!(exact_installed_version(&root, "99.0.0"), None);

        let installed = list_installed(&root).unwrap();
        let mut cache = Some(Ok(sample_releases()));
        let r1 = resolve_installed_with_cache(&root, "lts/*", &installed, &mut cache)
            .unwrap()
            .unwrap();
        let r2 = resolve_installed_with_cache(&root, "22", &installed, &mut cache)
            .unwrap()
            .unwrap();
        assert_eq!(r1.version, Version::new(22, 22, 2));
        assert_eq!(r2.version, Version::new(22, 22, 2));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_lts_wildcards_codenames_and_offsets() {
        let releases = sample_releases();
        let installed = vec![
            Version::parse("18.20.8").unwrap(),
            Version::parse("20.19.0").unwrap(),
            Version::parse("22.22.1").unwrap(),
            Version::parse("22.22.2").unwrap(),
            Version::parse("24.2.0").unwrap(),
        ];

        assert_eq!(
            find_matching_installed(&installed, &parse_request("lts/*").unwrap(), &releases),
            Some(Version::parse("22.22.2").unwrap())
        );
        assert_eq!(
            find_matching_installed(&installed, &parse_request("LTS/iron").unwrap(), &releases),
            Some(Version::parse("20.19.0").unwrap())
        );
        assert_eq!(
            find_matching_installed(&installed, &parse_request("lts/-1").unwrap(), &releases),
            Some(Version::parse("20.19.0").unwrap())
        );
        assert_eq!(
            find_matching_installed(&installed, &parse_request("lts/-2").unwrap(), &releases),
            Some(Version::parse("18.20.8").unwrap())
        );
        assert_eq!(
            find_matching_installed(&installed, &parse_request("node").unwrap(), &releases),
            Some(Version::parse("24.2.0").unwrap())
        );
        assert_eq!(
            find_matching_installed(&installed, &parse_request(">=24 <23").unwrap(), &releases),
            None
        );
    }

    #[test]
    fn decodes_utf8_bom_utf16_and_comments() {
        let path = Path::new(".nvmrc");

        // UTF-8 with comments & inline comments
        let utf8 = b"# project node\n\n  lts/jod # active lts\n20\n";
        assert_eq!(decode_version_file(utf8, path).unwrap(), "lts/jod");

        // UTF-8 with BOM
        let utf8_bom = b"\xEF\xBB\xBF22.22.2\r\n";
        assert_eq!(decode_version_file(utf8_bom, path).unwrap(), "22.22.2");

        // PowerShell 5.1 UTF-16LE with BOM
        let mut utf16le = vec![0xFF, 0xFE];
        for unit in "22.22.2 # ps5\r\n".encode_utf16() {
            utf16le.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_version_file(&utf16le, path).unwrap(), "22.22.2");

        // UTF-16BE with BOM
        let mut utf16be = vec![0xFE, 0xFF];
        for unit in "lts/*\n".encode_utf16() {
            utf16be.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(decode_version_file(&utf16be, path).unwrap(), "lts/*");

        // Comment-only file fails clearly
        assert!(decode_version_file(b"# only comment\n   \n", path).is_err());
    }

    #[test]
    fn lists_installed_and_ignores_temp_or_incomplete_dirs() {
        let base = env::temp_dir().join(format!("node-router-test-list-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        let versions = base.join("versions");
        install::write_fake_sdk(&versions.join("v22.22.2"));
        install::write_fake_sdk(&versions.join("v20.19.0"));
        // Incomplete (empty dir)
        fs::create_dir_all(versions.join("v24.0.0")).unwrap();
        // Incomplete (node.exe only, missing npm-cli.js / npx-cli.js)
        fs::create_dir_all(versions.join("v22.23.5")).unwrap();
        fs::write(versions.join("v22.23.5").join("node.exe"), b"MZ").unwrap();
        // Temp staging dir
        install::write_fake_sdk(&versions.join(".tmp-v24.1.0-123"));
        // Non-canonical directory names that Version::parse would otherwise normalize to v22.22.2
        for alias in ["vv22.22.2", "v 22.22.2", "v22.22.2+build.1"] {
            install::write_fake_sdk(&versions.join(alias));
        }

        let scan = list_installed_scan(&base).unwrap();
        assert_eq!(
            scan.installed,
            vec![
                Version::parse("20.19.0").unwrap(),
                Version::parse("22.22.2").unwrap(),
            ]
        );
        assert_eq!(scan.incomplete.len(), 2);
        assert!(
            scan.incomplete
                .iter()
                .any(|(p, r)| p.ends_with("v22.23.5") && r.contains("npm-cli.js"))
        );
        assert!(
            scan.incomplete
                .iter()
                .any(|(p, r)| p.ends_with("v24.0.0") && r.contains("node.exe"))
        );
        assert!(exact_incomplete_sdk_dir(&base, "22.23.5").is_some());
        assert!(exact_installed_version(&base, "22.23.5").is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn derives_default_spec_and_finds_same_major_updates_only() {
        let v22 = Version::new(22, 23, 5);
        let v26 = Version::new(26, 14, 0);
        assert_eq!(derive_default_spec("22.23.5", &v22).unwrap(), "22.23.5");
        assert_eq!(derive_default_spec("=v22.23.5", &v22).unwrap(), "22.23.5");
        assert_eq!(derive_default_spec("22", &v22).unwrap(), "22");
        assert_eq!(derive_default_spec("^22.20", &v22).unwrap(), "^22.20");
        assert_eq!(derive_default_spec("lts/*", &v26).unwrap(), "26");
        assert_eq!(derive_default_spec("lts/lithium", &v26).unwrap(), "26");
        assert_eq!(derive_default_spec("lts/-1", &v22).unwrap(), "22");
        assert_eq!(derive_default_spec("node", &v26).unwrap(), "26");

        let releases = sample_releases();
        // Installed 22.22.1 (behind 22.22.2) and 20.19.0 (latest on 20.x; must NOT suggest 22/24!)
        let installed = vec![Version::new(20, 19, 0), Version::new(22, 22, 1)];
        assert_eq!(
            same_major_updates(&installed, &releases),
            vec![(Version::new(22, 22, 1), Version::new(22, 22, 2))]
        );
    }

    #[test]
    fn detects_legacy_vfox_cache_layout() {
        let base = env::temp_dir().join(format!("node-router-test-vfox-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("nodejs").join("v-22.22.2")).unwrap();
        assert!(is_legacy_vfox_cache(&base));

        // Once `versions` exists, it is no longer treated as a legacy-only cache
        fs::create_dir_all(base.join("versions")).unwrap();
        assert!(!is_legacy_vfox_cache(&base));

        let _ = fs::remove_dir_all(&base);
    }
}
