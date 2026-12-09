use crate::{
    install,
    semver::{Range, Version},
    win,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    io::{self, Read},
    ops::Deref,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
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

/// A user-selected root may live on a redirected volume; the managed versions
/// directory immediately below it must not itself redirect SDK lookups.
fn has_versions_dir(root: &Path) -> io::Result<bool> {
    let versions = root.join("versions");
    match install::validate_managed_directory(&versions) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
thread_local! {
    static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ROUTE_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Directory names are hints, never proof that a usable SDK is present.
fn visit_sdk_names(root: &Path, mut visit: impl FnMut(Version, fs::DirEntry)) -> io::Result<()> {
    #[cfg(test)]
    SCANS.with(|n| n.set(n.get() + 1));
    if !has_versions_dir(root)? {
        return Ok(());
    }
    let versions_dir = root.join("versions");
    let entries = match fs::read_dir(&versions_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(io::Error::other(format!(
                "failed to read {}: {err}",
                versions_dir.display()
            )));
        }
    };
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
        visit(version, entry);
    }
    Ok(())
}

pub fn list_installed_scan(root: &Path) -> io::Result<InstalledScan> {
    let mut installed = Vec::new();
    let mut incomplete = Vec::new();
    visit_sdk_names(root, |version, entry| {
        let path = entry.path();
        match install::validate_sdk_dir(&path) {
            Ok(()) => installed.push(version),
            Err(err) => incomplete.push((path, err.to_string())),
        }
    })?;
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

/// Entries, source and timestamp are captured together: doctor must not stat a
/// different (possibly damaged) file than the one used for resolution.
pub struct CachedIndex {
    entries: Vec<ReleaseEntry>,
    pub path: PathBuf,
    pub fallback_reason: Option<String>,
    modified: Option<SystemTime>,
}

impl Deref for CachedIndex {
    type Target = [ReleaseEntry];
    fn deref(&self) -> &[ReleaseEntry] {
        &self.entries
    }
}

impl CachedIndex {
    pub fn age_days(&self) -> Option<u64> {
        SystemTime::now()
            .duration_since(self.modified?)
            .ok()
            .map(|age| age.as_secs() / 86_400)
    }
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

fn parse_release_index(data: &[u8]) -> io::Result<Vec<ReleaseEntry>> {
    let releases: Vec<ReleaseEntry> = serde_json::from_slice(data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid JSON: {e}")))?;
    // A release need not be LTS or downloadable for this architecture. Keep
    // those records: a valid index with no match is not a broken index.
    if !releases.iter().any(|r| r.parsed_version().is_some()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "index contains no valid Node.js versions",
        ));
    }
    Ok(releases)
}

fn read_index_file(path: &Path) -> io::Result<CachedIndex> {
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(
            "index must be a regular file, not a reparse point",
        ));
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    Ok(CachedIndex {
        entries: parse_release_index(&data)?,
        path: path.to_path_buf(),
        fallback_reason: None,
        modified: meta.modified().ok(),
    })
}

fn recoverable_index_error(kind: io::ErrorKind) -> bool {
    matches!(kind, io::ErrorKind::NotFound | io::ErrorKind::InvalidData)
}

fn load_index_paths(paths: &[PathBuf]) -> io::Result<CachedIndex> {
    let mut skipped = Vec::new();
    let mut kind = io::ErrorKind::NotFound;
    for path in paths {
        match read_index_file(path) {
            Ok(mut index) => {
                if !skipped.is_empty() {
                    index.fallback_reason = Some(skipped.join("; "));
                }
                return Ok(index);
            }
            Err(err) if recoverable_index_error(err.kind()) => {
                if err.kind() == io::ErrorKind::InvalidData {
                    kind = io::ErrorKind::InvalidData;
                }
                skipped.push(format!("{}: {err}", path.display()));
            }
            Err(err) => {
                skipped.push(format!("{}: {err}", path.display()));
                return Err(io::Error::new(
                    err.kind(),
                    format!("cannot safely read release index: {}", skipped.join("; ")),
                ));
            }
        }
    }
    Err(io::Error::new(
        kind,
        format!(
            "no usable Node.js release index: {}; run `node-router refresh`",
            skipped.join("; ")
        ),
    ))
}

pub fn load_cached_releases(root: &Path) -> io::Result<CachedIndex> {
    load_index_paths(&cached_index_paths(root)).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound && is_legacy_vfox_cache(root) {
            io::Error::new(e.kind(), format!("{e}\nhint: {}", legacy_vfox_hint(root)))
        } else {
            e
        }
    })
}

