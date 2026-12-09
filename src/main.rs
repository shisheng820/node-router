#[cfg(not(windows))]
compile_error!("node-router only supports Windows");

mod diagnostics;
mod doctor_routes;
mod install;
mod resolve;
mod semver;
mod sha256;
mod win;

use crate::semver::Version;
use std::{
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{self, Command},
};

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

fn is_directory_entry(meta: &fs::Metadata) -> bool {
    meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
}

const SHIM_NAMES: &[&str] = &[
    "node", "npm", "npx", "corepack", "pnpm", "pnpx", "yarn", "yarnpkg", "nodeenv",
];

/// Embedded marker allowing `setup` to verify that an existing executable in the
/// target directory belongs to node-router before replacing it.
#[used]
static BINARY_MARKER: &[u8; 28] = b"NODE_ROUTER_OWNED_BINARY_V1\0";

/// Maximum file size scanned when checking whether an existing binary belongs to
/// node-router (real Node.js binaries are ~70+ MB, whereas node-router is <2 MB).
const MAX_ROUTER_BINARY_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct VersionSelection {
    spec: String,
    source: String,
}

#[derive(Debug, Default)]
struct SetupReport {
    linked: usize,
    copied: usize,
    busy_files: Vec<String>,
    cleaned_old: usize,
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[derive(Debug, PartialEq, Eq)]
enum RouterGeneration {
    Legacy,
    Current,
}

fn router_generation(path: &Path) -> io::Result<Option<RouterGeneration>> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_ROUTER_BINARY_BYTES {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    if !bytes.starts_with(b"MZ") {
        return Ok(None);
    }
    let marker = std::hint::black_box(BINARY_MARKER.as_slice());
    if contains_subslice(&bytes, marker) {
        return Ok(Some(RouterGeneration::Current));
    }
    // Compatibility for upgrading from v0.1 / early v0.2 shims prior to BINARY_MARKER
    Ok(
        (contains_subslice(&bytes, b"nodeenv requires an absolute executable path")
            && contains_subslice(&bytes, b"NODE_ROUTE_VERSION"))
        .then_some(RouterGeneration::Legacy),
    )
}

fn is_node_router_binary(path: &Path) -> io::Result<bool> {
    router_generation(path).map(|generation| generation.is_some())
}

fn is_stale_backup_name(name: &str) -> bool {
    let Some(name) = name.strip_prefix('.') else {
        return false;
    };
    let is_shim = |stem| stem == "node-router" || SHIM_NAMES.contains(&stem);
    if let Some(stem) = name.strip_suffix(".exe.v0.1.old") {
        return is_shim(stem);
    }
    let Some((stem, suffix)) = name.split_once(".exe.old.") else {
        return false;
    };
    let (pid, attempt) = suffix
        .split_once('.')
        .map_or((suffix, None), |(pid, attempt)| (pid, Some(attempt)));
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    is_shim(stem) && is_number(pid) && attempt.is_none_or(is_number)
}

fn cleanup_stale_backups(bin_dir: &Path) -> usize {
    let mut cleaned = 0;
    if let Ok(entries) = fs::read_dir(bin_dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            if let Some(name) = file_name.to_str()
                && is_stale_backup_name(name)
                && is_node_router_binary(&entry.path()).unwrap_or(false)
                && fs::remove_file(entry.path()).is_ok()
            {
                cleaned += 1;
            }
        }
    }
    cleaned
}

fn move_to_setup_backup(source: &Path, target: &Path, kind: &str) -> io::Result<PathBuf> {
    let file_name = target.file_name().unwrap_or_default().to_string_lossy();
    let pid = process::id();
    for attempt in 0..16 {
        let aside = target.with_file_name(format!(".{file_name}.{kind}.{pid}.{attempt}"));
        match fs::symlink_metadata(&aside) {
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        fs::rename(source, &aside).map_err(|err| {
            io::Error::other(format!("failed to move {} aside: {err}", source.display()))
        })?;
        return Ok(aside);
    }
    Err(io::Error::other(format!(
        "no free backup name for {}",
        target.display()
    )))
}

fn back_up_shim(target: &Path) -> io::Result<Option<PathBuf>> {
    let meta = match fs::symlink_metadata(target) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(io::Error::other(format!(
                "failed to inspect {}: {err}",
                target.display()
            )));
        }
    };
    if is_directory_entry(&meta) {
        return Err(io::Error::other(format!(
            "refusing to replace directory {}",
            target.display()
        )));
    }
    // Rollback copies must never be mistaken for completed upgrade backups.
    move_to_setup_backup(target, target, "pending").map(Some)
}

struct SetupStage(PathBuf);

impl Drop for SetupStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_setup_stage(bin_dir: &Path) -> io::Result<SetupStage> {
    let pid = process::id();
    for attempt in 0..16u32 {
        let stage_dir = bin_dir.join(format!(".node-router.setup.{pid}.{attempt}"));
        match fs::create_dir(&stage_dir) {
            Ok(()) => return Ok(SetupStage(stage_dir)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::other(format!(
        "no free setup staging directory in {}",
        bin_dir.display()
    )))
}

fn is_same_regular_file(source: &Path, target: &Path) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let Ok(meta) = fs::symlink_metadata(target) else {
        return false;
    };
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return false;
    }
    source
        .canonicalize()
        .ok()
        .zip(target.canonicalize().ok())
        .is_some_and(|(a, b)| a == b)
}

fn setup_shims(master_src: &Path, bin_dir: &Path, force: bool) -> io::Result<SetupReport> {
    let master = bin_dir.join("node-router.exe");

    // Pre-flight check across ALL targets before mutating anything:
    // - Use symlink_metadata so dangling symlinks cannot bypass checks
    // - Never replace a directory or directory symlink/junction (even under --force)
    // - Without --force, refuse to overwrite symlinks or non-node-router files
    let check_target = |target: &Path| -> io::Result<()> {
        let meta = match fs::symlink_metadata(target) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(io::Error::other(format!(
                    "failed to inspect {}: {err}",
                    target.display()
                )));
            }
        };
        if is_directory_entry(&meta) {
            return Err(io::Error::other(format!(
                "refusing to replace directory {}",
                target.display()
            )));
        }
        if meta.file_type().is_symlink() {
            if !force {
                return Err(io::Error::other(format!(
                    "refusing to overwrite existing symlink {}; pass --force to overwrite",
                    target.display()
                )));
            }
            return Ok(());
        }
        if !force && !is_node_router_binary(target)? {
            return Err(io::Error::other(format!(
                "refusing to overwrite existing non-node-router file {}; pass --force to overwrite",
                target.display()
            )));
        }
        Ok(())
    };
    let check_all = |same_master: bool| -> io::Result<()> {
        if !same_master {
            check_target(&master)?;
        }
        for name in SHIM_NAMES {
            check_target(&bin_dir.join(format!("{name}.exe")))?;
        }
        Ok(())
    };

    // Read-only pre-flight before creating bin_dir or .node-router.setup.lock so
    // refusing an unrelated directory leaves zero stray files behind.
    if fs::symlink_metadata(bin_dir).is_ok() {
        check_all(is_same_regular_file(master_src, &master))?;
    }

    fs::create_dir_all(bin_dir)?;
    let _lock = win::open_lock(&bin_dir.join(".node-router.setup.lock"))?;
    let same_master = is_same_regular_file(master_src, &master);
    check_all(same_master)?;

    let stage = create_setup_stage(bin_dir)?;
    let staged_master = if same_master {
        master.clone()
    } else {
        let path = stage.0.join("node-router.exe");
        fs::copy(master_src, &path)?;
        path
    };
    let mut report = SetupReport::default();
    let mut staged = Vec::new();

    if !same_master {
        staged.push((staged_master.clone(), master));
    }
    for name in SHIM_NAMES {
        let file_name = format!("{name}.exe");
        let path = stage.0.join(&file_name);
        if fs::hard_link(&staged_master, &path).is_ok() {
            report.linked += 1;
        } else {
            fs::copy(&staged_master, &path)?;
            report.copied += 1;
        }
        staged.push((path, bin_dir.join(file_name)));
    }

    let mut replaced = Vec::new();
    let result = (|| -> io::Result<()> {
        for (source, target) in &staged {
            let backup = back_up_shim(target)?;
            let existed = backup.is_some();
            if let Some(backup) = backup {
                replaced.push((target, Some(backup)));
            }
            fs::rename(source, target).map_err(|err| {
                io::Error::other(format!("failed to publish {}: {err}", target.display()))
            })?;
            if !existed {
                replaced.push((target, None));
            }
        }
        Ok(())
    })();
    if let Err(err) = result {
        let mut rollback_errors = Vec::new();
        for (target, backup) in replaced.into_iter().rev() {
            match backup {
                Some(path) => {
                    if let Err(err) = fs::rename(&path, target) {
                        rollback_errors.push(format!(
                            "{} remains backed up at {}: {err}",
                            target.display(),
                            path.display()
                        ));
                    }
                }
                None => {
                    if let Err(err) = fs::remove_file(target) {
                        rollback_errors
                            .push(format!("failed to remove {}: {err}", target.display()));
                    }
                }
            }
        }
        if rollback_errors.is_empty() {
            return Err(err);
        }
        return Err(io::Error::other(format!(
            "{err}; rollback incomplete: {}",
            rollback_errors.join(", ")
        )));
    }

    report.cleaned_old = cleanup_stale_backups(bin_dir);
    for (target, backup) in replaced {
        if let Some(path) = backup
            && fs::remove_file(&path).is_err()
        {
            let name = target
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            report.busy_files.push(name);
            if let Err(err) = move_to_setup_backup(&path, target, "old") {
                eprintln!("node-router: retained backup at {}: {err}", path.display());
            }
        }
    }
    Ok(report)
}

fn find_cmd_shim(shim: &str, cwd: Option<&Path>, path: &OsStr, pathext: &OsStr) -> Option<PathBuf> {
    const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";
    let raw_extensions = pathext.to_string_lossy();
    let parse_names = |src: &str| -> Vec<String> {
        src.split(';')
            .map(str::trim)
            .filter(|ext| ext.starts_with('.') && !ext.contains(['/', '\\', ':']))
            .map(|ext| format!("{shim}{ext}"))
            .collect()
    };
    let mut names = parse_names(&raw_extensions);
    if names.is_empty() {
        names = parse_names(DEFAULT_PATHEXT);
    }

    cwd.map(Path::to_path_buf)
        .into_iter()
        .chain(env::split_paths(path))
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| {
            names
                .iter()
                .map(|name| dir.join(name))
                .find(|path| path.is_file())
        })
}

fn same_directory(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(
                b.to_string_lossy()
                    .replace('/', "\\")
                    .trim_end_matches('\\'),
            ),
    }
}

