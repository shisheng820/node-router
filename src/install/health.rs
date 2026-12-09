//! Explicit SDK maintenance only. Never call from shim dispatch or automatic selection.
use super::{
    ChecksumPolicy, FILE_ATTRIBUTE_REPARSE_POINT, PreparedSdk, create_managed_directory,
    create_staging, prepare_sdk, sdk_dir, validate_managed_directory, write_install_receipt,
};
use crate::{semver::Version, win};
use std::{
    fs, io,
    io::Read,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

fn lock_existing(root: &Path, version: &Version) -> io::Result<fs::File> {
    validate_managed_directory(root)?;
    validate_managed_directory(&root.join("versions"))?;
    let dir = sdk_dir(root, version);
    let check_dir = || {
        validate_managed_directory(&dir).map_err(|err| {
            io::Error::other(format!(
                "expected an existing regular SDK directory at {}: {err}",
                dir.display()
            ))
        })
    };
    // Avoid creating locks/ or a version lock file when the target SDK does not exist.
    check_dir()?;
    let locks = root.join("locks");
    create_managed_directory(&locks)?;
    let lock = win::open_lock(&locks.join(format!("v{version}.lock")))?;
    check_dir()?;
    Ok(lock)
}

pub(crate) fn check(root: &Path, version: &Version) -> io::Result<usize> {
    let _lock = lock_existing(root, version)?;
    let reference = prepare_sdk(&root.join("versions"), version, ChecksumPolicy::Official)?;
    compare_distribution(&reference.dir, &sdk_dir(root, version), Path::new(""))
        .map_err(|err| io::Error::other(format!("could not verify installed v{version}: {err}")))
}

/// Walk only paths shipped by Node. Check every directory component before descending;
/// do not even enumerate user-installed packages, links, or files elsewhere in the SDK.
fn compare_distribution(reference: &Path, sdk: &Path, relative: &Path) -> io::Result<usize> {
    validate_managed_directory(&sdk.join(relative))?;
    let mut files = 0;
    for item in fs::read_dir(reference.join(relative))? {
        let item = item?;
        let name = relative.join(item.file_name());
        let expected = item.path();
        let installed = sdk.join(&name);
        let meta = fs::symlink_metadata(&expected)?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other(format!(
                "unsupported link in official archive: {}",
                name.display()
            )));
        }
        if meta.is_dir() {
            files += compare_distribution(reference, sdk, &name).map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    io::Error::other(format!(
                        "missing or unreadable directory {}: {err}",
                        name.display()
                    ))
                } else {
                    err
                }
            })?;
        } else if meta.is_file() {
            compare_file(&expected, &installed)
                .map_err(|err| io::Error::other(format!("{}: {err}", name.display())))?;
            files += 1;
        } else {
            return Err(io::Error::other(format!(
                "unsupported archive entry: {}",
                name.display()
            )));
        }
    }
    Ok(files)
}

fn compare_file(reference: &Path, sdk: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    // Check the actual opened handle, not merely a path before opening it.
    let mut installed = fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(sdk)?;
    let actual = installed.metadata()?;
    if !actual.is_file() || actual.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("not a regular file"));
    }
    let mut reference = fs::File::open(reference)?;
    let mut remaining = reference.metadata()?.len();
    if actual.len() != remaining {
        return Err(io::Error::other("size differs from the official archive"));
    }
    let (mut left, mut right) = ([0u8; 16384], [0u8; 16384]);
    while remaining != 0 {
        let len = remaining.min(left.len() as u64) as usize;
        reference.read_exact(&mut left[..len])?;
        installed.read_exact(&mut right[..len])?;
        if left[..len] != right[..len] {
            return Err(io::Error::other(
                "content differs from the official archive",
            ));
        }
        remaining -= len as u64;
    }
    Ok(())
}

pub(crate) fn repair(root: &Path, version: &Version) -> io::Result<PathBuf> {
    repair_with(root, version, |dir, ver| {
        prepare_sdk(dir, ver, ChecksumPolicy::Official)
    })
}

