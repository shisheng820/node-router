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
    path::{Path, PathBuf},
    process::{self, Command},
};

const SHIM_NAMES: &[&str] = &[
    "node", "npm", "npx", "corepack", "pnpm", "pnpx", "yarn", "yarnpkg", "nodeenv",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct VersionSelection {
    spec: String,
    source: String,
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
    Err(io::Error::other(
        "no default Node.js version configured; run `node-router default <version>` or set NODE_ROUTE_DEFAULT",
    ))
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

    if let Some(raw) = env::var_os("NODE_ROUTE_COREPACK_DIST")
        && !raw.is_empty()
    {
        let fallback = PathBuf::from(&raw);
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
            println!("node-router {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "install" | "i" => {
            let spec = match args.next() {
                Some(arg) => arg.to_string_lossy().trim().to_owned(),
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
            let installed = resolve::list_installed(root)?;
            if installed.is_empty() {
                println!(
                    "No Node.js versions installed in {}",
                    root.join("versions").display()
                );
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
                let spec = arg.to_string_lossy().trim().to_owned();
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
            let releases = resolve::fetch_and_cache_releases(root)?;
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
        "setup" => {
            let exe = env::current_exe()?;
            let bin_dir = match args.next() {
                Some(arg) => {
                    let p = PathBuf::from(arg);
                    if !p.is_absolute() {
                        return Err(io::Error::other(
                            "setup target directory must be an absolute path",
                        ));
                    }
                    p
                }
                None => exe
                    .parent()
                    .ok_or_else(|| io::Error::other("cannot determine executable directory"))?
                    .to_path_buf(),
            };
            fs::create_dir_all(&bin_dir)?;
            let master = bin_dir.join("node-router.exe");
            let same_master = exe
                .canonicalize()
                .ok()
                .zip(master.canonicalize().ok())
                .is_some_and(|(a, b)| a == b);
            if !same_master {
                fs::copy(&exe, &master).map_err(|err| {
                    io::Error::other(format!("failed to copy to {}: {err}", master.display()))
                })?;
            }
            let mut linked = 0usize;
            let mut copied = 0usize;
            for name in SHIM_NAMES {
                let target = bin_dir.join(format!("{name}.exe"));
                if target.exists() {
                    fs::remove_file(&target).map_err(|err| {
                        io::Error::other(format!(
                            "failed to replace {} (close running Node processes and retry): {err}",
                            target.display()
                        ))
                    })?;
                }
                if fs::hard_link(&master, &target).is_ok() {
                    linked += 1;
                } else {
                    fs::copy(&master, &target).map_err(|err| {
                        io::Error::other(format!("failed to create {}: {err}", target.display()))
                    })?;
                    copied += 1;
                }
            }
            println!(
                "Shims ready in {} ({linked} hardlinked, {copied} copied)",
                bin_dir.display()
            );
            println!(
                "Ensure {} is ahead of other Node paths in PATH.",
                bin_dir.display()
            );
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
  node-router install [<spec>]     Download, verify SHA-256, and install Node.js
  node-router uninstall <version>  Remove an installed Node.js version
  node-router list                 List installed Node.js versions (alias: ls)
  node-router default [<spec>]     Show or set the default version spec
  node-router current              Show resolved Node.js version for current directory
  node-router refresh              Refresh cached node-releases.json for LTS lookup
  node-router setup [<bin-dir>]    Create/update hardlinked shims (node, npm, npx, ...)

DATA ROOT:
  {root} (override with NODE_ROUTE_ROOT)

ENVIRONMENT:
  NODE_ROUTE_ROOT           Data directory (default: %LOCALAPPDATA%\\NodeRouter)
  NODE_ROUTE_VERSION        Temporary version override for current terminal window
  NODE_ROUTE_DEFAULT        Default version spec override (over `<root>\\default`)
  NODE_ROUTE_AUTO_INSTALL=1 Auto-install missing Node.js version on command invocation
  NODE_ROUTE_MIRROR         Release mirror base URL (default: https://nodejs.org/dist)
  NODE_ROUTE_COREPACK_DIST  Standalone Corepack dist directory (for Node 25+)",
        ver = env!("CARGO_PKG_VERSION"),
        root = root.display()
    );
}

fn run_shim(root: &Path, entry: &str, mut args: impl Iterator<Item = OsString>) -> io::Result<i32> {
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
        _ => Command::new(&node),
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
    if entry == "node-router" {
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
}
