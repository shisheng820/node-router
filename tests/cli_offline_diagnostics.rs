// These tests invoke the real CLI as subprocesses: no process-wide env/cwd race,
// downloads, or access to the user's SDK root / bundled fallback index.
use std::{
    env, fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture {
    dir: PathBuf,
    root: PathBuf,
    project: PathBuf,
    exe: PathBuf,
}

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Fixture {
    fn new() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = env::temp_dir().join(format!(
            "node-router-cli-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let root = dir.join("root");
        let project = dir.join("project");
        let exe = dir.join("node-router.exe");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_node-router"), &exe).unwrap();
        Self {
            dir,
            root,
            project,
            exe,
        }
    }
    fn sdk(&self, version: &str) {
        let dir = self.root.join("versions").join(format!("v{version}"));
        let npm = dir.join("node_modules/npm/bin");
        fs::create_dir_all(&npm).unwrap();
        fs::write(dir.join("node.exe"), b"MZ").unwrap();
        for file in ["npm-cli.js", "npx-cli.js"] {
            fs::write(npm.join(file), b"// fixture").unwrap();
        }
    }
    fn index(&self) {
        let mut rows = Vec::new();
        for (version, lts) in [
            ("22.20.0", "Jod"),
            ("22.20.1", "Jod"),
            ("22.23.5", "Jod"),
            ("24.0.0", "Krypton"),
        ] {
            rows.push(
                serde_json::json!({"version":format!("v{version}"),"lts":lts,
                "files":["win-x64-zip","win-arm64-zip","win-x86-zip"]}),
            );
        }
        fs::write(
            self.root.join("node-releases.json"),
            serde_json::to_vec(&rows).unwrap(),
        )
        .unwrap();
    }
    fn run(&self, args: &[&str]) -> Output {
        let o = Command::new(&self.exe)
            .args(args)
            .current_dir(&self.project)
            .env("NODE_ROUTE_ROOT", &self.root)
            .env_remove("NODE_ROUTE_VERSION")
            .env_remove("NODE_ROUTE_DEFAULT")
            // The online path deterministically fails before network IO.
            .env("NODE_ROUTE_MIRROR", "invalid-mirror")
            .env("NODE_ROUTE_AUTO_INSTALL", "1")
            .output()
            .unwrap();
        Output {
            ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn offline_matches_healthy_local_versions_without_entering_online_pipeline() {
    let f = Fixture::new();
    for version in ["22.20.0", "22.20.1", "24.0.0"] {
        f.sdk(version);
    }
    // An incomplete SDK must never beat the highest healthy match.
    fs::create_dir_all(f.root.join("versions/v22.99.0")).unwrap();
    f.index();
    for (spec, expected) in [
        ("v22.20.0", "22.20.0"),
        ("22", "22.20.1"),
        ("22.x", "22.20.1"),
        (">=22.20.0 <22.21.0", "22.20.1"),
        ("lts/jod", "22.20.1"),
        ("lts/-1", "22.20.1"),
    ] {
        let r = f.run(&["i", "--offline", spec]);
        assert!(
            r.ok && r
                .stderr
                .contains(&format!("reusing installed Node.js v{expected} ")),
            "{}",
            r.stderr
        );
    }
    let online = f.run(&["install", "22"]);
    assert!(
        !online.ok && online.stderr.contains("NODE_ROUTE_MIRROR"),
        "{}",
        online.stderr
    );
    // Project spec and flag order; use the same default derivation as online install.
    fs::write(f.project.join(".nvmrc"), b"lts/-1").unwrap();
    let r = f.run(&["install", "-d", "--offline"]);
    assert!(r.ok && r.stderr.contains(".nvmrc"), "{}", r.stderr);
    let default = f.root.join("default");
    assert_eq!(fs::read_to_string(&default).unwrap().trim(), "22");
    let r = f.run(&["install", "~22.20.0", "--default", "--offline"]);
    assert!(r.ok, "{}", r.stderr);
    let before = fs::read(&default).unwrap();
    assert_eq!(String::from_utf8_lossy(&before).trim(), "~22.20.0");
    for args in [
        vec!["install", "--offline", "99", "--default"],
        vec!["install", "--offline", "22", "unexpected"],
    ] {
        let r = f.run(&args);
        assert!(!r.ok, "{}", r.stderr);
        if args.contains(&"99") {
            assert!(
                r.stderr.contains("offline mode cannot download")
                    && r.stderr.contains("node-router install \"99\""),
                "{}",
                r.stderr
            );
        }
        assert_eq!(fs::read(&default).unwrap(), before);
    }
    for corrupt in [false, true] {
        let index = f.root.join("node-releases.json");
        if corrupt {
            fs::write(index, b"{ broken").unwrap();
        } else {
            fs::remove_file(index).unwrap();
        }
        let r = f.run(&["install", "--offline", "--default", "lts/jod"]);
        assert!(
            !r.ok
                && r.stderr.contains("node-releases.json")
                && !r.stderr.contains("NODE_ROUTE_MIRROR"),
            "{}",
            r.stderr
        );
        assert_eq!(fs::read(&default).unwrap(), before);
    }
}

#[test]
fn list_differentiates_config_errors_cache_errors_and_real_misses() {
    let f = Fixture::new();
    f.sdk("22.20.0");
    let project = f.project.join(".node-version");
    let default = f.root.join("default");
    fs::write(&default, b"22").unwrap();
    fs::write(&project, b"22").unwrap();
    let r = f.run(&["list"]);
    assert!(
        r.ok && r.stdout.contains("v22.20.0 (active, default)") && r.stderr.is_empty(),
        "{} {}",
        r.stdout,
        r.stderr
    );
    for (bytes, expected) in [
        (b"".as_slice(), "no Node version specified"),
        (b"invalid-version", "invalid"),
        (&[0xc3, 0x28, 0xff], "UTF-8"),
    ] {
        fs::write(&project, bytes).unwrap();
        let r = f.run(&["list"]);
        assert!(
            r.ok && r.stdout.contains("(default)")
                && r.stderr.contains(expected)
                && r.stderr.contains(".node-version")
                && !r.stderr.contains("not installed"),
            "{} {}",
            r.stdout,
            r.stderr
        );
    }
    fs::write(&project, b"lts/jod").unwrap();
    for broken in [false, true] {
        if broken {
            fs::write(f.root.join("node-releases.json"), b"{broken").unwrap();
        }
        let r = f.run(&["list"]);
        assert!(
            r.ok && r.stderr.contains("node-releases.json") && !r.stderr.contains("not installed"),
            "{}",
            r.stderr
        );
    }
    fs::write(&project, b"99.99.99").unwrap();
    let r = f.run(&["list"]);
    assert!(
        r.ok && r.stderr.contains("not installed") && r.stderr.contains(".node-version"),
        "{}",
        r.stderr
    );
    fs::write(&project, b"22").unwrap();
    fs::write(&default, b"invalid-version").unwrap();
    let r = f.run(&["list"]);
    assert!(
        r.ok && r.stdout.contains("(active)")
            && r.stderr.contains("default")
            && r.stderr.contains("invalid")
            && !r.stderr.contains("not installed"),
        "{} {}",
        r.stdout,
        r.stderr
    );
    fs::remove_file(&project).unwrap();
    fs::remove_file(&default).unwrap();
    fs::remove_dir_all(f.root.join("versions")).unwrap();
    let r = f.run(&["ls"]);
    assert!(
        r.ok && r.stdout.contains("No Node.js versions installed")
            && r.stderr.contains("not configured"),
        "{} {}",
        r.stdout,
        r.stderr
    );
    fs::create_dir(&default).unwrap(); // A directory cannot be read as a config file.
    let r = f.run(&["list"]);
    assert!(
        r.ok && r.stdout.contains("No Node.js versions installed")
            && r.stderr.matches("failed to read").count() == 1,
        "{} {}",
        r.stdout,
        r.stderr
    );
}

#[test]
fn diagnostics_recommend_compatible_same_major_updates_for_each_source() {
    let f = Fixture::new();
    f.sdk("22.20.0");
    f.index();
    fs::write(f.root.join("default"), b"22").unwrap();
    let project = f.project.join(".node-version");
    for req in ["~22.20.0", ">=22.20.0 <22.21.0"] {
        fs::write(&project, req).unwrap();
        let d = f.run(&["doctor"]).stdout;
        let lines: Vec<_> = d.lines().filter(|s| s.contains("Updates     :")).collect();
        assert!(
            lines
                .iter()
                .any(|s| s.contains("default") && s.contains("compatible update: v22.23.5")),
            "{d}"
        );
        assert!(
            lines
                .iter()
                .any(|s| s.contains("current dir") && s.contains("compatible update: v22.20.1")),
            "{d}"
        );
        assert!(d.contains("node-router install \"22.20.1\""), "{d}");
    }
    f.sdk("22.23.5");
    let d = f.run(&["doctor"]).stdout;
    assert!(
        d.contains("v22.23.5 installed but outside this request")
            && !d.contains("node-router install \"22.23.5\""),
        "{d}"
    );
    let l = f.run(&["list"]).stdout;
    assert!(
        l.contains("inventory: v22.23.5 installed on same major")
            && l.contains("compatible update: v22.20.1"),
        "{l}"
    );
    fs::write(&project, b"22.20.0").unwrap();
    let d = f.run(&["doctor"]).stdout;
    assert!(
        d.contains("exact pin") && !d.contains("node-router install \"22.23.5\""),
        "{d}"
    );
    fs::write(&project, b">=22.20.0 <22.20.1").unwrap();
    let d = f.run(&["doctor"]).stdout;
    assert!(
        d.contains("outside this request") && !d.contains("compatible update:"),
        "{d}"
    );
    fs::write(&project, b"lts/-1").unwrap();
    let d = f.run(&["doctor"]).stdout;
    assert!(!d.contains("compatible update: v24"), "{d}");
}

#[test]
fn explicitly_selected_junction_and_real_root_share_management_state() {
    let mut f = Fixture::new();
    f.sdk("22.1.0");
    f.sdk("20.1.0");
    let real = f.root.clone();
    // Fixed relative operands: no user paths interpreted by cmd, no elevation needed.
    let cmd = PathBuf::from(env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe");
    let mklink = Command::new(cmd)
        .current_dir(&f.dir)
        .args(["/D", "/C", "mklink", "/J", "alias", "root"])
        .output()
        .unwrap();
    assert!(mklink.status.success(), "{mklink:?}");
    f.root = f.dir.join("alias");
    for args in [
        &["default", "20.1.0"][..],
        &["install", "--offline", "--default", "22.1.0"],
        &["current"],
        &["install", "--default", "22.1.0"],
        &["uninstall", "20.1.0"],
        &["gc", "--dry-run"],
    ] {
        let output = f.run(args);
        assert!(output.ok, "{args:?}: {}", output.stderr);
    }
    assert_eq!(fs::read(real.join("default")).unwrap(), b"22.1.0\n");
    assert!(real.join("versions/v22.1.0/node.exe").is_file());
    assert!(!real.join("versions/v20.1.0").exists());
    assert!(real.join("locks/default.lock").is_file());
    // Trailing backslash on a junction root must resolve to the same canonical target.
    let alias_with_slash = format!("{}\\", f.dir.join("alias").display());
    f.root = PathBuf::from(&alias_with_slash);
    let via_slash = f.run(&["current"]);
    assert!(via_slash.ok, "{}", via_slash.stderr);
    let root_line = via_slash
        .stdout
        .lines()
        .find(|line| line.starts_with("Root    : "))
        .unwrap_or("");
    assert!(
        !root_line.contains("alias"),
        "expected canonical target, got: {root_line}"
    );
    f.root = f.dir.join("alias");
    fs::remove_dir(&f.root).unwrap(); // remove the link itself
    f.root = real;
    let current = f.run(&["current"]);
    assert!(current.ok && current.stdout.contains("Version : v22.1.0"));
}

#[test]
fn incomplete_sdk_current_hints_repair() {
    let f = Fixture::new();
    let sdk = f.root.join("versions/v22.23.5");
    fs::create_dir_all(&sdk).unwrap();
    fs::write(sdk.join("node.exe"), b"MZ").unwrap();
    fs::write(f.project.join(".node-version"), b"22.23.5").unwrap();
    let res = f.run(&["current"]);
    assert!(!res.ok);
    assert!(
        res.stderr.contains("node-router repair 22.23.5"),
        "{}",
        res.stderr
    );
}

#[test]
fn noncanonical_exact_sdk_reports_repair_before_remote_lookup() {
    let f = Fixture::new();
    f.sdk("22.23.5");
    let sdk = f.root.join("versions/v22.23.5");
    let tmp = f.root.join("versions/rename-temp");
    let uppercase = f.root.join("versions/V22.23.5");
    fs::rename(&sdk, &tmp).unwrap();
    fs::rename(&tmp, &uppercase).unwrap();
    fs::write(f.project.join(".node-version"), b"=22.23.5").unwrap();

    for args in [
        &["current"][..],
        &["install", "=22.23.5"],
        &["install", "--offline", "--default", "=22.23.5"],
    ] {
        let res = f.run(args);
        assert!(!res.ok, "{args:?} unexpectedly succeeded");
        assert!(
            res.stderr.contains("non-canonical SDK"),
            "{args:?}: {}",
            res.stderr
        );
        assert!(
            res.stderr.contains("node-router repair 22.23.5"),
            "{args:?}: {}",
            res.stderr
        );
        assert!(
            !res.stderr.contains("NODE_ROUTE_MIRROR"),
            "{args:?}: {}",
            res.stderr
        );
    }

    let shim = f.dir.join("node.exe");
    fs::copy(&f.exe, &shim).unwrap();
    for auto in ["0", "1"] {
        let out = Command::new(&shim)
            .arg("--version")
            .current_dir(&f.project)
            .env("NODE_ROUTE_ROOT", &f.root)
            .env("NODE_ROUTE_VERSION", "=22.23.5")
            .env_remove("NODE_ROUTE_DEFAULT")
            .env("NODE_ROUTE_MIRROR", "invalid-mirror")
            .env("NODE_ROUTE_AUTO_INSTALL", auto)
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("non-canonical SDK"),
            "auto={auto}: {stderr}"
        );
        assert!(
            stderr.contains("node-router repair 22.23.5"),
            "auto={auto}: {stderr}"
        );
        assert!(
            !stderr.contains("NODE_ROUTE_MIRROR"),
            "auto={auto}: {stderr}"
        );
    }
    assert_eq!(fs::read(uppercase.join("node.exe")).unwrap(), b"MZ");
    assert!(!f.root.join("default").exists());
}
