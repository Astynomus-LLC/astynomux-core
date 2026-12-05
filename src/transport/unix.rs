use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use rustix::process::geteuid;
use tokio::net::UnixListener;
pub use tokio::net::UnixStream as Stream;

pub(crate) fn check_private_dir(path: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_dir() || m.uid() != geteuid().as_raw() || m.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be a private directory owned by the current user (mode 0700)",
                path.display()
            ),
        ));
    }
    Ok(())
}

pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    // Check parents *before* using them: 0700 on the leaf is not enough if another
    // account can rename it. Sticky shared directories such as /tmp protect entries
    // owned by us or root. Also check every component of a symlink's target.
    secure_parents(&std::path::absolute(path)?, geteuid().as_raw(), 0)?;
    check_private_dir(path)
}

fn secure_parents(path: &Path, uid: u32, links: usize) -> io::Result<()> {
    if links > 40 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "too many directory symlinks",
        ));
    }
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        let meta = match fs::symlink_metadata(&prefix) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound && links == 0 => {
                match create_private_dir(&prefix) {
                    Ok(()) => continue,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        fs::symlink_metadata(&prefix)?
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        };
        let symlink = meta.is_symlink();
        if (meta.uid() != uid && meta.uid() != 0)
            || (!symlink
                && (!meta.is_dir() || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("untrusted directory in private path: {}", prefix.display()),
            ));
        }
        if symlink {
            let target = prefix.with_file_name(fs::read_link(&prefix)?);
            secure_parents(&target, uid, links + 1)?;
        }
    }
    Ok(())
}

pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

pub(crate) struct Listener {
    inner: UnixListener,
    path: PathBuf,
    device: u64,
    inode: u64,
}

pub(super) fn socket_id(path: &Path) -> io::Result<super::SocketId> {
    let m = fs::symlink_metadata(path)?;
    if !m.file_type().is_socket() || m.uid() != geteuid().as_raw() {
        return Err(super::conflict());
    }
    Ok((m.dev(), m.ino().into()))
}

pub(super) fn unlink_socket(path: &Path, id: super::SocketId) -> io::Result<()> {
    if socket_id(path)? != id {
        return Err(super::conflict());
    }
    fs::remove_file(path)
}

pub(crate) fn same_directory(a: &Path, b: &Path) -> io::Result<bool> {
    let a = fs::metadata(a)?;
    let b = fs::metadata(b)?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

impl Listener {
    pub(super) fn bind(path: &Path) -> io::Result<Self> {
        let inner = UnixListener::bind(path)?;
        let meta = fs::symlink_metadata(path)?;
        let listener = Self {
            inner,
            path: path.to_owned(),
            device: meta.dev(),
            inode: meta.ino(),
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    pub(super) fn socket_id(&self) -> io::Result<super::SocketId> {
        Ok((self.device, self.inode.into()))
    }

    pub(super) async fn accept(&self) -> io::Result<Stream> {
        loop {
            let (stream, _) = self.inner.accept().await?;
            match stream.peer_cred() {
                Ok(peer) if peer.uid() == geteuid().as_raw() => return Ok(stream),
                Ok(_) => continue,
                // Darwin can report ENOTCONN here if a local client closed
                // between connect and accept. Reject the peer, not the listener.
                Err(e) if e.kind() == io::ErrorKind::NotConnected => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // This is an owner-only directory. If its owner replaced our name, leave it alone.
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.file_type().is_socket()
            && meta.dev() == self.device
            && meta.ino() == self.inode
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) async fn connect(path: &Path) -> io::Result<Stream> {
    let stream = Stream::connect(path).await?;
    if stream.peer_cred()?.uid() != geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "daemon socket belongs to another user",
        ));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_shared_directory_without_changing_its_mode() {
        let d = tempfile::tempdir().unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(super::super::Listener::bind(&d.path().join("s")).is_err());
        assert_eq!(fs::metadata(d.path()).unwrap().mode() & 0o777, 0o755);
    }

    #[test]
    fn refuses_a_replaceable_ancestor_before_creating_state() {
        let d = tempfile::tempdir().unwrap();
        let shared = d.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        let private = shared.join("private");
        assert_eq!(
            ensure_private_dir(&private).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!private.exists());
    }

    #[tokio::test]
    async fn closed_probe_does_not_prevent_the_next_client_from_connecting() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let listener = Listener::bind(&path).unwrap();
        drop(Stream::connect(&path).await.unwrap());
        let mut live = Stream::connect(&path).await.unwrap();
        live.write_all(b"a").await.unwrap();
        loop {
            let mut peer = listener.accept().await.unwrap();
            let mut byte = [0];
            if peer.read(&mut byte).await.unwrap() != 0 {
                assert_eq!(&byte, b"a");
                break;
            }
        }
    }

    #[tokio::test]
    async fn stale_socket_requires_explicit_removal() {
        let d = tempfile::tempdir().unwrap();
        let private = d.path().join("ipc");
        ensure_private_dir(&private).unwrap();
        let path = private.join("s");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let before = fs::symlink_metadata(&path).unwrap();
        assert!(super::super::Listener::bind(&path).is_err());
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), before.ino());
    }

    #[tokio::test]
    async fn drop_does_not_unlink_a_replacement() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("ipc/s");
        let listener = super::super::Listener::bind(&p).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
        fs::remove_file(&p).unwrap();
        fs::write(&p, b"replacement").unwrap();
        drop(listener);
        assert_eq!(fs::read(&p).unwrap(), b"replacement");
    }
}
