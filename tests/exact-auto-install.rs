#![cfg(windows)]

use std::{
    env, fs,
    path::PathBuf,
    process::{self, Command},
};

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn exact_missing_or_incomplete_uses_auto_install_only_on_explicit_opt_in() {
    let tmp = Temp(env::temp_dir().join(format!("nr-auto-install-test-{}", process::id())));
    fs::create_dir(&tmp.0).unwrap();
    let shim = tmp.0.join("node.exe");
    fs::copy(env!("CARGO_BIN_EXE_node-router"), &shim).unwrap();
    let sdk = tmp.0.join("versions/v22.23.5");
    for incomplete in [false, true] {
        if incomplete {
            fs::create_dir_all(&sdk).unwrap();
            fs::write(sdk.join("node.exe"), b"inert test data; must not run").unwrap();
        }
        for auto in ["0", "1"] {
            // An explicit non-URL guarantees that reaching the remote path is observable
            // without downloading anything. Environment overrides are confined to the child.
            let out = Command::new(&shim)
                .arg("--version")
                .current_dir(&tmp.0)
                .env("NODE_ROUTE_ROOT", &tmp.0)
                .env("NODE_ROUTE_VERSION", "22.23.5")
                .env("NODE_ROUTE_AUTO_INSTALL", auto)
                .env("NODE_ROUTE_MIRROR", "invalid")
                .output()
                .unwrap();
            assert!(!out.status.success());
            let stderr = String::from_utf8_lossy(&out.stderr);
            let needle = if auto == "1" {
                "NODE_ROUTE_MIRROR"
            } else if incomplete {
                "incomplete SDK"
            } else {
                "no installed Node.js"
            };
            assert!(stderr.contains(needle), "{stderr}");
        }
    }
}