fn repair_with(
    root: &Path,
    version: &Version,
    prepare: impl FnOnce(&Path, &Version) -> io::Result<PreparedSdk>,
) -> io::Result<PathBuf> {
    let _version_lock = lock_existing(root, version)?;
    let prepared = prepare(&root.join("versions"), version)?;
    write_install_receipt(&prepared.dir, &prepared.receipt)?;
    let backups = root.join("repair-backups");
    create_managed_directory(&backups)?;
    let _state = crate::lock_default_file(root)?;
    let current = sdk_dir(root, version);
    let holder = create_staging(&backups, &format!("v{version}"))?;
    let backup = holder.join("sdk");
    eprintln!(
        "node-router: replacing {}; preserving the entire old SDK (including global packages) at {}",
        current.display(),
        backup.display()
    );
    let result = replace(&current, &prepared.dir, &backup, win::rename_with_retry);
    if result.is_err() {
        // Remove only an empty holder. Never recursively clean a recovery backup.
        let _ = fs::remove_dir(&holder);
    }
    result.map(|()| backup)
}

fn replace(
    current: &Path,
    prepared: &Path,
    backup: &Path,
    mut rename: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    rename(current, backup).map_err(|err| {
        io::Error::other(format!(
            "could not back up {}; old SDK left in place. Close programs using it and retry: {err}",
            current.display()
        ))
    })?;
    if let Err(publish) = rename(prepared, current) {
        match rename(backup, current) {
            Ok(()) => {
                return Err(io::Error::other(format!(
                    "could not activate replacement at {}; restored the original SDK: {publish}",
                    current.display()
                )));
            }
            Err(restore) => {
                return Err(io::Error::other(format!(
                    "could not activate replacement ({publish}) or restore automatically ({restore}); the entire original SDK remains at {}. Close programs using it and move it back to {}",
                    backup.display(),
                    current.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::{InstallReceipt, TempDirGuard, WIN_ARCH, verify_archive, write_fake_sdk};
    use std::{env, os::windows::fs::OpenOptionsExt};

    fn temp(label: &str) -> TempDirGuard {
        TempDirGuard(create_staging(&env::temp_dir(), &format!("nr-health-{label}")).unwrap())
    }

    fn fixture(path: &Path) {
        write_fake_sdk(path);
        let lib = path.join("node_modules/npm/lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("cli.js"), b"npm dependency").unwrap();
    }

    #[test]
    fn distribution_detects_missing_changed_and_wrong_version_without_running_anything() {
        let tmp = temp("compare");
        let reference = tmp.0.join("official");
        let sdk = tmp.0.join("installed");
        fixture(&reference);
        fixture(&sdk);
        // Extra packages and the local install receipt are deliberately not treated as upstream files.
        fs::create_dir_all(sdk.join("node_modules/user-tool")).unwrap();
        fs::write(sdk.join(".node-router-install.json"), b"not a manifest").unwrap();
        let check = || compare_distribution(&reference, &sdk, Path::new(""));
        assert_eq!(check().unwrap(), 4);
        for (name, changed) in [
            ("node.exe", b"\0\0\0\0".as_slice()),
            ("node.exe", b"V2"), // Same length, different runtime identity.
            ("node_modules/npm/bin/npm-cli.js", b"// bad"), // Same length, different script.
        ] {
            let path = sdk.join(name);
            let original = fs::read(&path).unwrap();
            fs::write(&path, changed).unwrap();
            assert!(
                check()
                    .unwrap_err()
                    .to_string()
                    .contains(path.file_name().unwrap().to_str().unwrap())
            );
            fs::write(path, original).unwrap();
        }
        let lib = sdk.join("node_modules/npm/lib");
        let disabled = sdk.join("node_modules/npm/lib.disabled");
        fs::rename(&lib, &disabled).unwrap();
        assert!(check().unwrap_err().to_string().contains("lib"));
        fs::rename(disabled, lib).unwrap();
        let cli = sdk.join("node_modules/npm/bin/npm-cli.js");
        fs::remove_file(cli).unwrap();
        assert!(check().unwrap_err().to_string().contains("npm-cli.js"));
    }

    fn old(root: &Path, version: &Version) -> PathBuf {
        let sdk = sdk_dir(root, version);
        let global = sdk.join("node_modules/user-tool/package.json");
        fs::create_dir_all(global.parent().unwrap()).unwrap();
        fs::write(&global, b"user package").unwrap();
        sdk
    }

    #[test]
    fn repair_preparation_failure_and_bad_archive_leave_existing_sdk_untouched() {
        let tmp = temp("prepare");
        let v = Version::new(22, 23, 5);
        let sdk = old(&tmp.0, &v);
        let result = repair_with(&tmp.0, &v, |_, _| Err(io::Error::other("offline")));
        assert!(result.unwrap_err().to_string().contains("offline"));
        let archive = tmp.0.join("download.zip");
        fs::write(&archive, b"incomplete download").unwrap();
        let result = repair_with(&tmp.0, &v, |_, _| {
            verify_archive(&archive, "download.zip", &"0".repeat(64))?;
            unreachable!("bad archive may not be extracted")
        });
        assert!(result.unwrap_err().to_string().contains("SHA-256 mismatch"));
        assert_eq!(
            fs::read(sdk.join("node_modules/user-tool/package.json")).unwrap(),
            b"user package"
        );
        assert!(!tmp.0.join("repair-backups").exists());
    }

    #[test]
    fn repair_preserves_old_globals_and_publishes_clean_receipted_sdk() {
        let tmp = temp("repair");
        let v = Version::new(22, 23, 5);
        let sdk = old(&tmp.0, &v);
        let backup = repair_with(&tmp.0, &v, |parent, version| {
            let staging = TempDirGuard(create_staging(parent, ".t-test")?);
            let dir = staging.0.join("official");
            fixture(&dir);
            let receipt = InstallReceipt {
                version: version.to_string(),
                arch: WIN_ARCH.to_string(),
                archive: "fixture.zip".into(),
                sha256: "a".repeat(64),
                shasum_origin: crate::install::DEFAULT_MIRROR.into(),
                verified_by_official: true,
            };
            Ok(PreparedSdk {
                _staging: staging,
                dir,
                receipt,
            })
        })
        .unwrap();
        assert!(backup.starts_with(tmp.0.join("repair-backups")));
        let global = "node_modules/user-tool/package.json";
        assert_eq!(fs::read(backup.join(global)).unwrap(), b"user package");
        assert!(!sdk.join(global).exists());
        assert_eq!(fs::read(sdk.join("node.exe")).unwrap(), b"MZ");
        assert!(
            crate::install::read_install_receipt(&sdk)
                .unwrap()
                .unwrap()
                .verified_by_official
        );
    }

    #[test]
    fn occupied_sdk_and_failed_swap_keep_recoverable_data() {
        let tmp = temp("rollback");
        let sdk = old(&tmp.0, &Version::new(22, 23, 5));
        let backup = tmp.0.join("backup");
        let missing_stage = tmp.0.join("missing");
        let busy = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .custom_flags(0x0200_0000)
            .open(&sdk)
            .unwrap();
        let err = replace(&sdk, &missing_stage, &backup, fs_rename).unwrap_err();
        assert!(err.to_string().contains("left in place"));
        assert!(sdk.exists() && !backup.exists());
        drop(busy);
        let err = replace(&sdk, &missing_stage, &backup, fs_rename).unwrap_err();
        assert!(err.to_string().contains("restored the original SDK"));
        let global = "node_modules/user-tool/package.json";
        assert_eq!(fs::read(sdk.join(global)).unwrap(), b"user package");
        let err = replace(&sdk, &missing_stage, &backup, |a, b| {
            if a == backup {
                Err(io::Error::other("restore refused"))
            } else {
                fs::rename(a, b)
            }
        })
        .unwrap_err();
        assert!(err.to_string().contains(&backup.display().to_string()));
        assert_eq!(fs::read(backup.join(global)).unwrap(), b"user package");
    }

    #[test]
    fn lock_existing_does_not_create_locks_for_missing_sdk() {
        let tmp = temp("missing-lock");
        fs::create_dir(tmp.0.join("versions")).unwrap();
        let err = lock_existing(&tmp.0, &Version::new(99, 0, 0)).unwrap_err();
        assert!(
            err.to_string().contains("expected an existing regular SDK"),
            "{err}"
        );
        assert!(!tmp.0.join("locks").exists());
    }

    fn fs_rename(a: &Path, b: &Path) -> io::Result<()> {
        fs::rename(a, b)
    }
}
