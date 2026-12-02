use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Socket file name within a session directory.
pub const SOCKET_FILENAME: &str = "socket";

/// File name within a session directory recording the session shell's current
/// working directory. Written at creation and refreshed by the daemon.
pub const CWD_FILENAME: &str = "cwd";

/// Obtain the executable basename from the OS, not argv or the terminal title.
pub fn process_executable(pid: i32) -> Option<String> {
    #[cfg(target_os = "linux")]
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    #[cfg(target_os = "macos")]
    let path = {
        use nix::libc;
        use std::os::unix::ffi::OsStrExt;
        let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: proc_pidpath receives a writable buffer of the specified size.
        let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        let bytes = buf.get(..n as usize)?;
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]))
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return path.file_name()?.to_str().map(str::to_owned);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Look up the current working directory of a running process by pid.
/// Returns `None` if the process is gone or the lookup is unsupported.
#[cfg(target_os = "linux")]
pub fn process_cwd(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "macos")]
pub fn process_cwd(pid: i32) -> Option<PathBuf> {
    use nix::libc;
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: `info` is a zeroed, correctly-sized buffer for PROC_PIDVNODEPATHINFO.
    // proc_pidinfo writes at most `size` bytes and returns the number written.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        )
    };
    if n < size {
        return None;
    }
    // vip_path is a fixed-size, NUL-terminated C string buffer. Its element type
    // varies across libc versions, so read it through a byte pointer.
    let ptr = (&info.pvi_cdir.vip_path) as *const _ as *const libc::c_char;
    // SAFETY: vip_path is NUL-terminated within the fixed-size buffer above.
    let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes();
    if bytes.is_empty() {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(bytes)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_cwd(_pid: i32) -> Option<PathBuf> {
    None
}

pub fn socket_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("PTERM_SOCKET_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime_dir).join("pterm");
    }
    let uid = nix::unistd::geteuid();
    PathBuf::from(format!("/tmp/pterm-{}", uid))
}

fn unsafe_directory(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("unsafe pterm socket directory: {}", path.display()),
    )
}

fn verify_dir(path: &Path, meta: &fs::Metadata, ancestor: bool) -> io::Result<()> {
    let uid = nix::unistd::geteuid().as_raw();
    let trusted_owner = meta.uid() == uid || (ancestor && meta.uid() == 0);
    // System temp directories can be shared but sticky: another UID cannot
    // replace an entry owned by the current user or root.
    let safe_mode = meta.mode() & 0o022 == 0 || (ancestor && meta.mode() & 0o1000 != 0);
    if !meta.is_dir() || !trusted_owner || !safe_mode {
        return Err(unsafe_directory(path));
    }
    Ok(())
}

fn make_private_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

