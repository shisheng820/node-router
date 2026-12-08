use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{self, Command},
};

fn version(dir: &Path) -> io::Result<String> {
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
    env::var("NODE_ROUTE_DEFAULT").map_err(io::Error::other)
}

fn run() -> io::Result<i32> {
    let selected = version(&env::current_dir()?)?;
    let selected = selected.strip_prefix('v').unwrap_or(&selected);
    // shortcut: exact installed versions only; add range and LTS resolution before deployment.
    let fields: Vec<_> = selected.split('.').collect();
    if fields.len() != 3
        || fields
            .iter()
            .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(io::Error::other(format!(
            "expected an exact Node version, got {selected:?}"
        )));
    }
    let root = PathBuf::from(env::var_os("NODE_ROUTE_ROOT").unwrap_or_default());
    if !root.is_absolute() {
        return Err(io::Error::other(
            "NODE_ROUTE_ROOT must be an absolute SDK cache path",
        ));
    }
    let sdk = root
        .join("nodejs")
        .join(format!("v-{selected}"))
        .join(format!("nodejs-{selected}"));
    let node = sdk.join("node.exe");
    fs::metadata(&node)?;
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
        "npm" => {
            let mut command = Command::new(&node);
            command.arg(
                sdk.join("node_modules")
                    .join("npm")
                    .join("bin")
                    .join("npm-cli.js"),
            );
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
