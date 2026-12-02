use nix::libc;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;

pub fn connect(path: &Path) -> io::Result<UnixStream> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_socket() || metadata.uid() != nix::unistd::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted pterm socket",
        ));
    }
    let stream = UnixStream::connect(path)?;
    verify_peer(&stream)?;
    Ok(stream)
}

pub fn verify_peer(stream: &impl AsFd) -> io::Result<()> {
    if peer_uid(stream)? != nix::unistd::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "pterm socket peer belongs to another user",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &impl AsFd) -> io::Result<libc::uid_t> {
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: The borrowed socket stays open and both output pointers have
    // space for the sizes passed to getsockopt.
    let result = unsafe {
        libc::getsockopt(
            stream.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid peer credentials",
        ));
    }
    // SAFETY: Successful SO_PEERCRED filled a complete ucred above.
    Ok(unsafe { cred.assume_init() }.uid)
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &impl AsFd) -> io::Result<libc::uid_t> {
    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: The socket stays open and both outputs are writable.
    if unsafe { libc::getpeereid(stream.as_fd().as_raw_fd(), &mut uid, &mut gid) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_uid(_: &impl AsFd) -> io::Result<libc::uid_t> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "pterm peer authentication requires Linux or macOS",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_both_ends_of_a_same_user_connection() {
        let (left, right) = UnixStream::pair().unwrap();
        verify_peer(&left).unwrap();
        verify_peer(&right).unwrap();
    }
}