fn run_doctor(root: &Path) -> io::Result<i32> {
    let mut failures = 0usize;
    let mut warnings = 0usize;

    println!("node-router {} doctor", env!("CARGO_PKG_VERSION"));
    println!("----------------------------------------");

    // 1. Data root & legacy vfox cache detection
    if resolve::is_legacy_vfox_cache(root) {
        println!(
            "[FAIL] Data root   : {} (legacy vfox cache!)",
            root.display()
        );
        println!("       Hint        : {}", resolve::legacy_vfox_hint(root));
        failures += 1;
    } else {
        println!("[OK]   Data root   : {}", root.display());
    }

    println!(
        "[NOTE] SDK check   : structure only; use `node-router doctor --deep` to compare official file contents"
    );

    // 2. Installed versions & SDK structure (loaded once and reused below)
    let (installed_list, incomplete_sdks) = match resolve::list_installed_scan(root) {
        Ok(scan) => {
            if scan.installed.is_empty() {
                println!(
                    "[FAIL] Installed   : none in {}",
                    root.join("versions").display()
                );
                println!("       Hint        : run `node-router install lts/*`");
                failures += 1;
            } else {
                let list: Vec<String> = scan
                    .installed
                    .iter()
                    .rev()
                    .map(|v| format!("v{v}"))
                    .collect();
                println!(
                    "[OK]   Installed   : {} ({})",
                    scan.installed.len(),
                    list.join(", ")
                );
            }
            (Some(scan.installed), scan.incomplete)
        }
        Err(err) => {
            println!("[FAIL] Installed   : {err}");
            failures += 1;
            (None, Vec::new())
        }
    };

    for (dir, reason) in &incomplete_sdks {
        println!(
            "[WARN] SDK health  : incomplete SDK at {} ({reason})",
            dir.display()
        );
        println!(
            "       Hint        : run `node-router repair <exact-version>` to keep a backup and replace the SDK"
        );
        warnings += 1;
    }

    let mut untracked_sdks = Vec::new();
    if let Some(installed) = &installed_list {
        for ver in installed.iter().rev() {
            let dir = install::sdk_dir(root, ver);
            match install::read_install_receipt(&dir) {
                Ok(Some(receipt)) if !receipt.verified_by_official => {
                    println!(
                        "[WARN] Provenance  : v{ver} checksum was verified by mirror ({}) instead of official nodejs.org",
                        receipt.shasum_origin
                    );
                    warnings += 1;
                }
                Ok(Some(_)) => {}
                Ok(None) => untracked_sdks.push(format!("v{ver}")),
                Err(err) => {
                    println!("[WARN] Provenance  : v{ver} receipt invalid ({err})");
                    warnings += 1;
                }
            }
        }
    }
    if !untracked_sdks.is_empty() {
        println!(
            "[NOTE] Provenance  : {} without install receipt (pre-v0.2.1 or manually placed)",
            untracked_sdks.join(", ")
        );
    }

    let stale_staging = install::list_stale_staging_dirs(root);
    if !stale_staging.is_empty() {
        println!(
            "[WARN] Staging     : {} leftover temporary dir(s) under {}",
            stale_staging.len(),
            root.join("versions").display()
        );
        println!(
            "       Hint        : inspect with `node-router gc --dry-run`, then run `node-router gc`"
        );
        warnings += 1;
    }

    let mut releases_cache = None;
    let installed_slice = installed_list.as_deref().unwrap_or(&[]);
    let mut default_resolved: Option<(VersionSelection, Version)> = None;
    let mut current_resolved: Option<(VersionSelection, Version)> = None;

    // 3. Default version & resolvability
    match read_default_selection(root) {
        Ok(Some(def)) => match resolve::resolve_installed_with_cache(
            root,
            &def.spec,
            installed_slice,
            &mut releases_cache,
        ) {
            Ok(Some(sdk)) => {
                println!(
                    "[OK]   Default     : {} ({}) -> v{}",
                    def.spec, def.source, sdk.version
                );
                default_resolved = Some((def, sdk.version));
            }
            Ok(None) => {
                println!(
                    "[FAIL] Default     : {} ({}) does not match any installed version",
                    def.spec, def.source
                );
                println!(
                    "       Hint        : run `node-router install {:?}`",
                    def.spec
                );
                failures += 1;
            }
            Err(err) => {
                println!(
                    "[FAIL] Default     : {} ({}) -> {err}",
                    def.spec, def.source
                );
                failures += 1;
            }
        },
        Ok(None) => {
            println!("[FAIL] Default     : not configured");
            println!("       Hint        : run `node-router default <version>`");
            failures += 1;
        }
        Err(err) => {
            println!("[FAIL] Default     : {err}");
            failures += 1;
        }
    }

    // 4. Current directory resolution
    if let Ok(cwd) = env::current_dir() {
        match select_version(&cwd, root) {
            Ok(sel) => match resolve::resolve_installed_with_cache(
                root,
                &sel.spec,
                installed_slice,
                &mut releases_cache,
            ) {
                Ok(Some(sdk)) => {
                    println!(
                        "[OK]   Current dir : {} ({}) -> v{}",
                        sel.spec, sel.source, sdk.version
                    );
                    current_resolved = Some((sel, sdk.version));
                }
                Ok(None) => {
                    println!(
                        "[WARN] Current dir : {} ({}) is not installed",
                        sel.spec, sel.source
                    );
                    warnings += 1;
                }
                Err(err) => {
                    println!(
                        "[WARN] Current dir : {} ({}) -> {err}",
                        sel.spec, sel.source
                    );
                    warnings += 1;
                }
            },
            Err(err) => {
                println!("[WARN] Current dir : {err}");
                warnings += 1;
            }
        }
    }

    // 5. Cached LTS release index & same-major patch freshness (reusing cache if already loaded)
    const STALE_INDEX_DAYS: u64 = 14;
    let cached_releases = releases_cache.unwrap_or_else(|| resolve::load_cached_releases(root));
    match &cached_releases {
        Ok(releases) => {
            println!("       Index source: {}", releases.path.display());
            if let Some(reason) = &releases.fallback_reason {
                println!("[NOTE] LTS fallback: {reason}");
            }
            if let Some(days) = releases.age_days()
                && days >= STALE_INDEX_DAYS
            {
                println!(
                    "[WARN] LTS index   : {} releases cached ({days} days old; security/LTS data may be stale)",
                    releases.len()
                );
                println!("       Hint        : run `node-router refresh`");
                warnings += 1;
            } else {
                println!("[OK]   LTS index   : {} releases cached", releases.len());
            }

            for (label, selection) in [
                ("default", &default_resolved),
                ("current dir", &current_resolved),
            ] {
                let Some((sel, version)) = selection else {
                    continue;
                };
                if label == "current dir"
                    && default_resolved.as_ref().is_some_and(|(def, _)| def == sel)
                {
                    continue; // Same source, not just the same resolved SDK.
                }
                if let Some(advice) =
                    diagnostics::update_advice(sel, version, releases, installed_slice)
                {
                    if advice.install.is_some() {
                        warnings += 1;
                        println!(
                            "[WARN] Updates     : {label} {:?} ({}) -> v{version}: {}",
                            sel.spec, sel.source, advice.summary
                        );
                    } else {
                        println!(
                            "[NOTE] Updates     : {label} {:?} ({}) -> v{version}: {}",
                            sel.spec, sel.source, advice.summary
                        );
                    }
                    if let Some(target) = advice.install {
                        println!("       Hint        : run `node-router install \"{target}\"`");
                    }
                }
            }
        }
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("requires node-releases.json") {
                println!(
                    "[WARN] LTS index   : node-releases.json not cached (offline `lts/*` unavailable)"
                );
            } else {
                println!("[WARN] LTS index   : {msg}");
            }
            println!("       Hint        : run `node-router refresh`");
            warnings += 1;
        }
    }

    warnings += doctor_routes::check_path();
    warnings += doctor_routes::check_corepack(
        root,
        current_resolved.as_ref().map(|(_, version)| version),
        default_resolved.as_ref().map(|(_, version)| version),
    );

    // 8. Active security / routing environment overrides (shown only when set)
    if install::allow_insecure_http() {
        println!(
            "[WARN] Security    : NODE_ROUTE_ALLOW_INSECURE_HTTP=1 allows plain http:// mirror"
        );
        warnings += 1;
    }
    if env::var("NODE_ROUTE_SHASUM_FROM_MIRROR").is_ok_and(|v| v.trim() == "1") {
        println!(
            "[WARN] Security    : NODE_ROUTE_SHASUM_FROM_MIRROR=1 trusts mirror SHASUMS256.txt instead of official nodejs.org"
        );
        warnings += 1;
    }
    let mut env_flags = Vec::new();
    for key in [
        "NODE_ROUTE_VERSION",
        "NODE_ROUTE_DEFAULT",
        "NODE_ROUTE_MIRROR",
        "NODE_ROUTE_AUTO_INSTALL",
    ] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && (key != "NODE_ROUTE_AUTO_INSTALL" || trimmed == "1") {
                env_flags.push(format!("{key}={trimmed}"));
            }
        }
    }
    if !env_flags.is_empty() {
        println!("[OK]   Env flags   : {}", env_flags.join(", "));
    }

    println!("----------------------------------------");
    println!("Summary: {failures} failure(s), {warnings} warning(s)");
    Ok(if failures == 0 { 0 } else { 1 })
}

fn resolve_root() -> io::Result<PathBuf> {
    if let Ok(raw) = env::var("NODE_ROUTE_ROOT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if !path.is_absolute() {
                return Err(io::Error::other(format!(
                    "NODE_ROUTE_ROOT must be an absolute path (got {trimmed:?})"
                )));
            }
            // Strip trailing path separators (while preserving drive/UNC roots)
            // so Windows `symlink_metadata` inspects the junction itself rather
            // than resolving through a trailing backslash.
            let path: PathBuf = path.components().collect();
            // The operator may deliberately relocate this root with a junction.
            // Resolve only the selected root, never a managed path below it.
            // This also keeps all locks and mutations on one target per command.
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_attributes() & install::FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
                    let target = fs::canonicalize(&path)?;
                    install::validate_managed_directory(&target)?;
                    return Ok(win::interop_root(target));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {} // first use
                Err(err) => return Err(err),
            }
            return Ok(path);
        }
    }
    let local_app_data = PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_default());
    if !local_app_data.is_absolute() {
        return Err(io::Error::other(
            "cannot determine data directory: set NODE_ROUTE_ROOT or LOCALAPPDATA to an absolute path",
        ));
    }
    Ok(local_app_data.join("NodeRouter"))
}

fn find_project_version(dir: &Path) -> io::Result<Option<VersionSelection>> {
    for ancestor in dir.ancestors() {
        for name in [".node-version", ".nvmrc"] {
            let path = ancestor.join(name);
            match fs::read(&path) {
                Ok(bytes) => {
                    let spec = resolve::decode_version_file(&bytes, &path)?;
                    return Ok(Some(VersionSelection {
                        spec,
                        source: path.display().to_string(),
                    }));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(io::Error::other(format!(
                        "failed to read {}: {err}",
                        path.display()
                    )));
                }
            }
        }
    }
    Ok(None)
}

fn read_default_selection(root: &Path) -> io::Result<Option<VersionSelection>> {
    if let Some(sel) = environment_default_selection() {
        return Ok(Some(sel));
    }
    read_persisted_default_selection(root)
}

fn environment_default_selection() -> Option<VersionSelection> {
    let raw = env::var("NODE_ROUTE_DEFAULT").ok()?;
    let spec = raw.trim();
    (!spec.is_empty()).then(|| VersionSelection {
        spec: spec.to_owned(),
        source: "NODE_ROUTE_DEFAULT".into(),
    })
}

