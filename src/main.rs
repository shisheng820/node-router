#[cfg(not(windows))]
compile_error!("node-router only supports Windows");

mod install;
mod resolve;
mod semver;
mod sha256;
mod win;

use crate::semver::Version;
use std::{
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
    renamed_busy: usize,
    cleaned_old: usize,
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn is_node_router_binary(path: &Path) -> io::Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_ROUTER_BINARY_BYTES {
        return Ok(false);
    }
    let bytes = fs::read(path)?;
    let marker = std::hint::black_box(BINARY_MARKER.as_slice());
    if contains_subslice(&bytes, marker) {
        return Ok(true);
    }
    // Compatibility for upgrading from v0.1 / early v0.2 shims prior to BINARY_MARKER
    Ok(contains_subslice(&bytes, b"NODE_ROUTE_COREPACK_DIST"))
}

fn is_stale_backup_name(name: &str) -> bool {
    if !name.starts_with('.') {
        return false;
    }
    name.contains(".exe.old.") || name.ends_with(".exe.v0.1.old")
}

fn cleanup_stale_backups(bin_dir: &Path) -> usize {
    let mut cleaned = 0;
    if let Ok(entries) = fs::read_dir(bin_dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            if let Some(name) = file_name.to_str()
                && is_stale_backup_name(name)
                && fs::remove_file(entry.path()).is_ok()
            {
                cleaned += 1;
            }
        }
    }
    cleaned
}

/// Remove an existing file/symlink, or on Windows `PermissionDenied` (file busy /
/// currently executing), rename it aside so the new binary/hardlink can be put
/// in place without killing running processes.
fn remove_or_rename_aside(target: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(target) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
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
    match fs::remove_file(target) {
        Ok(()) => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            let file_name = target
                .file_name()
                .ok_or_else(|| io::Error::other("invalid target path"))?
                .to_string_lossy();
            let pid = process::id();
            for attempt in 0..16u32 {
                let suffix = if attempt == 0 {
                    format!(".{file_name}.old.{pid}")
                } else {
                    format!(".{file_name}.old.{pid}.{attempt}")
                };
                let aside = target.with_file_name(suffix);
                if fs::symlink_metadata(&aside).is_ok() {
                    let _ = fs::remove_file(&aside);
                }
                if fs::rename(target, &aside).is_ok() {
                    return Ok(true);
                }
            }
            Err(io::Error::other(format!(
                "failed to replace busy {} (close running processes and retry): {err}",
                target.display()
            )))
        }
        Err(err) => Err(io::Error::other(format!(
            "failed to replace {}: {err}",
            target.display()
        ))),
    }
}

fn setup_shims(master_src: &Path, bin_dir: &Path, force: bool) -> io::Result<SetupReport> {
    fs::create_dir_all(bin_dir)?;
    let master = bin_dir.join("node-router.exe");
    let same_master = master_src
        .canonicalize()
        .ok()
        .zip(master.canonicalize().ok())
        .is_some_and(|(a, b)| a == b);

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
    if !same_master {
        check_target(&master)?;
    }
    for name in SHIM_NAMES {
        check_target(&bin_dir.join(format!("{name}.exe")))?;
    }

    let mut report = SetupReport {
        cleaned_old: cleanup_stale_backups(bin_dir),
        ..SetupReport::default()
    };

    if !same_master {
        if remove_or_rename_aside(&master)? {
            report.renamed_busy += 1;
        }
        fs::copy(master_src, &master).map_err(|err| {
            io::Error::other(format!("failed to copy to {}: {err}", master.display()))
        })?;
    }

    for name in SHIM_NAMES {
        let target = bin_dir.join(format!("{name}.exe"));
        if remove_or_rename_aside(&target)? {
            report.renamed_busy += 1;
        }
        if fs::hard_link(&master, &target).is_ok() {
            report.linked += 1;
        } else {
            fs::copy(&master, &target).map_err(|err| {
                io::Error::other(format!("failed to create {}: {err}", target.display()))
            })?;
            report.copied += 1;
        }
    }
    Ok(report)
}

fn find_path_node_executables_in(path_var: &OsStr) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for dir in env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join("node.exe");
        if candidate.is_file() {
            found.push(candidate);
        }
    }
    found
}