fn write_cached_releases(root: &Path, data: &[u8]) -> io::Result<()> {
    fs::create_dir_all(root)?;
    install::validate_managed_directory(root)?;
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
    cache_downloaded_index(root, &url, &data, require_cache_write)
}

fn cache_downloaded_index(
    root: &Path,
    url: &str,
    data: &[u8],
    require_cache_write: bool,
) -> io::Result<Vec<ReleaseEntry>> {
    let releases = parse_release_index(data).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("invalid release index from {url}: {err}"),
        )
    })?;

    let target = root.join("node-releases.json");
    if let Err(err) = write_cached_releases(root, data)
        && require_cache_write
    {
        return Err(io::Error::other(format!(
            "failed to write {}: {err}",
            target.display()
        )));
    }
    Ok(releases)
}

fn installed_matcher<'a>(
    request: &'a Request,
    releases: &'a [ReleaseEntry],
) -> impl Fn(&Version) -> bool + 'a {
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

    move |version: &Version| {
        matches_release(
            request,
            version,
            release_map.get(version).copied(),
            offset_name.as_deref(),
        )
    }
}

fn find_matching_installed(
    installed: &[Version],
    request: &Request,
    releases: &[ReleaseEntry],
) -> Option<Version> {
    let matches = installed_matcher(request, releases);
    installed
        .iter()
        .filter(|version| matches(version))
        .max()
        .cloned()
}

fn sdk_names(root: &Path) -> io::Result<Vec<Version>> {
    let mut names = Vec::new();
    visit_sdk_names(root, |version, _| names.push(version))?;
    Ok(names)
}

// Route only to fully validated SDKs. Filter by SemVer/LTS on inexpensive
// directory names first; a bad high candidate cannot hide a lower healthy one.
// Inventory/doctor still inspect all entries to explain every damaged SDK.
fn highest_healthy_match(
    root: &Path,
    mut names: Vec<Version>,
    request: &Request,
    releases: &[ReleaseEntry],
) -> Option<ResolvedSdk> {
    names.retain(installed_matcher(request, releases));
    names.sort_unstable();
    names.into_iter().rev().find_map(|version| {
        let dir = install::sdk_dir(root, &version);
        #[cfg(test)]
        ROUTE_PROBES.with(|count| count.set(count.get() + 1));
        install::is_valid_sdk_dir(&dir).then_some(ResolvedSdk { version, dir })
    })
}

fn find_matching_remote(request: &Request, releases: &[ReleaseEntry]) -> Option<Version> {
    find_matching_remote_on_major(request, releases, None)
}