fn read_persisted_default_selection(root: &Path) -> io::Result<Option<VersionSelection>> {
    let default_file = root.join("default");
    match fs::read(&default_file) {
        Ok(bytes) => {
            let spec = resolve::decode_version_file(&bytes, &default_file)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(Some(VersionSelection {
                spec,
                source: default_file.display().to_string(),
            }))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io::Error::other(format!(
            "failed to read {}: {err}",
            default_file.display()
        ))),
    }
}

fn select_project_or_override(dir: &Path) -> io::Result<Option<VersionSelection>> {
    if let Ok(value) = env::var("NODE_ROUTE_VERSION") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Ok(Some(VersionSelection {
                spec: trimmed.to_owned(),
                source: "NODE_ROUTE_VERSION".into(),
            }));
        }
    }
    find_project_version(dir)
}

fn select_version(dir: &Path, root: &Path) -> io::Result<VersionSelection> {
    if let Some(project) = select_project_or_override(dir)? {
        return Ok(project);
    }
    if let Some(default) = read_default_selection(root)? {
        return Ok(default);
    }
    let mut msg = "no default Node.js version configured; run `node-router default <version>` or set NODE_ROUTE_DEFAULT".to_owned();
    if resolve::is_legacy_vfox_cache(root) {
        msg.push_str("\nhint: ");
        msg.push_str(&resolve::legacy_vfox_hint(root));
    }
    Err(io::Error::other(msg))
}

