//! Read-only diagnostics. Never execute candidates discovered on PATH.
use super::{
    COREPACK_ENTRIES, CorepackSource, RouterGeneration, SHIM_NAMES, Version, find_cmd_shim,
    install, resolve_corepack_script, router_generation, same_directory, win,
};
use std::{collections::BTreeMap, env, path::Path};

pub(super) fn check_path() -> usize {
    let exe = env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(Path::parent);
    let cwd = win::cmd_searches_current_directory()
        .then(|| env::current_dir().ok())
        .flatten();
    let path = env::var_os("PATH").unwrap_or_default();
    let pathext = env::var_os("PATHEXT").unwrap_or_default();
    let mut healthy = Vec::new();
    for &name in SHIM_NAMES {
        let Some(first) = find_cmd_shim(name, cwd.as_deref(), &path, &pathext) else {
            println!(
                "[WARN] CMD PATH {name}: not found; run `node-router setup` and check PATH / PATHEXT"
            );
            continue;
        };
        let generation = if first
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            match router_generation(&first) {
                Ok(value) => value,
                Err(error) => {
                    println!(
                        "[WARN] CMD PATH {name}: could not inspect {}: {error}",
                        first.display()
                    );
                    continue;
                }
            }
        } else {
            None
        };
        let reason = match generation {
            Some(RouterGeneration::Current)
                if exe_dir
                    .zip(first.parent())
                    .is_some_and(|(a, b)| same_directory(a, b)) =>
            {
                healthy.push(name);
                continue;
            }
            Some(RouterGeneration::Current) if exe_dir.is_none() => {
                "cannot verify the running installation directory"
            }
            Some(RouterGeneration::Current) => "another Node Router installation; check PATH order",
            Some(RouterGeneration::Legacy) => {
                "legacy Node Router; run `node-router setup` and check PATH order"
            }
            None if cwd
                .as_deref()
                .zip(first.parent())
                .is_some_and(|(a, b)| same_directory(a, b)) =>
            {
                "external command in the current directory (takes precedence in CMD)"
            }
            None => "external command; check PATH / PATHEXT if this is not intentional",
        };
        println!("[WARN] CMD PATH {name}: {} ({reason})", first.display());
    }
    if let Some(dir) = exe_dir
        && !healthy.is_empty()
    {
        println!(
            "[OK]   CMD PATH    : {} -> {}",
            healthy.join(", "),
            dir.display()
        );
    }
    SHIM_NAMES.len() - healthy.len()
}

pub(super) fn check_corepack(
    root: &Path,
    current: Option<&Version>,
    default: Option<&Version>,
) -> usize {
    let mut warnings = 0;
    if current.is_none() && default.is_none() {
        println!("[NOTE] Corepack    : not checked (no resolved SDK)");
    }
    for (role, version) in [
        (
            if current == default {
                "current/default"
            } else {
                "current"
            },
            current,
        ),
        ("default", default.filter(|v| Some(*v) != current)),
    ] {
        let Some(version) = version else {
            continue;
        };
        let sdk = install::sdk_dir(root, version);
        let mut groups = BTreeMap::new();
        // Combine identical outcomes but keep the entry names visible (a
        // partial dist can legitimately route each entry to a different source).
        for &entry in COREPACK_ENTRIES {
            let key = match resolve_corepack_script(&sdk, root, entry) {
                Ok((script, source)) => {
                    let label = match source {
                        CorepackSource::Bundled => "bundled",
                        CorepackSource::Configured => "NODE_ROUTE_COREPACK_DIST",
                        CorepackSource::Managed => "managed fallback",
                    };
                    (
                        false,
                        format!("{label} at {}", script.parent().unwrap().display()),
                    )
                }
                Err(err) => (true, err.to_string()),
            };
            groups.entry(key).or_insert_with(Vec::new).push(entry);
        }
        for ((missing, message), names) in groups {
            let status = if missing { "WARN" } else { "OK" };
            println!(
                "[{status}] Corepack: {role} v{version} ({}): {message}",
                names.join(", ")
            );
            warnings += usize::from(missing);
        }
    }
    warnings
}
