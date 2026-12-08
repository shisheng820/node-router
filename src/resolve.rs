use node_semver::{Range, Version};
use serde_json::Value;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

enum Request {
    Range(Range),
    Lts(String),
}

fn request(input: &str) -> io::Result<Request> {
    if let Some(line) = input.strip_prefix("lts/") {
        if line == "*" || (!line.is_empty() && line.bytes().all(|c| c.is_ascii_alphabetic())) {
            return Ok(Request::Lts(line.to_ascii_lowercase()));
        }
    }
    if input.is_empty() {
        return Err(io::Error::other("empty Node version request"));
    }
    let range = Range::parse(input).map_err(io::Error::other)?;
    Ok(Request::Range(range))
}

fn matches(request: &Request, version: &Version, release: Option<&Value>) -> bool {
    match request {
        Request::Range(range) => range.satisfies(version),
        Request::Lts(line) => release
            .and_then(|entry| entry["lts"].as_str())
            .is_some_and(|name| line == "*" || name.eq_ignore_ascii_case(line)),
    }
}

fn index(refresh: bool) -> io::Result<Vec<Value>> {
    let data = if refresh {
        let curl = PathBuf::from(env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
            .join("System32")
            .join("curl.exe");
        let output = Command::new(curl)
            .args([
                "-q",
                "-fsSL",
                "--max-time",
                "30",
                "https://nodejs.org/dist/index.json",
            ])
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "Node release index: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        output.stdout
    } else {
        let exe = env::current_exe()?;
        fs::read(exe.with_file_name("node-releases.json")).map_err(|err| {
            io::Error::other(format!(
                "LTS selection requires node-releases.json beside the router: {err}"
            ))
        })?
    };
    serde_json::from_slice(&data).map_err(io::Error::other)
}

fn sdk(root: &Path, version: &Version) -> PathBuf {
    root.join(format!("v-{version}"))
        .join(format!("nodejs-{version}"))
}

pub fn resolve(cache: &Path, input: &str) -> io::Result<PathBuf> {
    let request = request(input)?;
    let root = cache.join("nodejs");
    let auto = env::var("NODE_ROUTE_AUTO_INSTALL").as_deref() == Ok("1");
    let releases = if matches!(request, Request::Lts(_)) {
        match index(false) {
            Ok(releases) => releases,
            Err(_) if auto => index(true)?,
            Err(err) => return Err(err),
        }
    } else {
        Vec::new()
    };
    let installed = fs::read_dir(&root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| Version::parse(entry.file_name().to_str()?.strip_prefix("v-")?).ok())
        .filter(|version| {
            let tag = format!("v{version}");
            matches(
                &request,
                version,
                releases.iter().find(|entry| entry["version"] == tag),
            ) && sdk(&root, version).join("node.exe").is_file()
        })
        .max();
    if let Some(version) = installed {
        return Ok(sdk(&root, &version));
    }
    if !auto {
        return Err(io::Error::other(format!(
            "no installed Node matches {input:?}; install it with vfox or set NODE_ROUTE_AUTO_INSTALL=1"
        )));
    }
    let target = if cfg!(target_arch = "aarch64") {
        "win-arm64-zip"
    } else {
        "win-x64-zip"
    };
    let selected = index(true)?
        .iter()
        .filter_map(|entry| {
            let version = Version::parse(entry["version"].as_str()?.strip_prefix("v")?).ok()?;
            let available = entry["files"].as_array()?.iter().any(|file| file == target);
            (available && matches(&request, &version, Some(entry))).then_some(version)
        })
        .max()
        .ok_or_else(|| io::Error::other(format!("no downloadable Node matches {input:?}")))?;
    let vfox = PathBuf::from(env::var_os("NODE_ROUTE_VFOX").unwrap_or_default());
    if !vfox.is_absolute() {
        return Err(io::Error::other(
            "set NODE_ROUTE_VFOX to the absolute vfox.exe path for auto-install",
        ));
    }
    fs::create_dir_all(&root)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(format!(".node-router-{selected}.lock")))?;
    lock.lock()?;
    let sdk = sdk(&root, &selected);
    if !sdk.join("node.exe").is_file() {
        let status = Command::new(vfox)
            .args(["install", "--yes", &format!("nodejs@{selected}")])
            .current_dir(cache)
            .stdout(std::process::Stdio::inherit())
            .status()?;
        if !status.success() || !sdk.join("node.exe").is_file() {
            return Err(io::Error::other(format!(
                "vfox did not install Node {selected} in {}",
                cache.display()
            )));
        }
    }
    Ok(sdk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_ranges_and_lts() {
        let version = Version::parse("22.22.2").unwrap();
        for spec in [
            "22",
            "22.22",
            ">=22 <23",
            "20.x || 22.x",
            "22.20.0 - 22.23.0",
        ] {
            assert!(matches(&request(spec).unwrap(), &version, None), "{spec}");
        }
        assert!(!matches(&request("22.22.1").unwrap(), &version, None));
        let lts = serde_json::json!({"lts":"Jod"});
        assert!(matches(&request("lts/*").unwrap(), &version, Some(&lts)));
        assert!(matches(&request("lts/jod").unwrap(), &version, Some(&lts)));
        assert!(!matches(
            &request("lts/iron").unwrap(),
            &version,
            Some(&lts)
        ));
        assert!(request("../bad").is_err());
    }
}