fn normalize_path_entry(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn prepend_path(sdk: &Path, existing: Option<&OsStr>) -> OsString {
    let sdk_str = sdk.to_string_lossy();
    let sdk_norm = normalize_path_entry(&sdk_str);
    let sdk_entry = if sdk_str.contains(';') {
        let mut quoted = OsString::from("\"");
        quoted.push(sdk);
        quoted.push("\"");
        quoted
    } else {
        OsString::from(sdk)
    };
    if let Some(existing) = existing
        && !existing.is_empty()
    {
        if let Some(first) = env::split_paths(existing).next()
            && normalize_path_entry(&first.to_string_lossy()) == sdk_norm
        {
            return existing.to_os_string();
        }
        let mut path = sdk_entry;
        path.push(";");
        path.push(existing);
        return path;
    }
    sdk_entry
}

fn configured_corepack_dist() -> Option<PathBuf> {
    let raw = env::var("NODE_ROUTE_COREPACK_DIST").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

const COREPACK_ENTRIES: &[&str] = &["corepack", "pnpm", "pnpx", "yarn", "yarnpkg"];

#[derive(Debug, PartialEq, Eq)]
enum CorepackSource {
    Bundled,
    Configured,
    Managed,
}

fn resolve_corepack_script(
    sdk: &Path,
    root: &Path,
    entry: &str,
) -> io::Result<(PathBuf, CorepackSource)> {
    let script_name = format!("{entry}.js");
    let bundled = sdk
        .join("node_modules")
        .join("corepack")
        .join("dist")
        .join(&script_name);
    if bundled.is_file() {
        return Ok((bundled, CorepackSource::Bundled));
    }

    if let Some(fallback) = configured_corepack_dist() {
        if !fallback.is_absolute() {
            return Err(io::Error::other(
                "NODE_ROUTE_COREPACK_DIST must be an absolute path",
            ));
        }
        let script = fallback.join(&script_name);
        if script.is_file() {
            return Ok((script, CorepackSource::Configured));
        }
        return Err(io::Error::other(format!(
            "NODE_ROUTE_COREPACK_DIST is missing {}",
            script.display()
        )));
    }

    let managed = root.join("corepack").join("dist").join(&script_name);
    if managed.is_file() {
        return Ok((managed, CorepackSource::Managed));
    }

    Err(io::Error::other(format!(
        "Corepack unavailable in {}; place standalone Corepack dist in {} or set NODE_ROUTE_COREPACK_DIST",
        sdk.display(),
        root.join("corepack").join("dist").display()
    )))
}

fn detect_entry(argv0: &OsStr) -> String {
    let path = env::current_exe().unwrap_or_else(|_| PathBuf::from(argv0));
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

fn lock_default_file(root: &Path) -> io::Result<fs::File> {
    fs::create_dir_all(root)?;
    install::validate_managed_directory(root)?;
    let locks_dir = root.join("locks");
    install::create_managed_directory(&locks_dir)?;
    win::open_lock(&locks_dir.join("default.lock"))
}

fn write_default_file(root: &Path, spec: &str) -> io::Result<()> {
    let _lock = lock_default_file(root)?;
    write_default_locked(root, spec)
}

fn write_default_locked(root: &Path, spec: &str) -> io::Result<()> {
    if spec.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
        return Err(io::Error::other(format!(
            "default Node version must not contain newlines or control characters: {spec:?}"
        )));
    }
    let path = root.join("default");
    win::write_config_atomic(&path, format!("{spec}\n").as_bytes())
        .map_err(|err| io::Error::other(format!("failed to write {}: {err}", path.display())))
}

/// Atomically initialize `<root>\default` only when it does not exist yet,
/// serialized with `write_default_file` via `locks\default.lock` so concurrent
/// installs or explicit `node-router default` updates cannot clobber each other.
#[cfg(test)]
fn init_default_file_if_absent(root: &Path, spec: &str) -> io::Result<bool> {
    let _lock = lock_default_file(root)?;
    init_default_locked(root, spec)
}

fn set_install_default(
    root: &Path,
    spec: &str,
    version: &Version,
    replace: bool,
) -> io::Result<bool> {
    let _state = lock_default_file(root)?;
    // Another manager may have retired the SDK between publication and default
    // initialization. Never publish a stale install-derived default in that case.
    let sdk_dir = install::sdk_dir(root, version);
    if !install::is_valid_sdk_dir(&sdk_dir)
        || !install::has_canonical_leaf_name(&sdk_dir).unwrap_or(false)
    {
        return Err(io::Error::other(format!(
            "Node.js v{version} is no longer installed; default unchanged"
        )));
    }
    if replace {
        write_default_locked(root, spec)?;
        Ok(true)
    } else {
        init_default_locked(root, spec)
    }
}

fn init_default_locked(root: &Path, spec: &str) -> io::Result<bool> {
    let path = root.join("default");
    match fs::symlink_metadata(&path) {
        Ok(_) => return Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(io::Error::other(format!(
                "failed to inspect {}: {err}",
                path.display()
            )));
        }
    }
    win::write_config_atomic(&path, format!("{spec}\n").as_bytes())
        .map_err(|err| io::Error::other(format!("failed to write {}: {err}", path.display())))?;
    Ok(true)
}

fn ensure_no_extra_args(
    mut args: impl Iterator<Item = OsString>,
    usage: &str,
    hint_quote_ranges: bool,
) -> io::Result<()> {
    if let Some(extra) = args.next() {
        let suffix = if hint_quote_ranges {
            " (quote version ranges containing spaces)"
        } else {
            ""
        };
        return Err(io::Error::other(format!(
            "unexpected argument {:?}; usage: {usage}{suffix}",
            extra.to_string_lossy()
        )));
    }
    Ok(())
}

fn format_default_set_message(
    default_spec: &str,
    requested_spec: &str,
    resolved: &Version,
    lts_name: Option<&str>,
) -> String {
    if default_spec != requested_spec.trim() && default_spec != resolved.to_string() {
        match lts_name {
            Some(name) => format!(
                "set default Node.js to {default_spec} (from {} -> v{resolved} {name})",
                requested_spec.trim()
            ),
            None => format!(
                "set default Node.js to {default_spec} (from {} -> v{resolved})",
                requested_spec.trim()
            ),
        }
    } else if default_spec != resolved.to_string() {
        format!("set default Node.js to {default_spec} (currently -> v{resolved})")
    } else {
        format!("set default Node.js to {default_spec}")
    }
}

fn note_shell_version_override(expected: Option<&Version>) {
    if let Ok(override_ver) = env::var("NODE_ROUTE_VERSION") {
        let trimmed = override_ver.trim();
        if !trimmed.is_empty() && expected.is_none_or(|v| trimmed != v.to_string()) {
            eprintln!(
                "node-router: note: NODE_ROUTE_VERSION={trimmed:?} is set in this shell and takes precedence over default"
            );
        }
    }
}

type DefaultChange = (VersionSelection, Option<Version>);

fn check_uninstall_default_guard(
    root: &Path,
    version: &Version,
    force: bool,
) -> io::Result<Vec<DefaultChange>> {
    let persisted = match read_persisted_default_selection(root) {
        Ok(sel) => sel,
        Err(err) if force || err.kind() == io::ErrorKind::InvalidData => {
            eprintln!(
                "node-router: warning: cannot use persisted default at {}: {err}",
                root.join("default").display()
            );
            None
        }
        Err(err) => return Err(err),
    };
    assess_defaults(
        root,
        version,
        force,
        persisted.into_iter().chain(environment_default_selection()),
    )
}

fn assess_defaults(
    root: &Path,
    version: &Version,
    force: bool,
    selections: impl IntoIterator<Item = VersionSelection>,
) -> io::Result<Vec<DefaultChange>> {
    let installed = resolve::list_installed(root)?;
    let remaining: Vec<_> = installed
        .iter()
        .filter(|v| *v != version)
        .cloned()
        .collect();
    let mut cache = None;
    let mut changes = Vec::new();
    let mut blocked = Vec::new();
    for sel in selections {
        if let Err(err) = resolve::parse_request(&sel.spec) {
            eprintln!(
                "node-router: warning: ignoring already invalid default {:?} ({}): {err}",
                sel.spec, sel.source
            );
            continue;
        }
        let before = resolve::resolve_installed_with_cache(root, &sel.spec, &installed, &mut cache);
        match before {
            Ok(Some(sdk)) if sdk.version == *version => {
                let after =
                    resolve::resolve_installed_with_cache(root, &sel.spec, &remaining, &mut cache)?
                        .map(|v| v.version);
                if after.is_none() && !force {
                    blocked.push(format!("{:?} ({})", sel.spec, sel.source));
                }
                changes.push((sel, after));
            }
            Ok(_) => {}
            Err(err) if force => eprintln!(
                "node-router: warning: could not verify default {:?} ({}): {err}",
                sel.spec, sel.source
            ),
            Err(err) => {
                return Err(io::Error::other(format!(
                    "cannot verify default {:?} ({}): {err}; run `node-router refresh` or pass --force",
                    sel.spec, sel.source
                )));
            }
        }
    }
    if !blocked.is_empty() {
        return Err(io::Error::other(format!(
            "refusing to uninstall v{version}: only installed match for default {}; change the affected default or pass --force",
            blocked.join(", ")
        )));
    }
    Ok(changes)
}

fn parse_health_version(arg: &OsStr) -> io::Result<Version> {
    arg.to_str()
        .and_then(resolve::parse_exact_version_spec)
        .ok_or_else(|| {
            io::Error::other(format!(
                "expected an exact Node.js version such as 22.23.5, got {arg:?}"
            ))
        })
}

fn run_cli(args: impl Iterator<Item = OsString>) -> io::Result<i32> {
    run_cli_with_root(args, resolve_root)
}

fn run_cli_with_root(
    mut args: impl Iterator<Item = OsString>,
    mut get_root: impl FnMut() -> io::Result<PathBuf>,
) -> io::Result<i32> {
    let sub = args
        .next()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "help".into());

    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_help(get_root().ok().as_deref());
            Ok(0)
        }
        "-V" | "--version" | "version" => {
            ensure_no_extra_args(args, "node-router --version", false)?;
            println!("node-router {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "install" | "i" => {
            let mut set_default = false;
            let mut offline = false;
            let mut raw_spec: Option<String> = None;
            for arg in args {
                let s = arg.to_string_lossy();
                if s == "-h" || s == "--help" {
                    println!("Usage: node-router install [--offline] [--default] [<spec>]");
                    return Ok(0);
                } else if s == "--offline" {
                    offline = true;
                } else if s == "--default" || s == "-d" {
                    set_default = true;
                } else if s.starts_with('-') {
                    return Err(io::Error::other(format!(
                        "unknown option {s:?}; usage: node-router install [--offline] [--default] [<spec>]"
                    )));
                } else if raw_spec.is_none() {
                    raw_spec = Some(s.trim().to_owned());
                } else {
                    return Err(io::Error::other(format!(
                        "unexpected argument {s:?}; usage: node-router install [--offline] [--default] [<spec>] (quote version ranges containing spaces)"
                    )));
                }
            }
            let spec = match raw_spec {
                Some(s) => s,
                None => {
                    let cwd = env::current_dir()?;
                    let found = find_project_version(&cwd)?.ok_or_else(|| {
                        io::Error::other(
                            "no version argument given and no .node-version or .nvmrc found",
                        )
                    })?;
                    eprintln!("node-router: using {:?} from {}", found.spec, found.source);
                    found.spec
                }
            };
            let root = get_root()?;
            let before_default_sel = read_default_selection(&root).ok().flatten();
            let before_default_ver = before_default_sel.as_ref().and_then(|sel| {
                resolve::resolve_installed_only(&root, &sel.spec)
                    .ok()
                    .flatten()
                    .map(|sdk| sdk.version)
            });

            let (version, lts_name, remote_releases) = if offline {
                let sdk = resolve::resolve_installed_only(&root, &spec)?.ok_or_else(|| {
                        io::Error::other(format!(
                            "no healthy installed SDK matches {spec:?}; offline mode cannot download. To install online, run `node-router install {spec:?}`"
                        ))
                    })?;
                eprintln!(
                    "node-router: reusing installed Node.js v{} at {} (offline)",
                    sdk.version,
                    sdk.dir.display()
                );
                (sdk.version, None, None)
            } else if let Some(local) = resolve::exact_installed_version(&root, &spec) {
                eprintln!(
                    "node-router: Node.js v{local} is already installed at {}",
                    install::sdk_dir(&root, &local).display()
                );
                (local, None, None)
            } else {
                let (resolved, releases, lts) =
                    resolve::resolve_remote_with_releases(&root, &spec)?;
                let outcome = install::install_version_with_status(&root, &resolved)?;
                if outcome.already_installed {
                    eprintln!(
                        "node-router: Node.js v{resolved} is already installed at {}",
                        outcome.dir.display()
                    );
                }
                (resolved, lts, Some(releases))
            };

            if let Some(releases) = remote_releases.as_deref()
                && let Some(latest) = resolve::latest_same_major_release(releases, version.major)
                && latest > version
            {
                eprintln!(
                    "node-router: note: newer {}.x release v{latest} is available; run `node-router install {}` to get latest security fixes",
                    version.major, version.major
                );
            }

            let derived_default = resolve::derive_default_spec(&spec, &version)?;
            let has_env_default = env::var("NODE_ROUTE_DEFAULT")
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false);

            if set_default {
                set_install_default(&root, &derived_default, &version, true)?;
                eprintln!(
                    "node-router: {}",
                    format_default_set_message(
                        &derived_default,
                        &spec,
                        &version,
                        lts_name.as_deref()
                    )
                );
                if has_env_default && let Ok(env_default) = env::var("NODE_ROUTE_DEFAULT") {
                    eprintln!(
                        "node-router: note: NODE_ROUTE_DEFAULT={:?} is set in this shell and overrides {}",
                        env_default.trim(),
                        root.join("default").display()
                    );
                }
                note_shell_version_override(Some(&version));
            } else if !has_env_default
                && set_install_default(&root, &derived_default, &version, false)?
            {
                eprintln!(
                    "node-router: {}",
                    format_default_set_message(
                        &derived_default,
                        &spec,
                        &version,
                        lts_name.as_deref()
                    )
                );
                note_shell_version_override(Some(&version));
            } else if let Some(def) = before_default_sel {
                let after_default_ver = resolve::resolve_installed_only(&root, &def.spec)
                    .ok()
                    .flatten()
                    .map(|sdk| sdk.version);
                if after_default_ver != before_default_ver {
                    if let Some(after_ver) = &after_default_ver {
                        match &before_default_ver {
                            Some(before_ver) => eprintln!(
                                "node-router: default ({}) now resolves to v{after_ver} (was v{before_ver})",
                                def.spec
                            ),
                            None => eprintln!(
                                "node-router: default ({}) now resolves to v{after_ver}",
                                def.spec
                            ),
                        }
                        note_shell_version_override(Some(after_ver));
                    }
                } else if let Some(def_ver) = &after_default_ver
                    && def_ver.major == version.major
                    && version > *def_ver
                {
                    eprintln!(
                        "node-router: note: default is still pinned to {} (v{def_ver}); run `node-router default {}` to track {}.x or `node-router default {version}` to switch",
                        def.spec, version.major, version.major
                    );
                }
            }
            Ok(0)
        }
        "gc" => {
            let dry = match args.next().as_deref() {
                None => false,
                Some(arg) if arg == "--dry-run" => true,
                Some(arg) if arg == "-h" || arg == "--help" => {
                    println!("Usage: node-router gc [--dry-run]");
                    return Ok(0);
                }
                Some(_) => return Err(io::Error::other("usage: node-router gc [--dry-run]")),
            };
            ensure_no_extra_args(args, "node-router gc [--dry-run]", false)?;
            install::garbage_collect(&get_root()?, dry)
        }
        "uninstall" | "rm" | "remove" => {
            let mut force = false;
            let mut raw_ver: Option<String> = None;
            for arg in args {
                let s = arg.to_string_lossy();
                if s == "-h" || s == "--help" {
                    println!("Usage: node-router uninstall [--force] <exact-version>");
                    return Ok(0);
                } else if s == "--force" || s == "-f" {
                    force = true;
                } else if s.starts_with('-') {
                    return Err(io::Error::other(format!(
                        "unknown option {s:?}; usage: node-router uninstall [--force] <exact-version>"
                    )));
                } else if raw_ver.is_none() {
                    raw_ver = Some(s.into_owned());
                } else {
                    return Err(io::Error::other(format!(
                        "unexpected argument {s:?}; usage: node-router uninstall [--force] <exact-version>"
                    )));
                }
            }
            let raw_str = raw_ver.ok_or_else(|| {
                io::Error::other("usage: node-router uninstall [--force] <exact-version>")
            })?;
            let version = Version::parse(&raw_str).map_err(io::Error::other)?;
            let root = get_root()?;
            let (removed, changes) = install::uninstall_guarded(&root, &version, || {
                check_uninstall_default_guard(&root, &version, force)
            })?;
            match removed {
                install::Removal::Complete => println!("Uninstalled Node.js v{version}"),
                install::Removal::Pending(path, err) => {
                    println!("Uninstalled Node.js v{version} (pending cleanup)");
                    eprintln!(
                        "node-router: {}: {err}; run `node-router gc` to retry",
                        path.display()
                    );
                }
            }
            for (def, after_default) in changes {
                match after_default {
                    Some(fallback) if fallback < version => {
                        eprintln!(
                            "node-router: warning: default ({}) now falls back to older v{fallback} (was v{version})",
                            def.spec
                        );
                    }
                    Some(next) => {
                        eprintln!(
                            "node-router: note: default ({}) now resolves to v{next} (was v{version})",
                            def.spec
                        );
                    }
                    None => {
                        eprintln!(
                            "node-router: warning: default {:?} ({}) no longer matches an installed version; run `node-router default <version>` or `node-router install {}`",
                            def.spec, def.source, def.spec
                        );
                    }
                }
            }
            Ok(0)
        }
        "list" | "ls" => {
            if let Some(arg) = args.next() {
                let s = arg.to_string_lossy();
                if s == "-h" || s == "--help" {
                    println!("Usage: node-router list");
                    return Ok(0);
                }
                return Err(io::Error::other(format!(
                    "unexpected argument {s:?}; usage: node-router list"
                )));
            }
            let root = get_root()?;
            let scan = resolve::list_installed_scan(&root)?;
            let installed = scan.installed;
            let incomplete = scan.incomplete;
            let project_sel = env::current_dir().and_then(|cwd| select_project_or_override(&cwd));
            let default_sel = read_default_selection(&root);
            let mut releases_cache = None;
            // Keep the reason for a missing tag. If active falls back to default, resolve
            // and diagnose that source just once, even when reading the default failed.
            let mut errors = std::collections::BTreeMap::<String, Vec<String>>::new();
            let mut inspect =
                |label: &str, selection: io::Result<Option<VersionSelection>>| match selection {
                    Ok(Some(sel)) => match resolve::resolve_installed_with_cache(
                        &root,
                        &sel.spec,
                        &installed,
                        &mut releases_cache,
                    ) {
                        Ok(Some(sdk)) => Some((sel, sdk.version)),
                        Ok(None) => {
                            eprintln!(
                                "node-router: {label} requests {:?} ({}), which is not installed",
                                sel.spec, sel.source
                            );
                            None
                        }
                        Err(err) => {
                            errors
                                .entry(err.to_string())
                                .or_default()
                                .push(format!("{label} {:?} ({})", sel.spec, sel.source));
                            None
                        }
                    },
                    Ok(None) => {
                        eprintln!("node-router: {label}: not configured");
                        None
                    }
                    Err(err) => {
                        errors
                            .entry(err.to_string())
                            .or_default()
                            .push(label.to_owned());
                        None
                    }
                };
            let default_match = inspect("default", default_sel);
            let active_match = match project_sel {
                Ok(None) => default_match.clone(),
                project => inspect("current directory", project),
            };
            for (reason, affected) in errors {
                eprintln!("node-router: {}: {reason}", affected.join("; "));
            }
            if installed.is_empty() {
                println!(
                    "No Node.js versions installed in {}",
                    root.join("versions").display()
                );
                if resolve::is_legacy_vfox_cache(&root) {
                    eprintln!("node-router: hint: {}", resolve::legacy_vfox_hint(&root));
                }
            }
            // Opportunistically read local node-releases.json for same-major patch update hints (never network).
            let cached_releases = releases_cache
                .unwrap_or_else(|| resolve::load_cached_releases(&root))
                .ok();
            let mut highest_by_major: HashMap<u64, &Version> = HashMap::new();
            for v in &installed {
                highest_by_major
                    .entry(v.major)
                    .and_modify(|cur| {
                        if v > *cur {
                            *cur = v;
                        }
                    })
                    .or_insert(v);
            }

            for v in installed.iter().rev() {
                let mut tags = Vec::new();
                let is_active = active_match.as_ref().is_some_and(|(_, ver)| ver == v);
                let is_default = default_match.as_ref().is_some_and(|(_, ver)| ver == v);
                if is_active {
                    tags.push("active");
                }
                if is_default {
                    tags.push("default");
                }
                let highest_local = highest_by_major.get(&v.major).copied();
                let mut hint = String::new();
                if highest_local == Some(v) {
                    if let Some(releases) = cached_releases.as_deref()
                        && let Some(latest) = resolve::latest_same_major_release(releases, v.major)
                        && latest > *v
                    {
                        hint = format!("  [inventory: v{latest} available on same major]");
                    }
                } else if (is_active || is_default)
                    && let Some(hl) = highest_local
                    && hl > v
                {
                    hint = format!("  [inventory: v{hl} installed on same major]");
                }
                if let Some(releases) = &cached_releases {
                    for (label, selection) in [
                        ("default", &default_match),
                        ("current directory", &active_match),
                    ] {
                        let Some((sel, version)) = selection else {
                            continue;
                        };
                        if version != v
                            || (label == "current directory"
                                && default_match.as_ref().is_some_and(|(def, _)| def == sel))
                        {
                            continue;
                        }
                        if let Some(advice) =
                            diagnostics::update_advice(sel, version, releases, &installed)
                        {
                            hint.push_str(&format!(
                                "  [{label} {:?}: {}]",
                                sel.spec, advice.summary
                            ));
                        }
                    }
                }
                if tags.is_empty() {
                    println!("  v{v}{hint}");
                } else {
                    println!("* v{v} ({}){hint}", tags.join(", "));
                }
            }
            if !incomplete.is_empty() {
                let plural = if incomplete.len() == 1 { "y" } else { "ies" };
                eprintln!(
                    "node-router: note: {} incomplete SDK director{plural} ignored in {}; run `node-router doctor` for details",
                    incomplete.len(),
                    root.join("versions").display()
                );
            }
            Ok(0)
        }
        "default" => {
            if let Some(arg) = args.next() {
                let s = arg.to_string_lossy();
                if s == "-h" || s == "--help" {
                    println!("Usage: node-router default [<spec>]");
                    return Ok(0);
                }
                ensure_no_extra_args(args, "node-router default [<spec>]", true)?;
                let spec = s.trim().to_owned();
                let req = resolve::parse_request(&spec)?;
                let root = get_root()?;
                write_default_file(&root, &spec)?;
                let installed = resolve::list_installed(&root)?;
                let mut releases_cache = None;
                let mut resolved_ver = None;
                match resolve::resolve_installed_with_cache(
                    &root,
                    &spec,
                    &installed,
                    &mut releases_cache,
                ) {
                    Ok(Some(sdk)) => {
                        println!(
                            "Default Node.js set to {spec} (currently -> v{})",
                            sdk.version
                        );
                        resolved_ver = Some(sdk.version);
                    }
                    Ok(None) => {
                        println!("Default Node.js set to {spec}");
                        eprintln!(
                            "node-router: warning: no installed version currently matches {spec:?}; run `node-router install {spec}`"
                        );
                    }
                    Err(err) => {
                        println!("Default Node.js set to {spec}");
                        eprintln!("node-router: note: {err}");
                    }
                }
                if matches!(req, resolve::Request::Lts(resolve::LtsTarget::Any)) {
                    eprintln!(
                        "node-router: note: \"lts/*\" tracks the latest LTS major line and requires node-releases.json; use a major version like \"22\" to stay on one major line"
                    );
                }
                if let Some(ver) = &resolved_ver {
                    let highest_local = installed
                        .iter()
                        .filter(|v| v.major == ver.major)
                        .max()
                        .cloned();
                    if let Some(hl) = highest_local
                        && hl > *ver
                    {
                        eprintln!(
                            "node-router: note: newer {}.x version v{hl} is already installed; run `node-router default {}` to track {}.x",
                            ver.major, ver.major, ver.major
                        );
                    } else if let Ok(releases) =
                        releases_cache.unwrap_or_else(|| resolve::load_cached_releases(&root))
                        && let Some(latest) =
                            resolve::latest_same_major_release(&releases, ver.major)
                        && latest > *ver
                    {
                        eprintln!(
                            "node-router: note: newer {}.x release v{latest} is available; run `node-router install {}`",
                            ver.major, ver.major
                        );
                    }
                }
                if let Ok(env_default) = env::var("NODE_ROUTE_DEFAULT")
                    && !env_default.trim().is_empty()
                {
                    eprintln!(
                        "node-router: note: NODE_ROUTE_DEFAULT={:?} is set in this shell and overrides {}",
                        env_default.trim(),
                        root.join("default").display()
                    );
                }
                note_shell_version_override(resolved_ver.as_ref());
            } else {
                let root = get_root()?;
                match read_default_selection(&root)? {
                    Some(def) => match resolve::resolve_installed_only(&root, &def.spec) {
                        Ok(Some(sdk)) => {
                            println!("{} ({}) -> v{}", def.spec, def.source, sdk.version);
                        }
                        Ok(None) => {
                            println!("{} ({}) -> (not installed)", def.spec, def.source);
                            eprintln!("node-router: hint: run `node-router install {}`", def.spec);
                        }
                        Err(err) => {
                            println!("{} ({})", def.spec, def.source);
                            eprintln!("node-router: note: {err}");
                        }
                    },
                    None => println!("(no default configured)"),
                }
            }
            Ok(0)
        }
        "current" => {
            if let Some(arg) = args.next() {
                let s = arg.to_string_lossy();
                if s == "-h" || s == "--help" {
                    println!("Usage: node-router current");
                    return Ok(0);
                }
                return Err(io::Error::other(format!(
                    "unexpected argument {s:?}; usage: node-router current"
                )));
            }
            let root = get_root()?;
            let cwd = env::current_dir()?;
            let selection = select_version(&cwd, &root)?;
            let resolved = resolve::resolve_installed_only(&root, &selection.spec)?;
            println!("Request : {} ({})", selection.spec, selection.source);
            println!("Root    : {}", root.display());
            match resolved {
                Some(sdk) => {
                    println!("Version : v{}", sdk.version);
                    println!("Node    : {}", sdk.dir.join("node.exe").display());
                }
                None => {
                    println!("Version : (not installed)");
                    if let Some((dir, reason)) =
                        resolve::exact_incomplete_sdk_dir(&root, &selection.spec)
                    {
                        let ver = resolve::parse_exact_version_spec(&selection.spec)
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| selection.spec.trim().to_owned());
                        eprintln!(
                            "node-router: hint: incomplete SDK at {} ({reason}); run `node-router repair {ver}` to preserve it and install a clean copy",
                            dir.display()
                        );
                    } else {
                        eprintln!(
                            "node-router: hint: run `node-router install {}`",
                            selection.spec.trim()
                        );
                    }
                    return Ok(1);
                }
            }
            Ok(0)
        }
        "refresh" => {
            if let Some(arg) = args.next() {
                let s = arg.to_string_lossy();
                if s == "-h" || s == "--help" {
                    println!("Usage: node-router refresh");
                    return Ok(0);
                }
                return Err(io::Error::other(format!(
                    "unexpected argument {s:?}; usage: node-router refresh"
                )));
            }
            let root = get_root()?;
            let releases = resolve::fetch_and_cache_releases(&root, true)?;
            let latest_lts = resolve::latest_lts_release(&releases)
                .map(|r| format!("{} ({})", r.version, r.lts_name().unwrap_or("")))
                .unwrap_or_else(|| "unknown".into());
            println!(
                "Updated {} ({} releases, latest LTS: {latest_lts})",
                root.join("node-releases.json").display(),
                releases.len()
            );
            if let Ok(installed) = resolve::list_installed(&root) {
                let updates = resolve::same_major_updates(&installed, &releases);
                if !updates.is_empty() {
                    println!("Updates available (same major):");
                    for (local, remote) in updates {
                        println!(
                            "  {}.x: v{local} -> v{remote}  (run `node-router install {}`)",
                            local.major, local.major
                        );
                    }
                }
            }
            Ok(0)
        }
        "doctor" => {
            const USAGE: &str = "node-router doctor [--deep [<exact-version>]]";
            let Some(arg) = args.next() else {
                return run_doctor(&get_root()?);
            };
            match arg.to_str() {
                Some("-h" | "--help") => {
                    println!("Usage: {USAGE}");
                    Ok(0)
                }
                Some("--deep") => {
                    let exact = args
                        .next()
                        .map(|arg| parse_health_version(&arg))
                        .transpose()?;
                    ensure_no_extra_args(args, USAGE, false)?;
                    let root = get_root()?;
                    let version = match exact {
                        Some(version) => version,
                        None => {
                            let selected = select_version(&env::current_dir()?, &root)?;
                            if let Some(version) = resolve::parse_exact_version_spec(&selected.spec)
                            {
                                version
                            } else {
                                resolve::resolve_installed_only(&root, &selected.spec)?
                                    .ok_or_else(|| io::Error::other(format!("no installed SDK matches {:?}; specify an exact version with --deep to check an incomplete SDK", selected.spec)))?.version
                            }
                        }
                    };
                    let count = install::health::check(&root, &version)?;
                    println!(
                        "[OK] v{version}: {count} official distribution files match byte for byte. Additional files and runtime execution were not checked."
                    );
                    Ok(0)
                }
                _ => Err(io::Error::other(format!(
                    "unexpected argument {arg:?}; usage: {USAGE}"
                ))),
            }
        }
        "repair" => {
            const USAGE: &str = "node-router repair <exact-version>";
            let arg = args
                .next()
                .ok_or_else(|| io::Error::other(format!("usage: {USAGE}")))?;
            if arg == "-h" || arg == "--help" {
                println!(
                    "Usage: {USAGE} (preserves the old SDK and global packages in repair-backups)"
                );
                return Ok(0);
            }
            let version = parse_health_version(&arg)?;
            ensure_no_extra_args(args, USAGE, false)?;
            let backup = install::health::repair(&get_root()?, &version)?;
            println!(
                "Repaired v{version}. Original SDK and global packages retained at {}",
                backup.display()
            );
            Ok(0)
        }
        "setup" => {
            let exe = env::current_exe()?;
            let mut force = false;
            let mut target_dir: Option<PathBuf> = None;
            for arg in args {
                let s = arg.to_string_lossy();
                if s == "--force" || s == "-f" {
                    force = true;
                } else if s == "-h" || s == "--help" {
                    println!("Usage: node-router setup [--force] [<bin-dir>]");
                    return Ok(0);
                } else if s.starts_with('-') {
                    return Err(io::Error::other(format!(
                        "unknown option {s:?}; usage: node-router setup [--force] [<bin-dir>]"
                    )));
                } else if target_dir.is_none() {
                    let p = PathBuf::from(&arg);
                    if !p.is_absolute() {
                        return Err(io::Error::other(
                            "setup target directory must be an absolute path",
                        ));
                    }
                    target_dir = Some(p);
                } else {
                    return Err(io::Error::other(format!(
                        "unexpected argument {s:?}; usage: node-router setup [--force] [<bin-dir>]"
                    )));
                }
            }
            let bin_dir = match target_dir {
                Some(p) => p,
                None => exe
                    .parent()
                    .ok_or_else(|| io::Error::other("cannot determine executable directory"))?
                    .to_path_buf(),
            };
            let report = setup_shims(&exe, &bin_dir, force)?;
            println!(
                "Shims ready in {} ({} hardlinked, {} copied)",
                bin_dir.display(),
                report.linked,
                report.copied
            );
            if !report.busy_files.is_empty() {
                println!(
                    "Note: {} busy shim(s) retained as .old.* backup ({}); close processes using them and rerun `node-router setup` to clean up.",
                    report.busy_files.len(),
                    report.busy_files.join(", ")
                );
            }
            if report.cleaned_old > 0 {
                println!(
                    "Cleaned {} stale .old.* shim backup(s).",
                    report.cleaned_old
                );
            }
            println!(
                "Ensure {} is ahead of other Node paths in PATH.",
                bin_dir.display()
            );
            // Post-setup health check: alert immediately if default Node is missing or legacy env lingers
            match get_root() {
                Ok(root) => {
                    if resolve::is_legacy_vfox_cache(&root) {
                        eprintln!("node-router: warning: {}", resolve::legacy_vfox_hint(&root));
                    } else {
                        match read_default_selection(&root) {
                            Ok(Some(def)) => {
                                match resolve::resolve_installed_only(&root, &def.spec) {
                                    Ok(Some(_)) => {}
                                    Ok(None) => {
                                        eprintln!(
                                            "node-router: warning: default {:?} ({}) is not installed yet; run `node-router install {}`",
                                            def.spec, def.source, def.spec
                                        );
                                    }
                                    Err(err) => {
                                        eprintln!(
                                            "node-router: note: could not verify default {:?} ({}): {err}",
                                            def.spec, def.source
                                        );
                                    }
                                }
                            }
                            Ok(None) => {
                                eprintln!(
                                    "node-router: note: no default Node.js configured yet; run `node-router install lts/*`"
                                );
                            }
                            Err(err) => {
                                eprintln!(
                                    "node-router: warning: invalid default configuration: {err}"
                                );
                            }
                        }
                    }
                }
                Err(_) => {
                    eprintln!(
                        "node-router: note: set NODE_ROUTE_ROOT or LOCALAPPDATA before installing Node.js versions"
                    );
                }
            }
            Ok(0)
        }
        other => Err(io::Error::other(format!(
            "unknown subcommand {other:?}; run `node-router --help`"
        ))),
    }
}