pub fn find_matching_remote_on_major(
    request: &Request,
    releases: &[ReleaseEntry],
    major: Option<u64>,
) -> Option<Version> {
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
            if major.is_some_and(|m| version.major != m) {
                return None;
            }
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
    releases_cache: &mut Option<io::Result<CachedIndex>>,
) -> io::Result<Option<ResolvedSdk>> {
    let request = parse_request(input)?;
    let releases: &[ReleaseEntry] = if matches!(request, Request::Lts(_)) {
        let cached = releases_cache.get_or_insert_with(|| load_cached_releases(root));
        match cached {
            Ok(list) => list,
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

fn exact_request(request: &Request) -> Option<&Version> {
    match request {
        Request::Range(range) => range.exact_version(),
        _ => None,
    }
}

/// Direct lookup is equivalent to the inventory only for canonical, valid SDKs.
/// Windows can open V22.0.0 (or -RC rather than -rc) via case folding: use
/// the final on-disk leaf, not the caller's spelling, for the equality check.
fn direct_sdk(root: &Path, version: &Version) -> io::Result<Option<ResolvedSdk>> {
    if !has_versions_dir(root)? {
        return Ok(None);
    }
    let dir = install::sdk_dir(root, version);
    if !install::is_valid_sdk_dir(&dir) {
        return Ok(None);
    }
    if !install::has_canonical_leaf_name(&dir)? {
        return Ok(None);
    }
    Ok(Some(ResolvedSdk {
        version: version.clone(),
        dir,
    }))
}

pub fn resolve_installed_only(root: &Path, input: &str) -> io::Result<Option<ResolvedSdk>> {
    let request = parse_request(input)?;
    if let Some(version) = exact_request(&request) {
        return direct_sdk(root, version);
    }
    let names = sdk_names(root)?;
    let releases = if matches!(request, Request::Lts(_)) {
        Some(load_cached_releases(root)?)
    } else {
        None
    };
    Ok(highest_healthy_match(
        root,
        names,
        &request,
        releases.as_deref().unwrap_or(&[]),
    ))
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
    let request = parse_request(input).ok()?;
    direct_sdk(root, exact_request(&request)?)
        .ok()
        .flatten()
        .map(|sdk| sdk.version)
}

/// Explain why an exact local SDK cannot be used, without consulting any release index.
pub fn exact_sdk_repair_hint(root: &Path, input: &str, include_incomplete: bool) -> Option<String> {
    let version = parse_exact_version_spec(input)?;
    if !has_versions_dir(root).ok()? {
        return None;
    }
    let dir = install::sdk_dir(root, &version);
    fs::symlink_metadata(&dir).ok()?;
    let detail = match install::validate_sdk_dir(&dir) {
        Err(err) if include_incomplete => format!("incomplete SDK at {} ({err})", dir.display()),
        Ok(()) if !install::has_canonical_leaf_name(&dir).ok()? => {
            format!(
                "non-canonical SDK directory for v{version} at {}",
                dir.display()
            )
        }
        _ => return None,
    };
    Some(format!(
        "{detail}; run `node-router repair {version}` to preserve it and install a clean copy"
    ))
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
            Ok(releases) => releases.entries,
            Err(err) if auto && recoverable_index_error(err.kind()) => {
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
    let local = if let Some(version) = exact_request(&request) {
        direct_sdk(root, version)?
    } else {
        highest_healthy_match(root, sdk_names(root)?, &request, active_releases)
    };
    if let Some(sdk) = local {
        return Ok(sdk);
    }

    let trimmed = input.trim();
    // Preserve explicit auto-install for a missing/incomplete SDK, but a non-canonical
    // directory needs an explicit repair even when auto-install is enabled.
    let repair_hint = exact_sdk_repair_hint(root, trimmed, !auto);
    if !auto || repair_hint.is_some() {
        let mut msg = match repair_hint {
            Some(hint) => format!("Node.js {trimmed:?} (from {source_label}): {hint}"),
            None => format!(
                "no installed Node.js matches {trimmed:?} (from {source_label}); run `node-router install {trimmed}` or set NODE_ROUTE_AUTO_INSTALL=1"
            ),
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
    // An installer may report a pre-existing directory on a case-insensitive
    // filesystem. Do not let auto-install bypass the same canonical-name rule.
    direct_sdk(root, &selected)?.ok_or_else(|| {
        io::Error::other(format!(
            "installed SDK is not a valid canonical directory: {}",
            dir.display()
        ))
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
        let mut cache = Some(Ok(CachedIndex {
            entries: sample_releases(),
            path: root.join("node-releases.json"),
            fallback_reason: None,
            modified: None,
        }));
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
        assert!(exact_sdk_repair_hint(&base, "22.23.5", true).is_some());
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

    struct Fixture(PathBuf);
    impl Fixture {
        fn new(label: &str) -> Self {
            let dir = env::temp_dir().join(format!("nr-{label}-{}", process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const GOOD: &[u8] = br#"[{"version":"v22.23.5","lts":"Jod"}]"#;

    #[test]
    fn cached_index_selection_and_age_follow_the_valid_copy() {
        use std::time::Duration;
        let base = Fixture::new("index-matrix");
        let paths = [base.0.join("primary.json"), base.0.join("secondary.json")];
        let old = SystemTime::now() - Duration::from_secs(35 * 86_400 + 60);
        for (primary, secondary, selected) in [
            (Some(GOOD), None, Some(0)),
            (None, Some(GOOD), Some(1)),
            (Some(&b"{"[..]), Some(GOOD), Some(1)),
            (Some(&b""[..]), Some(GOOD), Some(1)),
            (Some(&b"[]"[..]), Some(GOOD), Some(1)),
            (Some(&b"{"[..]), Some(&b"{"[..]), None),
            (Some(GOOD), Some(&b"{"[..]), Some(0)),
            (Some(&br#"[{"version":"bad"}]"#[..]), Some(GOOD), Some(1)),
            (None, None, None),
        ] {
            for (i, data) in [primary, secondary].into_iter().enumerate() {
                if let Some(bytes) = data {
                    fs::write(&paths[i], bytes).unwrap();
                    if i == 1 {
                        fs::OpenOptions::new()
                            .write(true)
                            .open(&paths[i])
                            .unwrap()
                            .set_modified(old)
                            .unwrap();
                    }
                } else if paths[i].exists() {
                    fs::remove_file(&paths[i]).unwrap();
                }
            }
            let result = load_index_paths(&paths);
            if let Some(i) = selected {
                let index = result.unwrap();
                assert_eq!(index.path, paths[i]);
                assert_eq!(index.len(), 1);
                assert_eq!(index[0].lts_name(), Some("Jod"));
                assert_eq!(index.fallback_reason.is_some(), i == 1);
                if let Some(reason) = &index.fallback_reason {
                    assert!(reason.contains("primary.json"));
                }
                assert_eq!(index.age_days(), Some(if i == 1 { 35 } else { 0 }));
            } else {
                let err = result.err().unwrap().to_string();
                for needle in ["primary.json", "secondary.json", "refresh"] {
                    assert!(err.contains(needle), "{err}");
                }
            }
        }
        // No matching LTS is not index corruption; permissions/unsafe path are not content corruption.
        fs::write(&paths[0], br#"[{"version":"v20.0.0","lts":false}]"#).unwrap();
        fs::write(&paths[1], GOOD).unwrap();
        let chosen = load_index_paths(&paths).unwrap();
        assert_eq!(chosen.path, paths[0]);
        assert!(latest_lts_release(&chosen).is_none());
        fs::remove_file(&paths[0]).unwrap();
        fs::create_dir(&paths[0]).unwrap();
        let err = load_index_paths(&paths)
            .err()
            .expect("a directory must not silently fall back");
        assert!(!recoverable_index_error(err.kind()), "{err}");
    }

    #[test]
    fn cache_writes_refuse_non_directory_roots_without_touching_existing_data() {
        let parent = Fixture::new("invalid-cache-root");
        let path = parent.0.join("not-a-directory");
        fs::write(&path, b"existing data").unwrap();
        assert!(write_cached_releases(&path, GOOD).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing data");
        assert_eq!(fs::read_dir(&parent.0).unwrap().count(), 1);
    }

    #[test]
    fn invalid_download_never_replaces_cached_index() {
        let root = Fixture::new("index-download");
        let path = root.0.join("node-releases.json");
        fs::write(&path, GOOD).unwrap();
        for invalid in [&b"{"[..], b"", b"[]", br#"[{"version":"no-version"}]"#] {
            for require in [true, false] {
                assert!(cache_downloaded_index(&root.0, "test fixture", invalid, require).is_err());
                assert_eq!(fs::read(&path).unwrap(), GOOD);
            }
        }
        let update = br#"[{"version":"v22.23.6","lts":"Jod"}]"#;
        cache_downloaded_index(&root.0, "test fixture", update, true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), update);
    }

    #[test]
    fn range_and_lts_probe_matching_sdk_names_highest_first() {
        let root = Fixture::new("route-candidates");
        let dir = root.0.join("versions");
        for version in ["22.1.0", "22.2.0", "22.4.0-rc.1", "24.0.0", "1.0.0"] {
            install::write_fake_sdk(&dir.join(format!("v{version}")));
        }
        // Highest matching stable version is incomplete.
        fs::create_dir(dir.join("v22.3.0")).unwrap();
        let index = serde_json::to_vec(&serde_json::json!([
            {"version":"v22.1.0","lts":"Jod"}, {"version":"v22.2.0","lts":"Jod"},
            {"version":"v22.3.0","lts":"Jod"}, {"version":"v24.0.0","lts":"Krypton"}
        ]))
        .unwrap();
        fs::write(root.0.join("node-releases.json"), index).unwrap();
        for (spec, expected, probes) in [
            ("22", Some("22.2.0"), 2),
            ("latest", Some("24.0.0"), 1),
            ("lts/jod", Some("22.2.0"), 2),
            ("lts/-1", Some("22.2.0"), 2),
            (">=22.4.0-rc.0 <22.4.0", Some("22.4.0-rc.1"), 1),
            ("26", None, 0),
            ("lts/absent", None, 0),
        ] {
            ROUTE_PROBES.with(|n| n.set(0));
            let result = resolve_installed_only(&root.0, spec).unwrap();
            assert_eq!(
                result.map(|sdk| sdk.version.to_string()).as_deref(),
                expected,
                "{spec}"
            );
            assert_eq!(ROUTE_PROBES.with(|n| n.get()), probes, "{spec}");
        }
        assert_eq!(list_installed_scan(&root.0).unwrap().incomplete.len(), 1);
    }

    #[test]
    fn exact_lookup_independent_of_sdk_inventory() {
        let root = Fixture::new("exact-inventory");
        let dir = root.0.join("versions");
        install::write_fake_sdk(&dir.join("v22.23.5"));
        let mut count = 1;
        for target_count in [1, 10, 100, 1000] {
            while count < target_count {
                fs::create_dir(dir.join(format!("v1.0.{count}"))).unwrap();
                count += 1;
            }
            SCANS.with(|n| n.set(0));
            for spec in ["22.23.5", "= v22.23.5", "22.23.5+meta"] {
                assert_eq!(
                    resolve(&root.0, spec, "fixture").unwrap().version,
                    Version::new(22, 23, 5)
                );
            }
            assert!(
                resolve_installed_only(&root.0, "22.23.6")
                    .unwrap()
                    .is_none()
            );
            assert!(resolve_installed_only(&root.0, "1.0.1").unwrap().is_none());
            assert_eq!(SCANS.with(|n| n.get()), 0);
        }
        install::write_fake_sdk(&dir.join("v22.24.0-rc.2"));
        assert_eq!(
            resolve_installed_only(&root.0, "22.24.0-rc.2")
                .unwrap()
                .unwrap()
                .version
                .to_string(),
            "22.24.0-rc.2"
        );
        assert!(
            resolve_installed_only(&root.0, "22.24.0-RC.2")
                .unwrap()
                .is_none()
        );
        install::write_fake_sdk(&dir.join("V23.0.0"));
        assert!(resolve_installed_only(&root.0, "23.0.0").unwrap().is_none());
        assert_eq!(
            resolve_installed_only(&root.0, "22")
                .unwrap()
                .unwrap()
                .version,
            Version::new(22, 23, 5)
        );
        assert!(resolve_installed_only(&root.0, "22 ||").is_err());
    }

    #[test]
    fn exact_and_range_reject_directory_junctions() {
        let temp = Fixture::new("resolve-junction");
        let root = temp.0.join("root");
        let external = temp.0.join("external");
        let actual = external.join("v22.23.5");
        install::write_fake_sdk(&actual);
        fs::create_dir(&root).unwrap();
        // Only fixed relative names enter cmd.exe; junctions do not require
        // developer mode/elevation. mklink treats relative targets as relative
        // to its working directory at creation, not the junction parent.
        fn junction(cwd: &Path, link: &str, target: &str) {
            let status = std::process::Command::new("cmd.exe")
                .current_dir(cwd)
                .args(["/D", "/C", "mklink", "/J", link, target])
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "mklink /J: {}",
                String::from_utf8_lossy(&status.stderr)
            );
        }
        junction(&temp.0, r"root\versions", "external");
        for request in ["22.23.5", "22"] {
            assert!(resolve_installed_only(&root, request).is_err());
        }
        fs::remove_dir(root.join("versions")).unwrap();
        fs::create_dir(root.join("versions")).unwrap();
        junction(&temp.0, r"root\versions\v22.23.5", r"external\v22.23.5");
        for request in ["22.23.5", "22"] {
            assert!(resolve_installed_only(&root, request).unwrap().is_none());
        }
        fs::remove_dir(root.join("versions/v22.23.5")).unwrap();
        assert!(actual.join("node.exe").is_file());
    }

    /// `cargo test --release resolver_benchmark -- --ignored --nocapture`.
    /// Compares the previous scan-all algorithm with direct lookup, sharing the
    /// exact same build and SDK validation. No mock executable is ever run.
    #[test]
    #[ignore = "manual Windows resolver benchmark; creates 1000 structured SDKs"]
    fn resolver_benchmark() {
        let root = Fixture::new("resolver-bench");
        let dir = root.0.join("versions");
        let target = Version::new(22, 23, 5);
        let spec = "22.23.5";
        install::write_fake_sdk(&install::sdk_dir(&root.0, &target));
        let mut n = 1;
        println!("sdk_count,implementation,iteration,microseconds");
        for size in [1, 10, 100, 1000] {
            while n < size {
                install::write_fake_sdk(&dir.join(format!("v1.0.{n}")));
                n += 1;
            }
            let mut samples = [Vec::new(), Vec::new()];
            for i in 0..33 {
                for j in 0..2 {
                    let mode = (i + j) % 2;
                    let now = std::time::Instant::now();
                    let actual = if mode == 0 {
                        let req = parse_request(spec).unwrap();
                        find_matching_installed(&list_installed(&root.0).unwrap(), &req, &[])
                            .unwrap()
                    } else {
                        resolve(&root.0, spec, "benchmark").unwrap().version
                    };
                    let us = now.elapsed().as_micros();
                    assert_eq!(actual, target);
                    if i > 0 {
                        samples[mode].push(us);
                        println!("{size},{mode},{i},{us}");
                    }
                }
            }
            for (mode, mut group) in samples.into_iter().enumerate() {
                group.sort_unstable();
                println!(
                    "summary sdk={size} mode={} median_us={} p95_us={}",
                    ["scan", "direct"][mode],
                    (group[15] + group[16]) as f64 / 2.0,
                    group[30]
                );
            }
        }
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
