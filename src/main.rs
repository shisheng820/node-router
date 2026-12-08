mod resolve;

use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{self, Command},
};

fn version(dir: &Path, cache: &Path) -> io::Result<String> {
    if let Ok(value) = env::var("NODE_ROUTE_VERSION") {
        if !value.is_empty() {
            return Ok(value);
        }
    }
    for ancestor in dir.ancestors() {
        for name in [".node-version", ".nvmrc"] {
            match fs::read_to_string(ancestor.join(name)) {
                Ok(value) => return Ok(value.trim_start_matches('\u{feff}').trim().into()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            }
        }
    }
    if let Ok(default) = env::var("NODE_ROUTE_DEFAULT") {
        if !default.is_empty() {
            return Ok(default);
        }
    }
    let global = cache
        .join("..")
        .join("sdks")
        .join("nodejs")
        .canonicalize()?;
    global
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("nodejs-"))
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("cannot resolve vfox global Node; set NODE_ROUTE_DEFAULT"))
}

fn run() -> io::Result<i32> {
    let root = PathBuf::from(env::var_os("NODE_ROUTE_ROOT").unwrap_or_default());
    if !root.is_absolute() {
        return Err(io::Error::other(
            "NODE_ROUTE_ROOT must be an absolute SDK cache path",
        ));
    }
    let selected = version(&env::current_dir()?, &root)?;
    let sdk = resolve::resolve(&root, &selected)?;
    let node = sdk.join("node.exe");
    let mut args = env::args_os();
    let argv0 = PathBuf::from(args.next().unwrap_or_default());
    let entry = argv0
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let mut command = match entry.as_str() {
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
            let mut command = Command::new(&node);
            command.arg(
                sdk.join("node_modules")
                    .join("npm")
                    .join("bin")
                    .join(format!("{entry}-cli.js")),
            );
            command
        }
        "corepack" | "pnpm" | "pnpx" | "yarn" | "yarnpkg" => {
            let bundled = sdk.join("node_modules").join("corepack").join("dist");
            let mut script = bundled.join(format!("{entry}.js"));
            if !script.is_file() {
                let fallback =
                    PathBuf::from(env::var_os("NODE_ROUTE_COREPACK_DIST").unwrap_or_default());
                if !fallback.is_absolute() {
                    return Err(io::Error::other(
                        "Corepack unavailable in this SDK; configure NODE_ROUTE_COREPACK_DIST",
                    ));
                }
                script = fallback.join(format!("{entry}.js"));
                fs::metadata(&script)?;
            }
            let mut command = Command::new(&node);
            command.arg(script);
            command
        }
        _ => Command::new(node),
    };
    let mut path = OsString::from(&sdk);
    path.push(";");
    path.push(env::var_os("PATH").unwrap_or_default());
    Ok(command
        .args(args)
        .env("PATH", path)
        .env(
            "NODE_ROUTE_VERSION",
            sdk.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .trim_start_matches("nodejs-"),
        )
        .env(
            "COREPACK_DEFAULT_TO_LATEST",
            env::var_os("COREPACK_DEFAULT_TO_LATEST").unwrap_or_else(|| "0".into()),
        )
        .env(
            "COREPACK_ENABLE_AUTO_PIN",
            env::var_os("COREPACK_ENABLE_AUTO_PIN").unwrap_or_else(|| "0".into()),
        )
        .status()?
        .code()
        .unwrap_or(1))
}

fn main() {
    match run() {
        Ok(code) => process::exit(code),
        Err(err) => {
            eprintln!("{err}");
            process::exit(1);
        }
    }
}