fn print_help(root: Option<&Path>) {
    let root_display = root
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "%LOCALAPPDATA%\\NodeRouter (unresolved)".to_owned());
    println!(
        "\
node-router {ver} - Self-contained Windows Node.js version manager & router

USAGE:
  node-router install [--offline] [--default] [<spec>] Install online, or reuse a matching installed SDK with --offline
  node-router uninstall [--force] <ver>    Remove an installed Node.js version
  node-router gc [--dry-run]               List or clean retired SDK staging directories
  node-router list                         List installed Node.js versions (alias: ls)
  node-router default [<spec>]             Show or set the default version spec
  node-router current                      Show resolved Node.js version for current directory
  node-router doctor                       Check SDK structure, default, and PATH (offline)
  node-router doctor --deep [<version>]    Compare official SDK file contents, without executing them
  node-router repair <exact-version>       Install a clean SDK, keeping the original including globals
  node-router refresh                      Refresh cached node-releases.json for LTS lookup
  node-router setup [--force] [<bin-dir>]  Create/update hardlinked shims (node, npm, npx, ...)

DATA ROOT:
  {root_display} (override with NODE_ROUTE_ROOT)

ENVIRONMENT:
  NODE_ROUTE_ROOT                 Data directory (default: %LOCALAPPDATA%\\NodeRouter)
  NODE_ROUTE_VERSION              Temporary version override for current terminal window
  NODE_ROUTE_DEFAULT              Default version spec override (over `<root>\\default`)
  NODE_ROUTE_AUTO_INSTALL=1       Auto-install missing Node.js version on command invocation
  NODE_ROUTE_MIRROR               HTTPS release mirror URL (default: https://nodejs.org/dist)
  NODE_ROUTE_SHASUM_FROM_MIRROR=1 Fetch SHASUMS256.txt from mirror instead of nodejs.org
  NODE_ROUTE_ALLOW_INSECURE_HTTP=1 Allow plain http:// in NODE_ROUTE_MIRROR (not recommended)
  NODE_ROUTE_COREPACK_DIST        Standalone Corepack dist directory (for Node 25+)",
        ver = env!("CARGO_PKG_VERSION"),
    );
}