fn find_path_node_executables() -> Vec<PathBuf> {
    match env::var_os("PATH") {
        Some(path_var) => find_path_node_executables_in(&path_var),
        None => Vec::new(),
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

    // 2. Installed versions
    match resolve::list_installed(root) {
        Ok(installed) if installed.is_empty() => {
            println!(
                "[FAIL] Installed   : none in {}",
                root.join("versions").display()
            );
            println!("       Hint        : run `node-router install lts/*`");
            failures += 1;
        }
        Ok(installed) => {
            let list: Vec<String> = installed.iter().rev().map(|v| format!("v{v}")).collect();
            println!(
                "[OK]   Installed   : {} ({})",
                installed.len(),
                list.join(", ")
            );
        }
        Err(err) => {
            println!("[FAIL] Installed   : {err}");
            failures += 1;
        }
    }

    // 3. Default version & resolvability
    match read_default_selection(root) {
        Ok(Some(def)) => match resolve::resolve_installed_only(root, &def.spec) {
            Ok(Some(sdk)) => {
                println!(
                    "[OK]   Default     : {} ({}) -> v{}",
                    def.spec, def.source, sdk.version
                );
            }
            Ok(None) => {
                println!(
                    "[FAIL] Default     : {} ({}) does not match any installed version",
                    def.spec, def.source
                );
                println!(
                    "       Hint        : run `node-router install {}`",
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
            Ok(sel) => match resolve::resolve_installed_only(root, &sel.spec) {
                Ok(Some(sdk)) => {
                    println!(
                        "[OK]   Current dir : {} ({}) -> v{}",
                        sel.spec, sel.source, sdk.version
                    );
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

    // 5. Cached LTS release index
    match resolve::load_cached_releases(root) {
        Ok(releases) => {
            println!("[OK]   LTS index   : {} releases cached", releases.len());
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

    // 6. PATH ordering check
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let nodes = find_path_node_executables();
    match nodes.first() {
        Some(first) => {
            let is_ours = is_node_router_binary(first).unwrap_or(false);
            if is_ours {
                println!("[OK]   PATH node   : {}", first.display());
            } else {
                println!(
                    "[WARN] PATH node   : {} precedes node-router in PATH",
                    first.display()
                );
                if let Some(dir) = &exe_dir {
                    println!(
                        "       Hint        : place {} before {} in PATH",
                        dir.display(),
                        first.parent().unwrap_or(first).display()
                    );
                }
                warnings += 1;
            }
        }
        None => {
            println!("[WARN] PATH node   : no node.exe found in PATH");
            if let Some(dir) = &exe_dir {
                println!(
                    "       Hint        : run `node-router setup` and add {} to PATH",
                    dir.display()
                );
            }
            warnings += 1;
        }
    }

    // 7. Standalone Corepack fallback check (informational)
    let managed_cp = root.join("corepack").join("dist").join("pnpm.js");
    if let Some(p) = configured_corepack_dist() {
        if !p.is_absolute() {
            println!(
                "[WARN] Corepack    : NODE_ROUTE_COREPACK_DIST={} must be an absolute path",
                p.display()
            );
            warnings += 1;
        } else if p.join("pnpm.js").is_file() {
            println!(
                "[OK]   Corepack    : standalone fallback at {}",
                p.display()
            );
        } else {
            println!(
                "[WARN] Corepack    : NODE_ROUTE_COREPACK_DIST={} is missing pnpm.js",
                p.display()
            );
            warnings += 1;
        }
    } else if managed_cp.is_file() {
        println!(
            "[OK]   Corepack    : standalone fallback at {}",
            root.join("corepack").join("dist").display()
        );
    } else {
        println!(
            "[OK]   Corepack    : using SDK-bundled Corepack (Node 25+ needs standalone dist)"
        );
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
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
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
    }
    Ok(None)
}

fn read_default_selection(root: &Path) -> io::Result<Option<VersionSelection>> {
    if let Ok(default) = env::var("NODE_ROUTE_DEFAULT") {
        let trimmed = default.trim();
        if !trimmed.is_empty() {
            return Ok(Some(VersionSelection {
                spec: trimmed.to_owned(),
                source: "NODE_ROUTE_DEFAULT".into(),
            }));
        }
    }
    let default_file = root.join("default");
    match fs::read(&default_file) {
        Ok(bytes) => {
            let spec = resolve::decode_version_file(&bytes, &default_file)?;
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

fn select_version(dir: &Path, root: &Path) -> io::Result<VersionSelection> {
    if let Ok(value) = env::var("NODE_ROUTE_VERSION") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Ok(VersionSelection {
                spec: trimmed.to_owned(),
                source: "NODE_ROUTE_VERSION".into(),
            });
        }
    }
    if let Some(project) = find_project_version(dir)? {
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

fn prepend_path(sdk: &Path, existing: Option<&OsStr>) -> OsString {
    let sdk_norm = sdk
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    if let Some(existing) = existing
        && !existing.is_empty()
    {
        let existing_str = existing.to_string_lossy();
        let first = existing_str
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase();
        if first == sdk_norm {
            return existing.to_os_string();
        }
        let mut path = OsString::from(sdk);
        path.push(";");
        path.push(existing);
        return path;
    }
    OsString::from(sdk)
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

fn resolve_corepack_script(sdk: &Path, root: &Path, entry: &str) -> io::Result<PathBuf> {
    let script_name = format!("{entry}.js");
    let bundled = sdk
        .join("node_modules")
        .join("corepack")
        .join("dist")
        .join(&script_name);
    if bundled.is_file() {
        return Ok(bundled);
    }

    if let Some(fallback) = configured_corepack_dist() {
        if !fallback.is_absolute() {
            return Err(io::Error::other(
                "NODE_ROUTE_COREPACK_DIST must be an absolute path",
            ));
        }
        let script = fallback.join(&script_name);
        if script.is_file() {
            return Ok(script);
        }
        return Err(io::Error::other(format!(
            "Corepack script not found at {}",
            script.display()
        )));
    }

    let managed = root.join("corepack").join("dist").join(&script_name);
    if managed.is_file() {
        return Ok(managed);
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

fn write_default_file(root: &Path, spec: &str) -> io::Result<()> {
    fs::create_dir_all(root)?;
    let path = root.join("default");
    fs::write(&path, format!("{spec}\n"))
        .map_err(|err| io::Error::other(format!("failed to write {}: {err}", path.display())))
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

fn run_cli(root: &Path, mut args: impl Iterator<Item = OsString>) -> io::Result<i32> {
    let sub = args
        .next()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "help".into());

    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_help(root);
            Ok(0)
        }
        "-V" | "--version" | "version" => {
            ensure_no_extra_args(args, "node-router --version", false)?;
            println!("node-router {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "install" | "i" => {
            let spec = match args.next() {
                Some(arg) => {
                    let s = arg.to_string_lossy();
                    if s == "-h" || s == "--help" {
                        println!("Usage: node-router install [<spec>]");
                        return Ok(0);
                    }
                    ensure_no_extra_args(args, "node-router install [<spec>]", true)?;
                    s.trim().to_owned()
                }
                None => {
                    let cwd = env::current_dir()?;
                    find_project_version(&cwd)?
                        .ok_or_else(|| {
                            io::Error::other(
                                "no version argument given and no .node-version or .nvmrc found",
                            )
                        })?
                        .spec
                }
            };
            let version = resolve::resolve_remote(root, &spec)?;
            install::install_version(root, &version)?;
            if !root.join("default").exists()
                && env::var("NODE_ROUTE_DEFAULT")
                    .map(|v| v.trim().is_empty())
                    .unwrap_or(true)
            {
                write_default_file(root, &version.to_string())?;
                eprintln!("node-router: set default Node.js to {version}");
            }
            Ok(0)
        }
        "uninstall" | "rm" | "remove" => {
            let raw = args
                .next()
                .ok_or_else(|| io::Error::other("usage: node-router uninstall <exact-version>"))?;
            let raw_str = raw.to_string_lossy();
            if raw_str == "-h" || raw_str == "--help" {
                println!("Usage: node-router uninstall <exact-version>");
                return Ok(0);
            }
            ensure_no_extra_args(args, "node-router uninstall <exact-version>", false)?;
            let version = Version::parse(&raw_str).map_err(io::Error::other)?;
            install::uninstall_version(root, &version)?;
            println!("Uninstalled Node.js v{version}");
            if let Ok(Some(def)) = read_default_selection(root)
                && resolve::resolve_installed_only(root, &def.spec)
                    .ok()
                    .flatten()
                    .is_none()
            {
                eprintln!(
                    "node-router: warning: default {:?} ({}) no longer matches an installed version",
                    def.spec, def.source
                );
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
            let installed = resolve::list_installed(root)?;
            if installed.is_empty() {
                println!(
                    "No Node.js versions installed in {}",
                    root.join("versions").display()
                );
                if resolve::is_legacy_vfox_cache(root) {
                    eprintln!("node-router: hint: {}", resolve::legacy_vfox_hint(root));
                }
                return Ok(0);
            }
            let cwd = env::current_dir().ok();
            let active = cwd
                .as_deref()
                .and_then(|d| select_version(d, root).ok())
                .and_then(|sel| {
                    resolve::resolve_installed_only(root, &sel.spec)
                        .ok()
                        .flatten()
                })
                .map(|r| r.version);
            let default_ver = read_default_selection(root)
                .ok()
                .flatten()
                .and_then(|sel| {
                    resolve::resolve_installed_only(root, &sel.spec)
                        .ok()
                        .flatten()
                })
                .map(|r| r.version);

            for v in installed.iter().rev() {
                let mut tags = Vec::new();
                if active.as_ref() == Some(v) {
                    tags.push("active");
                }
                if default_ver.as_ref() == Some(v) {
                    tags.push("default");
                }
                if tags.is_empty() {
                    println!("  v{v}");
                } else {
                    println!("* v{v} ({})", tags.join(", "));
                }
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
                resolve::parse_request(&spec)?;
                write_default_file(root, &spec)?;
                match resolve::resolve_installed_only(root, &spec) {
                    Ok(Some(sdk)) => {
                        println!(
                            "Default Node.js set to {spec} (currently -> v{})",
                            sdk.version
                        );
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
            } else {
                match read_default_selection(root)? {
                    Some(def) => println!("{} ({})", def.spec, def.source),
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
            let cwd = env::current_dir()?;
            let selection = select_version(&cwd, root)?;
            let resolved = resolve::resolve_installed_only(root, &selection.spec)?;
            println!("Request : {} ({})", selection.spec, selection.source);
            println!("Root    : {}", root.display());
            match resolved {
                Some(sdk) => {
                    println!("Version : v{}", sdk.version);
                    println!("Node    : {}", sdk.dir.join("node.exe").display());
                }
                None => {
                    println!("Version : (not installed)");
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
            let releases = resolve::fetch_and_cache_releases(root, true)?;
            let latest_lts = releases
                .iter()
                .find(|r| r.lts_name().is_some())
                .map(|r| format!("{} ({})", r.version, r.lts_name().unwrap_or("")))
                .unwrap_or_else(|| "unknown".into());
            println!(
                "Updated {} ({} releases, latest LTS: {latest_lts})",
                root.join("node-releases.json").display(),
                releases.len()
            );
            Ok(0)
        }
        "doctor" => {
            if let Some(arg) = args.next() {
                let s = arg.to_string_lossy();
                if s == "-h" || s == "--help" {
                    println!("Usage: node-router doctor");
                    return Ok(0);
                }
                return Err(io::Error::other(format!(
                    "unexpected argument {s:?}; usage: node-router doctor"
                )));
            }
            run_doctor(root)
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
            if report.renamed_busy > 0 {
                println!(
                    "Note: {} running shim(s) were renamed aside (.old.*) and will be cleaned on next setup.",
                    report.renamed_busy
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
            if resolve::is_legacy_vfox_cache(root) {
                eprintln!("node-router: warning: {}", resolve::legacy_vfox_hint(root));
            } else {
                match read_default_selection(root) {
                    Ok(Some(def)) => {
                        if resolve::resolve_installed_only(root, &def.spec)
                            .ok()
                            .flatten()
                            .is_none()
                        {
                            eprintln!(
                                "node-router: warning: default {:?} ({}) is not installed yet; run `node-router install {}`",
                                def.spec, def.source, def.spec
                            );
                        }
                    }
                    Ok(None) => {
                        eprintln!(
                            "node-router: note: no default Node.js configured yet; run `node-router install lts/*`"
                        );
                    }
                    Err(err) => {
                        eprintln!("node-router: warning: invalid default configuration: {err}");
                    }
                }
            }
            Ok(0)
        }
        other => Err(io::Error::other(format!(
            "unknown subcommand {other:?}; run `node-router --help`"
        ))),
    }
}

fn print_help(root: &Path) {
    println!(
        "\
node-router {ver} - Self-contained Windows Node.js version manager & router

USAGE:
  node-router install [<spec>]             Download, verify SHA-256, and install Node.js
  node-router uninstall <version>          Remove an installed Node.js version
  node-router list                         List installed Node.js versions (alias: ls)
  node-router default [<spec>]             Show or set the default version spec
  node-router current                      Show resolved Node.js version for current directory
  node-router doctor                       Check data root, installed versions, default, and PATH
  node-router refresh                      Refresh cached node-releases.json for LTS lookup
  node-router setup [--force] [<bin-dir>]  Create/update hardlinked shims (node, npm, npx, ...)

DATA ROOT:
  {root} (override with NODE_ROUTE_ROOT)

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
        root = root.display()
    );
}

fn run_shim(root: &Path, entry: &str, mut args: impl Iterator<Item = OsString>) -> io::Result<i32> {
    if !SHIM_NAMES.contains(&entry) {
        return Err(io::Error::other(format!(
            "unrecognized shim name {entry:?}; rename to node-router.exe for CLI commands or run `node-router setup`"
        )));
    }
    let cwd = env::current_dir()?;
    let selection = select_version(&cwd, root)?;
    let resolved = resolve::resolve(root, &selection.spec, &selection.source)?;
    let sdk = &resolved.dir;
    let node = sdk.join("node.exe");

    let mut is_corepack = false;
    let mut command = match entry {
        "nodeenv" => {
            let target = PathBuf::from(args.next().unwrap_or_default());
            if !target.is_absolute() {
                return Err(io::Error::other(
                    "nodeenv requires an absolute executable path",
                ));
            }
            Command::new(target)
        }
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
        "corepack" | "pnpm" | "pnpx" | "yarn" | "yarnpkg" => {
            is_corepack = true;
            let script = resolve_corepack_script(sdk, root, entry)?;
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

    if is_corepack {
        command
            .env(
                "COREPACK_DEFAULT_TO_LATEST",
                env::var_os("COREPACK_DEFAULT_TO_LATEST").unwrap_or_else(|| "0".into()),
            )
            .env(
                "COREPACK_ENABLE_AUTO_PIN",
                env::var_os("COREPACK_ENABLE_AUTO_PIN").unwrap_or_else(|| "0".into()),
            );
    }

    win::install_ctrl_handler();
    let status = command
        .status()
        .map_err(|err| io::Error::other(format!("failed to execute {entry}: {err}")))?;
    Ok(status.code().unwrap_or(1))
}

fn run() -> io::Result<i32> {
    let root = resolve_root()?;
    let mut args = env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let entry = detect_entry(&argv0);
    if entry == "node-router" || entry.starts_with("node-router-") {
        run_cli(&root, args)
    } else {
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
        // Already at head (case-insensitive & trailing slash insensitive)
        let existing =
            OsStr::new(r"c:\users\me\appdata\local\noderouter\versions\v22.22.2\;C:\Windows");
        assert_eq!(prepend_path(sdk, Some(existing)), existing.to_os_string());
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
                managed_pnpm
            );
        }

        // Bundled takes priority over everything
        let bundled_dist = sdk.join("node_modules").join("corepack").join("dist");
        fs::create_dir_all(&bundled_dist).unwrap();
        let bundled_pnpm = bundled_dist.join("pnpm.js");
        fs::write(&bundled_pnpm, b"// bundled").unwrap();
        assert_eq!(
            resolve_corepack_script(&sdk, &base, "pnpm").unwrap(),
            bundled_pnpm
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

        // Without --force: setup must abort before modifying anything
        let err = setup_shims(&master_src, &bin_dir, false).unwrap_err();
        assert!(err.to_string().contains("refusing to overwrite"));
        assert_eq!(fs::read(&foreign_node).unwrap(), b"MZ_FOREIGN_NODE_BINARY");
        assert!(!bin_dir.join("npm.exe").exists());

        // Stale .old.* backup present
        let stale = bin_dir.join(".npx.exe.old.99999");
        fs::write(&stale, b"old").unwrap();

        // With --force: succeeds and cleans stale .old.*
        let report = setup_shims(&master_src, &bin_dir, true).unwrap();
        assert_eq!(report.linked + report.copied, SHIM_NAMES.len());
        assert_eq!(report.cleaned_old, 1);
        assert!(!stale.exists());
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

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn path_scanner_skips_empty_segments() {
        let base = env::temp_dir().join(format!("node-router-test-path-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let fake_node = base.join("node.exe");
        fs::write(&fake_node, b"MZ").unwrap();

        let path_val = OsString::from(format!(";;{};;", base.display()));
        let found = find_path_node_executables_in(&path_val);
        assert_eq!(found, vec![fake_node]);

        let _ = fs::remove_dir_all(&base);
    }
}