fn trusted_parent(path: &Path, create: bool) -> io::Result<PathBuf> {
    use std::path::Component;

    let uid = nix::unistd::geteuid().as_raw();
    let mut trusted = PathBuf::new();
    for part in path.components() {
        if !matches!(part, Component::RootDir | Component::Normal(_)) {
            return Err(unsafe_directory(path));
        }
        trusted.push(part.as_os_str());
        match fs::symlink_metadata(&trusted) {
            Ok(meta) if meta.file_type().is_symlink() && (meta.uid() == 0 || meta.uid() == uid) => {
                // Allow trusted system aliases, such as /tmp on macOS,
                // without continuing to operate through the alias.
                let canonical = trusted.canonicalize()?;
                let ancestors: Vec<_> = canonical.ancestors().collect();
                for dir in ancestors.into_iter().rev() {
                    verify_dir(dir, &fs::symlink_metadata(dir)?, true)?;
                }
                trusted = canonical;
            }
            Ok(meta) => verify_dir(&trusted, &meta, true)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if create {
                    make_private_dir(&trusted)?;
                    verify_dir(&trusted, &fs::symlink_metadata(&trusted)?, true)?;
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(trusted)
}

pub fn checked_socket_root(create: bool) -> io::Result<PathBuf> {
    let configured = socket_dir();
    if configured.as_os_str().is_empty() {
        return Err(unsafe_directory(&configured));
    }
    let absolute = std::path::absolute(&configured)?;
    let name = absolute
        .file_name()
        .ok_or_else(|| unsafe_directory(&absolute))?;
    let parent = absolute
        .parent()
        .ok_or_else(|| unsafe_directory(&absolute))?;
    let root = trusted_parent(parent, create)?.join(name);
    if create {
        make_private_dir(&root)?;
    }
    match fs::symlink_metadata(&root) {
        Ok(meta) => verify_dir(&root, &meta, false)?,
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(root)
}

/// Resolve the checked socket path for a relative (possibly nested) session name.
pub fn session_socket_path(session_name: &str) -> io::Result<PathBuf> {
    Ok(session_dir(session_name, false)?.join(SOCKET_FILENAME))
}

pub fn session_dir(session_name: &str, create: bool) -> io::Result<PathBuf> {
    if session_name.contains('\0')
        || session_name
            .split('/')
            .any(|part| matches!(part, "" | "." | ".." | SOCKET_FILENAME | CWD_FILENAME))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session name must contain nonempty relative components other than '.', '..', 'socket', or 'cwd'",
        ));
    }

    let mut path = checked_socket_root(create)?;
    let mut parts = session_name.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        if create {
            // Preserve migration of the pre-hierarchy socket layout only at
            // the session leaf, and never unlink a different user's socket.
            let legacy = parts.peek().is_none()
                && fs::symlink_metadata(&path).is_ok_and(|meta| {
                    meta.file_type().is_socket() && meta.uid() == nix::unistd::geteuid().as_raw()
                });
            if legacy {
                fs::remove_file(&path)?;
            }
            make_private_dir(&path)?;
        }
        match fs::symlink_metadata(&path) {
            // Let open fall through to the legacy migration in cmd_new.
            Ok(meta)
                if !create
                    && parts.peek().is_none()
                    && meta.file_type().is_socket()
                    && meta.uid() == nix::unistd::geteuid().as_raw() => {}
            Ok(meta) => verify_dir(&path, &meta, false)?,
            Err(e) if !create && e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(path)
}

/// Publish CWD metadata without following an existing file or link.
pub fn write_cwd(path: &Path, cwd: &str) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        ".cwd-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = path.with_file_name(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = file
        .write_all(cwd.as_bytes())
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Recursively find all sessions under a directory.
/// Returns session names relative to the socket root directory.
pub fn find_sessions(base: &Path, prefix: &str) -> io::Result<Vec<String>> {
    let mut sessions = Vec::new();
    if !base.exists() {
        return Ok(sessions);
    }

    if !prefix.is_empty() {
        match std::fs::symlink_metadata(base.join(SOCKET_FILENAME)) {
            Ok(meta)
                if meta.file_type().is_socket()
                    && meta.uid() == nix::unistd::geteuid().as_raw() =>
            {
                sessions.push(prefix.to_string());
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    for entry in std::fs::read_dir(base)? {
        let entry = entry?;
        let path = entry.path();
        let name = match entry.file_name().to_str() {
            Some(n) => n.to_string(),
            None => continue,
        };

        if name == SOCKET_FILENAME {
            continue;
        }

        if entry.file_type()?.is_dir()
            && fs::symlink_metadata(&path).is_ok_and(|meta| verify_dir(&path, &meta, false).is_ok())
        {
            let full_name = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", prefix, name)
            };

            let children = find_sessions(&path, &full_name)?;
            sessions.extend(children);
        }
    }

    Ok(sessions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_runtime_directory_and_cwd_are_private() {
        let dir = std::env::temp_dir().join(format!("pterm-path-modes-{}", std::process::id()));
        make_private_dir(&dir).unwrap();
        let cwd = dir.join(CWD_FILENAME);
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o077, 0);
        write_cwd(&cwd, "/initial").unwrap();
        write_cwd(&cwd, "/changed").unwrap();
        assert_eq!(fs::read_to_string(&cwd).unwrap(), "/changed");
        assert_eq!(fs::metadata(&cwd).unwrap().mode() & 0o077, 0);
        fs::remove_dir_all(dir).unwrap();
    }
}