fn validate_nodeenv_target(arg: Option<OsString>) -> io::Result<PathBuf> {
    let target = PathBuf::from(arg.unwrap_or_default());
    if !target.is_absolute() {
        return Err(io::Error::other(
            "nodeenv requires an absolute executable path",
        ));
    }
    Ok(target)
}

fn run_shim(root: &Path, entry: &str, mut args: impl Iterator<Item = OsString>) -> io::Result<i32> {
    if !SHIM_NAMES.contains(&entry) {
        return Err(io::Error::other(format!(
            "unrecognized shim name {entry:?}; rename to node-router.exe for CLI commands or run `node-router setup`"
        )));
    }
    let nodeenv_target = if entry == "nodeenv" {
        Some(validate_nodeenv_target(args.next())?)
    } else {
        None
    };
    let cwd = env::current_dir()?;
    let selection = select_version(&cwd, root)?;
    let resolved = resolve::resolve(root, &selection.spec, &selection.source)?;
    let sdk = &resolved.dir;
    let node = sdk.join("node.exe");

    let mut command = match entry {
        "nodeenv" => Command::new(nodeenv_target.expect("validated above")),
        "npm" | "npx" => {
            let cli_js = sdk
                .join("node_modules")
                .join("npm")
                .join("bin")
                .join(format!("{entry}-cli.js"));
            if !cli_js.is_file() {
                return Err(io::Error::other(format!(
                    "{entry} CLI not found at {}",
                    cli_js.display()
                )));
            }
            let mut cmd = Command::new(&node);
            cmd.arg(cli_js);
            cmd
        }
        name if COREPACK_ENTRIES.contains(&name) => {
            let (script, _) = resolve_corepack_script(sdk, root, entry)?;
            let mut cmd = Command::new(&node);
            cmd.arg(script);
            cmd
        }
        "node" => Command::new(&node),
        other => {
            return Err(io::Error::other(format!(
                "unrecognized shim name {other:?}; rename to node-router.exe for CLI commands or run `node-router setup`"
            )));
        }
    };

    let path = prepend_path(sdk, env::var_os("PATH").as_deref());
    command
        .args(args)
        .env("PATH", path)
        .env("NODE_ROUTE_VERSION", resolved.version.to_string());

    // The SDK is first on PATH: npm scripts and nodeenv children may invoke a
    // bundled wrapper directly without re-entering this router.
    for key in ["COREPACK_DEFAULT_TO_LATEST", "COREPACK_ENABLE_AUTO_PIN"] {
        if env::var_os(key).is_none() {
            command.env(key, "0");
        }
    }

    win::install_ctrl_handler();
    let status = command
        .status()
        .map_err(|err| io::Error::other(format!("failed to execute {entry}: {err}")))?;
    Ok(status.code().unwrap_or(1))
}

fn run() -> io::Result<i32> {
    let mut args = env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let entry = detect_entry(&argv0);
    if entry == "node-router" || entry.starts_with("node-router-") {
        run_cli(args)
    } else {
        let root = resolve_root()?;
        run_shim(&root, &entry, args)
    }
}

