use std::{
    fs,
    io::{self, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf, Prefix},
    process, thread,
    time::Duration,
};

type Bool = i32;
type Dword = u32;

#[link(name = "pathcch")]
unsafe extern "system" {
    fn PathCchStripPrefix(path: *mut u16, len: usize) -> i32;
}

// Rust returns a verbatim path from canonicalize. That spelling is valid for
// filesystem operations, but not necessarily for JS argv (e.g. npm's lstat).
// Only drive and UNC paths have a conventional spelling; leave device and
// volume namespaces intact. Avoid lossy string conversion for Windows paths.
fn conventional_root(path: &Path) -> Option<PathBuf> {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
    };
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    if !matches!(
        prefix.kind(),
        Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _)
    ) {
        return None;
    }
    let mut buf: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: writable NUL-terminated UTF-16 buffer; length includes the NUL.
    if unsafe { PathCchStripPrefix(buf.as_mut_ptr(), buf.len()) } != 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0)?;
    Some(PathBuf::from(OsString::from_wide(&buf[..len])))
}

pub fn interop_root(target: PathBuf) -> PathBuf {
    // DOS normalization can change names (e.g. a trailing period). Never
    // use a prettified path for a different object. This runs only for an
    // explicitly redirected root, not for ordinary roots or SDK children.
    conventional_root(&target)
        .filter(|p| fs::canonicalize(p).is_ok_and(|resolved| resolved == target))
        .unwrap_or(target)
}

const CTRL_C_EVENT: Dword = 0;
const CTRL_BREAK_EVENT: Dword = 1;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_SHARE_READ_WRITE: u32 = 0x3;

fn is_transient_rename_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
    )
}

/// Rename `from` to `to`, retrying briefly on transient Windows sharing/access
/// violations (e.g. Windows Defender real-time scan or concurrent reader).
pub fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    const DELAYS_MS: &[u64] = &[25, 50, 100, 150, 250, 400, 600];
    let mut last_err = match fs::rename(from, to) {
        Ok(()) => return Ok(()),
        Err(err) if is_transient_rename_error(&err) => err,
        Err(err) => return Err(err),
    };
    for &delay in DELAYS_MS {
        thread::sleep(Duration::from_millis(delay));
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if is_transient_rename_error(&err) => last_err = err,
            Err(err) => return Err(err),
        }
    }
    Err(last_err)
}

unsafe extern "system" {
    fn NeedCurrentDirectoryForExePathW(exe_name: *const u16) -> Bool;
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(Dword) -> Bool>,
        add: Bool,
    ) -> Bool;
}

pub fn cmd_searches_current_directory() -> bool {
    // CMD uses this API to respect NoDefaultCurrentDirectoryInExePath.
    const NODE: [u16; 5] = [b'n' as u16, b'o' as u16, b'd' as u16, b'e' as u16, 0];
    unsafe { NeedCurrentDirectoryForExePathW(NODE.as_ptr()) != 0 }
}

fn open_lock_handle(path: &Path) -> io::Result<fs::File> {
    // Deny delete sharing so another caller cannot replace the locked file.
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|err| io::Error::other(format!("cannot open {}: {err}", path.display())))?;
    let meta = lock.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(format!(
            "lock must be a regular file: {}",
            path.display()
        )));
    }
    Ok(lock)
}

pub fn open_lock(path: &Path) -> io::Result<fs::File> {
    let lock = open_lock_handle(path)?;
    lock.lock()?;
    Ok(lock)
}

pub fn try_open_lock(path: &Path) -> io::Result<Option<fs::File>> {
    let lock = open_lock_handle(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

pub fn write_config_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("configuration path has no parent directory"))?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let check_target = || match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 =>
        {
            Ok(())
        }
        Ok(_) => Err(io::Error::other(format!(
            "refusing to replace non-regular configuration file {}",
            path.display()
        ))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    };
    check_target()?;
    fs::create_dir_all(directory)?;
    for attempt in 0..16 {
        let temp = directory.join(format!(".{name}.{}.{attempt}.tmp", process::id()));
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&temp)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let written = file.write_all(data).and_then(|()| file.sync_all());
        drop(file);
        let result = written
            .and_then(|()| check_target())
            .and_then(|()| rename_with_retry(&temp, path));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        return result;
    }
    Err(io::Error::other(format!(
        "no free temporary file name for {}",
        path.display()
    )))
}

unsafe extern "system" fn ignore_ctrl_c(ctrl_type: Dword) -> Bool {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => 1,
        _ => 0,
    }
}

/// Ignore CTRL_C_EVENT and CTRL_BREAK_EVENT in the parent router process so
/// the spawned child (e.g. Node REPL or dev server) receives the signal and
/// exits cleanly without the router terminating prematurely.
pub fn install_ctrl_handler() {
    unsafe {
        SetConsoleCtrlHandler(Some(ignore_ctrl_c), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn conventional_spelling_distinguishes_dos_unc_and_device_namespaces() {
        for (path, expected) in [
            (r"\\?\C:\data dir\日本語", Some(r"C:\data dir\日本語")),
            (r"\\?\UNC\server\share\data", Some(r"\\server\share\data")),
            (
                r"\\?\Volume{00000000-0000-0000-0000-000000000000}\data",
                None,
            ),
            (r"\\.\pipe\example", None),
            (r"C:\already-normal", None),
        ] {
            assert_eq!(
                conventional_root(Path::new(path)),
                expected.map(PathBuf::from)
            );
        }
    }

    #[test]
    fn rename_with_retry_recovers_from_transient_lock() {
        let base = env::temp_dir().join(format!("node-router-test-rename-retry-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let src = base.join("src-dir");
        let dst = base.join("dst-dir");
        fs::create_dir(&src).unwrap();
        let file = src.join("node.exe");
        fs::write(&file, b"MZ").unwrap();

        // Hold a non-delete-sharing handle briefly to simulate AV scan.
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&file)
            .unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            drop(lock);
        });

        rename_with_retry(&src, &dst).unwrap();
        releaser.join().unwrap();
        assert!(!src.exists());
        assert!(dst.join("node.exe").is_file());

        let _ = fs::remove_dir_all(&base);
    }
}