fn main() {
    match run() {
        Ok(code) => process::exit(code),
        Err(err) => {
            eprintln!("node-router: {err}");
            process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepends_and_deduplicates_path() {
        let sdk = Path::new(r"C:\Users\me\AppData\Local\NodeRouter\versions\v22.22.2");
        assert_eq!(
            prepend_path(sdk, Some(OsStr::new(r"C:\Windows\System32"))),
            OsString::from(
                r"C:\Users\me\AppData\Local\NodeRouter\versions\v22.22.2;C:\Windows\System32"
            )
        );
        // Already at head (case-insensitive, slash-insensitive & trailing slash insensitive)
        let existing =
            OsStr::new(r"c:/users/me/appdata/local/noderouter/versions/v22.22.2/;C:\Windows");
        assert_eq!(prepend_path(sdk, Some(existing)), existing.to_os_string());
        // SDK path containing semicolon is quoted to avoid breaking PATH splitting
        let semi_sdk = Path::new(r"C:\Users\a;b\NodeRouter\versions\v22.22.2");
        assert_eq!(
            prepend_path(semi_sdk, Some(OsStr::new(r"C:\Windows"))),
            OsString::from(r#""C:\Users\a;b\NodeRouter\versions\v22.22.2";C:\Windows"#)
        );
        assert_eq!(
            prepend_path(
                semi_sdk,
                Some(OsStr::new(
                    r#""C:\Users\a;b\NodeRouter\versions\v22.22.2";C:\Windows"#
                ))
            ),
            OsString::from(r#""C:\Users\a;b\NodeRouter\versions\v22.22.2";C:\Windows"#)
        );
        // Empty existing PATH
        assert_eq!(prepend_path(sdk, None), OsString::from(sdk));
        assert_eq!(prepend_path(sdk, Some(OsStr::new(""))), OsString::from(sdk));
    }

    #[test]
    fn version_file_precedence_and_ancestors() {
        let base = env::temp_dir().join(format!("node-router-test-proj-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        let child = base.join("packages").join("web");
        fs::create_dir_all(&child).unwrap();

        fs::write(base.join(".nvmrc"), "# comment\nlts/jod # inline\n").unwrap();
        let found = find_project_version(&child).unwrap().unwrap();
        assert_eq!(found.spec, "lts/jod");

        // .node-version beats .nvmrc in same directory
        fs::write(base.join(".node-version"), "22.22.2\n").unwrap();
        let found = find_project_version(&child).unwrap().unwrap();
        assert_eq!(found.spec, "22.22.2");

        // Closer ancestor beats parent
        fs::write(child.join(".nvmrc"), "24\n").unwrap();
        let found = find_project_version(&child).unwrap().unwrap();
        assert_eq!(found.spec, "24");

        // Unreadable .node-version (e.g. PermissionDenied on Windows) must fail with path context
        // instead of silently falling back to .nvmrc or parent versions.
        let blocked = child.join(".node-version");
        fs::create_dir(&blocked).unwrap();
        let err = find_project_version(&child).unwrap_err();
        assert!(
            err.to_string().contains(&blocked.display().to_string()),
            "{err}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolves_corepack_from_bundled_then_managed_dir() {
        let base = env::temp_dir().join(format!("node-router-test-cp-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        let sdk = base.join("versions").join("v25.0.0");
        fs::create_dir_all(&sdk).unwrap();

        // Managed fallback: <root>\corepack\dist\pnpm.js
        let managed_dist = base.join("corepack").join("dist");
        fs::create_dir_all(&managed_dist).unwrap();
        let managed_pnpm = managed_dist.join("pnpm.js");
        fs::write(&managed_pnpm, b"// managed").unwrap();

        // Only test when NODE_ROUTE_COREPACK_DIST is not overriding in env
        if env::var_os("NODE_ROUTE_COREPACK_DIST").is_none() {
            assert_eq!(
                resolve_corepack_script(&sdk, &base, "pnpm").unwrap(),
                (managed_pnpm, CorepackSource::Managed)
            );
        }

        // Bundled takes priority over everything
        let bundled_dist = sdk.join("node_modules").join("corepack").join("dist");
        fs::create_dir_all(&bundled_dist).unwrap();
        let bundled_pnpm = bundled_dist.join("pnpm.js");
        fs::write(&bundled_pnpm, b"// bundled").unwrap();
        assert_eq!(
            resolve_corepack_script(&sdk, &base, "pnpm").unwrap(),
            (bundled_pnpm, CorepackSource::Bundled)
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_refuses_foreign_binaries_unless_forced_and_cleans_stale_old() {
        let base = env::temp_dir().join(format!("node-router-test-setup-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        let src_dir = base.join("src");
        let bin_dir = base.join("bin");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        // Fake master containing the embedded ownership marker
        let master_src = src_dir.join("node-router.exe");
        let mut fake_router = b"MZ_FAKE_ROUTER_".to_vec();
        fake_router.extend_from_slice(BINARY_MARKER);
        fs::write(&master_src, &fake_router).unwrap();
        assert!(is_node_router_binary(&master_src).unwrap());

        // Foreign node.exe without marker
        let foreign_node = bin_dir.join("node.exe");
        fs::write(&foreign_node, b"MZ_FOREIGN_NODE_BINARY").unwrap();
        assert!(!is_node_router_binary(&foreign_node).unwrap());

        // Without --force: setup must abort before modifying anything (including no stray lock file)
        let err = setup_shims(&master_src, &bin_dir, false).unwrap_err();
        assert!(err.to_string().contains("refusing to overwrite"));
        assert_eq!(fs::read(&foreign_node).unwrap(), b"MZ_FOREIGN_NODE_BINARY");
        assert!(!bin_dir.join("npm.exe").exists());
        assert!(!bin_dir.join(".node-router.setup.lock").exists());

        // Stale .old.* backup present
        let stale = bin_dir.join(".npx.exe.old.99999");
        fs::write(&stale, &fake_router).unwrap();
        let unrelated = bin_dir.join(".unrelated.exe.old.123");
        fs::write(&unrelated, &fake_router).unwrap();
        let foreign_backup = bin_dir.join(".node.exe.old.123");
        fs::write(&foreign_backup, b"MZ foreign NODE_ROUTE_COREPACK_DIST").unwrap();
        let pending = bin_dir.join(".node.exe.pending.123.0");
        fs::write(&pending, &fake_router).unwrap();

        // With --force: succeeds and cleans stale .old.*
        let report = setup_shims(&master_src, &bin_dir, true).unwrap();
        assert_eq!(report.linked + report.copied, SHIM_NAMES.len());
        assert_eq!(report.cleaned_old, 1);
        assert!(!stale.exists());
        assert_eq!(fs::read(&unrelated).unwrap(), fake_router);
        assert_eq!(
            fs::read(&foreign_backup).unwrap(),
            b"MZ foreign NODE_ROUTE_COREPACK_DIST"
        );
        assert_eq!(fs::read(&pending).unwrap(), fake_router);
        assert!(is_node_router_binary(&foreign_node).unwrap());

        // Subsequent setup without --force succeeds because files are now owned by node-router
        let report2 = setup_shims(&master_src, &bin_dir, false).unwrap();
        assert_eq!(report2.linked + report2.copied, SHIM_NAMES.len());

        // A directory named `node.exe` must be rejected even with --force and never renamed aside
        let dir_conflict_bin = base.join("bin-dir-conflict");
        fs::create_dir_all(dir_conflict_bin.join("node.exe")).unwrap();
        let err_dir = setup_shims(&master_src, &dir_conflict_bin, true).unwrap_err();
        assert!(
            err_dir
                .to_string()
                .contains("refusing to replace directory")
        );
        assert!(dir_conflict_bin.join("node.exe").is_dir());
        assert!(!dir_conflict_bin.join("npm.exe").exists());
        assert!(!dir_conflict_bin.join(".node-router.setup.lock").exists());

        // Pre-existing leftover stage dir with current PID must not block setup
        let leftover_stage = bin_dir.join(format!(".node-router.setup.{}.0", process::id()));
        fs::create_dir(&leftover_stage).unwrap();
        let report3 = setup_shims(&master_src, &bin_dir, false).unwrap();
        assert_eq!(report3.linked + report3.copied, SHIM_NAMES.len());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_does_not_treat_symlinked_master_as_same_master() {
        let base = env::temp_dir().join(format!("node-router-test-sym-master-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        let src_dir = base.join("src");
        let bin_dir = base.join("bin");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        let master_src = src_dir.join("node-router.exe");
        let fake_router = [b"MZ", BINARY_MARKER.as_slice()].concat();
        fs::write(&master_src, &fake_router).unwrap();

        let sym_master = bin_dir.join("node-router.exe");
        match std::os::windows::fs::symlink_file(&master_src, &sym_master) {
            Err(err) if err.raw_os_error() == Some(1314) => {
                let _ = fs::remove_dir_all(&base);
                return;
            }
            result => result.unwrap(),
        }

        // Without --force: must refuse the symlink and leave no lock file or shims
        let err = setup_shims(&master_src, &bin_dir, false).unwrap_err();
        assert!(err.to_string().contains("existing symlink"), "{err}");
        assert!(!bin_dir.join(".node-router.setup.lock").exists());
        assert!(!bin_dir.join("node.exe").exists());

        // With --force: replaces symlink with a regular standalone copy
        setup_shims(&master_src, &bin_dir, true).unwrap();
        assert!(
            !fs::symlink_metadata(&sym_master)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&sym_master).unwrap(), fake_router);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn default_write_does_not_follow_destination_or_temp_symlinks() {
        use std::os::windows::fs::symlink_file;

        let root =
            env::temp_dir().join(format!("node-router-test-default-write-{}", process::id()));
        fs::create_dir(&root).unwrap();
        let target = root.join("default");
        let external = root.join("unrelated.txt");
        fs::write(&external, b"unchanged").unwrap();
        match symlink_file(&external, &target) {
            Err(err) if err.raw_os_error() == Some(1314) => {
                fs::remove_dir_all(root).unwrap();
                return;
            }
            result => result.unwrap(),
        }
        assert!(write_default_file(&root, "22.22.2").is_err());
        assert_eq!(fs::read(&external).unwrap(), b"unchanged");

        fs::remove_file(&target).unwrap();
        let temp = root.join(format!(".default.{}.0.tmp", process::id()));
        symlink_file(&external, &temp).unwrap();
        fs::hard_link(&external, &target).unwrap();
        write_default_file(&root, "22.22.2").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"22.22.2\n");
        assert_eq!(fs::read(&external).unwrap(), b"unchanged");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn init_default_file_if_absent_is_atomic_and_preserves_existing() {
        let root = env::temp_dir().join(format!("node-router-test-init-default-{}", process::id()));
        let _ = fs::remove_dir_all(&root);

        // Concurrent initializers must succeed with exactly one winner and never overwrite
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let mut handles = Vec::new();
        for ver in ["20.19.0", "22.22.2", "24.1.0"] {
            let r = root.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                init_default_file_if_absent(&r, ver).unwrap()
            }));
        }
        let winners: usize = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|&ok| ok)
            .count();
        assert_eq!(winners, 1);

        let chosen = fs::read_to_string(root.join("default")).unwrap();
        assert!(["20.19.0\n", "22.22.2\n", "24.1.0\n"].contains(&chosen.as_str()));

        // Subsequent init must not overwrite explicit or previously initialized default
        assert!(!init_default_file_if_absent(&root, "99.0.0").unwrap());
        assert_eq!(fs::read_to_string(root.join("default")).unwrap(), chosen);

        // Explicit write_default_file still updates cleanly
        write_default_file(&root, "22.22.2").unwrap();
        assert_eq!(
            fs::read_to_string(root.join("default")).unwrap(),
            "22.22.2\n"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn setup_rejects_dangling_lock_symlink_without_creating_target() {
        let base = env::temp_dir().join(format!("node-router-test-setup-lock-{}", process::id()));
        let bin = base.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let source = base.join("source.exe");
        fs::write(&source, b"MZ").unwrap();
        let external_file = base.join("outside-bin");
        let lock_path = bin.join(".node-router.setup.lock");

        match std::os::windows::fs::symlink_file(&external_file, &lock_path) {
            // Some Windows installations require administrator or Developer Mode for symlinks.
            Err(err) if err.raw_os_error() == Some(1314) => {
                fs::remove_dir_all(base).unwrap();
                return;
            }
            result => result.unwrap(),
        }
        let err = setup_shims(&source, &bin, true).unwrap_err();
        assert!(
            err.to_string().contains("lock must be a regular file"),
            "{err}"
        );
        assert!(!external_file.exists());
        assert!(!bin.join("node-router.exe").exists());
        assert!(
            fs::symlink_metadata(&lock_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn setup_restores_previous_shims_after_late_sharing_violation() {
        use std::os::windows::fs::OpenOptionsExt;

        let base =
            env::temp_dir().join(format!("node-router-test-setup-rollback-{}", process::id()));
        fs::create_dir(&base).unwrap();
        let source = base.join("upgrade.exe");
        let bin = base.join("bin");
        let old = [b"MZ", BINARY_MARKER.as_slice(), b"old"].concat();
        let new = [b"MZ", BINARY_MARKER.as_slice(), b"new"].concat();
        fs::write(&source, &old).unwrap();
        setup_shims(&source, &bin, false).unwrap();
        fs::write(&source, &new).unwrap();
        fs::remove_file(bin.join("npm.exe")).unwrap();

        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ, without FILE_SHARE_DELETE
            .open(bin.join("nodeenv.exe"))
            .unwrap();
        let err = setup_shims(&source, &bin, false).unwrap_err();
        assert!(err.to_string().contains("nodeenv.exe"), "{err}");
        assert!(!err.to_string().contains("rollback incomplete"), "{err}");
        assert!(!bin.join("npm.exe").exists());
        for name in std::iter::once(&"node-router").chain(SHIM_NAMES) {
            if *name != "npm" {
                assert_eq!(fs::read(bin.join(format!("{name}.exe"))).unwrap(), old);
            }
        }
        assert!(fs::read_dir(&bin).unwrap().flatten().all(|entry| {
            let name = entry.file_name();
            !name.to_string_lossy().contains(".pending.")
        }));

        drop(lock);
        setup_shims(&source, &bin, false).unwrap();
        assert_eq!(fs::read(bin.join("npm.exe")).unwrap(), new);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn doctor_looks_up_cmd_node_in_directory_and_extension_order() {
        let base = env::temp_dir().join(format!("node-router-test-path-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        let first = base.join("first");
        let second = base.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        for fixture in [
            base.join("node.CMD"),
            first.join("node.CMD"),
            second.join("node.EXE"),
            second.join("node.BAT"),
        ] {
            fs::write(fixture, b"test").unwrap();
        }

        let paths = env::join_paths([Path::new(""), &first, &second]).unwrap();
        let standard = OsStr::new(".EXE;.BAT;.CMD");
        assert_eq!(
            find_cmd_shim("node", None, &paths, standard),
            Some(first.join("node.CMD"))
        );
        assert_eq!(
            find_cmd_shim("node", Some(&base), &paths, standard),
            Some(base.join("node.CMD"))
        );
        assert_eq!(
            find_cmd_shim("node", None, second.as_os_str(), OsStr::new(".BAT;.EXE")),
            Some(second.join("node.BAT"))
        );
        assert_eq!(
            find_cmd_shim("node", None, &paths, OsStr::new(".EXE")),
            Some(second.join("node.EXE"))
        );
        assert_eq!(
            find_cmd_shim("node", None, &paths, OsStr::new("")),
            Some(first.join("node.CMD"))
        );
        // Trims whitespace around PATHEXT entries and falls back if only invalid entries exist
        assert_eq!(
            find_cmd_shim("node", None, &paths, OsStr::new(" .EXE ; .CMD ")),
            Some(first.join("node.CMD"))
        );
        assert_eq!(
            find_cmd_shim("node", None, &paths, OsStr::new("   ; invalid ")),
            Some(first.join("node.CMD"))
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn legacy_binary_is_upgradeable_but_does_not_count_as_current_in_doctor() {
        let base = env::temp_dir().join(format!("node-router-test-generation-{}", process::id()));
        fs::create_dir_all(&base).unwrap();
        let binary = base.join("node.exe");
        fs::write(
            &binary,
            b"MZnodeenv requires an absolute executable path\0NODE_ROUTE_VERSION",
        )
        .unwrap();
        assert!(is_node_router_binary(&binary).unwrap());
        assert_eq!(
            router_generation(&binary).unwrap(),
            Some(RouterGeneration::Legacy)
        );
        fs::write(&binary, [b"MZ", BINARY_MARKER.as_slice()].concat()).unwrap();
        assert_eq!(
            router_generation(&binary).unwrap(),
            Some(RouterGeneration::Current)
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn cli_help_version_and_setup_work_without_resolvable_root() {
        let no_root = || Err(io::Error::other("missing LOCALAPPDATA"));
        assert_eq!(
            run_cli_with_root([OsString::from("--version")].into_iter(), no_root).unwrap(),
            0
        );
        assert_eq!(
            run_cli_with_root([OsString::from("--help")].into_iter(), no_root).unwrap(),
            0
        );
        assert_eq!(
            run_cli_with_root(
                [OsString::from("install"), OsString::from("--help")].into_iter(),
                no_root
            )
            .unwrap(),
            0
        );

        let bin = env::temp_dir().join(format!("node-router-test-setup-noroot-{}", process::id()));
        let _ = fs::remove_dir_all(&bin);
        assert_eq!(
            run_cli_with_root(
                [OsString::from("setup"), bin.clone().into_os_string()].into_iter(),
                no_root
            )
            .unwrap(),
            0
        );
        assert!(bin.join("node.exe").is_file());
        let _ = fs::remove_dir_all(&bin);
    }

    #[test]
    fn write_default_file_rejects_multiline_specs() {
        let root = env::temp_dir().join(format!("node-router-test-multiline-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        assert!(write_default_file(&root, ">=22\n<23").is_err());
        assert!(!root.join("default").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nodeenv_validates_target_before_resolving_node_version() {
        let empty_root =
            env::temp_dir().join(format!("node-router-test-nodeenv-{}", process::id()));
        let _ = fs::remove_dir_all(&empty_root);
        let err = run_shim(&empty_root, "nodeenv", std::iter::empty()).unwrap_err();
        assert!(
            err.to_string()
                .contains("nodeenv requires an absolute executable path"),
            "{err}"
        );
        let err2 = run_shim(
            &empty_root,
            "nodeenv",
            [OsString::from("relative\\cmd.exe")].into_iter(),
        )
        .unwrap_err();
        assert!(
            err2.to_string()
                .contains("nodeenv requires an absolute executable path"),
            "{err2}"
        );
    }

    #[test]
    fn install_short_circuits_for_already_installed_exact_version_and_sets_default() {
        let root = env::temp_dir().join(format!("node-router-test-install-hit-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        let sdk = install::sdk_dir(&root, &Version::new(22, 22, 2));
        install::write_fake_sdk(&sdk);

        let code = run_cli_with_root(
            [OsString::from("install"), OsString::from("22.22.2")].into_iter(),
            || Ok(root.clone()),
        )
        .unwrap();
        assert_eq!(code, 0);
        if env::var("NODE_ROUTE_DEFAULT")
            .map(|v| v.trim().is_empty())
            .unwrap_or(true)
        {
            assert_eq!(
                fs::read_to_string(root.join("default")).unwrap(),
                "22.22.2\n"
            );
        }

        // Installing a newer exact version with --default updates `<root>\default`
        let sdk2 = install::sdk_dir(&root, &Version::new(22, 23, 5));
        install::write_fake_sdk(&sdk2);
        let code2 = run_cli_with_root(
            [
                OsString::from("install"),
                OsString::from("--default"),
                OsString::from("22.23.5"),
            ]
            .into_iter(),
            || Ok(root.clone()),
        )
        .unwrap();
        assert_eq!(code2, 0);
        assert_eq!(
            fs::read_to_string(root.join("default")).unwrap(),
            "22.23.5\n"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn independent_defaults_protect_matching_sources_and_ignore_invalid_specs() {
        let root = env::temp_dir().join(format!("nr-independent-defaults-{}", process::id()));
        let old = Version::new(22, 1, 0);
        let other = Version::new(24, 1, 0);
        for v in [&old, &other] {
            install::write_fake_sdk(&install::sdk_dir(&root, v));
        }
        let selections = |a: &str, b: &str| {
            [
                VersionSelection {
                    spec: a.into(),
                    source: "persisted".into(),
                },
                VersionSelection {
                    spec: b.into(),
                    source: "NODE_ROUTE_DEFAULT".into(),
                },
            ]
        };
        for (a, b, source) in [
            ("22", "24", "persisted"),
            ("24", "22", "NODE_ROUTE_DEFAULT"),
        ] {
            let err = assess_defaults(&root, &old, false, selections(a, b)).unwrap_err();
            assert!(err.to_string().contains(source));
        }
        let both = assess_defaults(&root, &old, false, selections("22", "22.1"))
            .unwrap_err()
            .to_string();
        assert!(both.contains("persisted") && both.contains("NODE_ROUTE_DEFAULT"));
        assert_eq!(
            assess_defaults(&root, &old, true, selections("22", "22"))
                .unwrap()
                .len(),
            2
        );
        assert!(
            assess_defaults(&root, &old, false, selections("invalid_selector", "16"))
                .unwrap()
                .is_empty()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn management_transactions_keep_a_matching_installed_default() {
        let root = env::temp_dir().join(format!("nr-transaction-invariant-{}", process::id()));
        let versions = [Version::new(22, 1, 0), Version::new(22, 2, 0)];
        for v in &versions {
            install::write_fake_sdk(&install::sdk_dir(&root, v));
        }
        write_default_file(&root, "22").unwrap();
        let winners = std::thread::scope(|scope| {
            let handles: Vec<_> = versions
                .iter()
                .map(|version| {
                    let root = &root;
                    scope.spawn(move || {
                        install::uninstall_guarded(root, version, || {
                            assess_defaults(
                                root,
                                version,
                                false,
                                read_persisted_default_selection(root)?,
                            )
                        })
                        .is_ok()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|ok| *ok)
                .count()
        });
        assert_eq!(winners, 1);
        let installed = resolve::list_installed(&root).unwrap();
        assert_eq!(installed.len(), 1);
        let removed = versions.iter().find(|v| !installed.contains(v)).unwrap();
        assert!(set_install_default(&root, "22.1", removed, true).is_err());
        assert_eq!(fs::read_to_string(root.join("default")).unwrap(), "22\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn uninstall_guards_default_unless_forced_or_another_version_matches() {
        let root = env::temp_dir().join(format!(
            "node-router-test-uninstall-guard-{}",
            process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let sdk22_old = install::sdk_dir(&root, &Version::new(22, 22, 2));
        let sdk22_new = install::sdk_dir(&root, &Version::new(22, 23, 5));
        install::write_fake_sdk(&sdk22_old);
        install::write_fake_sdk(&sdk22_new);
        write_default_file(&root, "22.23.5").unwrap();

        // Uninstalling the sole default match must fail without --force
        let err = run_cli_with_root(
            [OsString::from("uninstall"), OsString::from("22.23.5")].into_iter(),
            || Ok(root.clone()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("refusing to uninstall"), "{err}");
        assert!(sdk22_new.exists());

        // Switching default to range `22` allows uninstalling 22.23.5 because 22.22.2 still matches
        write_default_file(&root, "22").unwrap();
        assert_eq!(
            run_cli_with_root(
                [OsString::from("uninstall"), OsString::from("22.23.5")].into_iter(),
                || Ok(root.clone()),
            )
            .unwrap(),
            0
        );
        assert!(!sdk22_new.exists());

        // Now 22.22.2 is the last remaining match for `22` -> refused without --force
        let err2 = run_cli_with_root(
            [OsString::from("uninstall"), OsString::from("22.22.2")].into_iter(),
            || Ok(root.clone()),
        )
        .unwrap_err();
        assert!(err2.to_string().contains("refusing to uninstall"), "{err2}");
        assert!(sdk22_old.exists());

        // With --force, uninstall proceeds cleanly
        assert_eq!(
            run_cli_with_root(
                [
                    OsString::from("uninstall"),
                    OsString::from("--force"),
                    OsString::from("22.22.2"),
                ]
                .into_iter(),
                || Ok(root.clone()),
            )
            .unwrap(),
            0
        );
        assert!(!sdk22_old.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn setup_report_busy_files_empty_when_shims_unlocked() {
        let base = env::temp_dir().join(format!("node-router-test-busy-names-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let source = base.join("node-router.exe");
        let bin = base.join("bin");
        let payload = [b"MZ", BINARY_MARKER.as_slice()].concat();
        fs::write(&source, &payload).unwrap();
        setup_shims(&source, &bin, false).unwrap();

        let report = setup_shims(&source, &bin, false).unwrap();
        assert!(report.busy_files.is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn default_command_handles_lts_wildcard_and_outdated_patch_cleanly() {
        let root = env::temp_dir().join(format!("node-router-test-default-p2-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        install::write_fake_sdk(&install::sdk_dir(&root, &Version::new(22, 22, 2)));
        install::write_fake_sdk(&install::sdk_dir(&root, &Version::new(22, 23, 5)));
        fs::write(
            root.join("node-releases.json"),
            r#"[{"version":"v22.23.5","lts":"Jod","files":["win-x64-zip","win-arm64-zip","win-x86-zip"]}]"#,
        )
        .unwrap();

        assert_eq!(
            run_cli_with_root(
                [OsString::from("default"), OsString::from("22.22.2")].into_iter(),
                || Ok(root.clone()),
            )
            .unwrap(),
            0
        );
        assert_eq!(
            run_cli_with_root(
                [OsString::from("default"), OsString::from("lts/*")].into_iter(),
                || Ok(root.clone()),
            )
            .unwrap(),
            0
        );
        assert_eq!(
            run_cli_with_root([OsString::from("default")].into_iter(), || Ok(root.clone()))
                .unwrap(),
            0
        );

        let _ = fs::remove_dir_all(&root);
    }
}
