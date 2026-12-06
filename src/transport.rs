//! Pathname AF_UNIX only. Ordinary bind never removes existing endpoints.

use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

pub use os::Stream;
pub(crate) use os::{create_private_dir, same_directory};

/// Create or verify a private local directory under the daemon's platform
/// ownership and permissions policy. Never relax an existing directory's ACL.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    os::ensure_private_dir(path)
}

pub struct Listener {
    inner: os::Listener,
    // Drop the public endpoint first, then its inode witness, then release the lock.
    _daemon: Option<(Witness, File)>,
}

type SocketId = (u64, u128);

struct Witness {
    path: PathBuf,
    id: SocketId,
}

fn witness_path(path: &Path, id: SocketId) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".astynomux-owner-{:x}-{:x}", id.0, id.1));
    name.into()
}

impl Drop for Witness {
    fn drop(&mut self) {
        let _ = os::unlink_socket(&self.path, self.id);
    }
}

fn conflict() -> io::Error {
    io::Error::new(
        io::ErrorKind::AddrInUse,
        "endpoint exists, is live or is not provably this daemon's stale socket",
    )
}

pub(crate) fn open_regular(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    require_regular(path, &file.metadata()?)?;
    Ok(file)
}

pub(crate) fn require_regular(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    let regular = metadata.is_file();
    #[cfg(windows)]
    let regular = {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        regular && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    };
    if !regular {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    Ok(())
}

pub(crate) fn lock_file(path: &Path) -> io::Result<File> {
    // Never truncate, write, rename or unlink a lock file. All contenders must
    // lock the same inode; the OS releases the lock on process death.
    let lease = open_regular(path, OpenOptions::new().read(true).write(true).create(true))?;
    lease.try_lock().map_err(io::Error::from)?;
    Ok(lease)
}

fn parent(path: &Path) -> io::Result<&Path> {
    if path.as_os_str().as_encoded_bytes().contains(&0) || path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a filesystem socket name",
        ));
    }
    Ok(path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new(".")))
}

impl Listener {
    pub fn bind(path: &Path) -> io::Result<Self> {
        ensure_private_dir(parent(path)?)?;
        os::Listener::bind(path).map(|inner| Self {
            inner,
            _daemon: None,
        })
    }

    pub(crate) async fn bind_daemon(path: &Path) -> io::Result<Self> {
        ensure_private_dir(parent(path)?)?;
        let mut lock = path.as_os_str().to_owned();
        lock.push(".astynomux-lock");
        let lease = lock_file(Path::new(&lock))?;
        match os::socket_id(path) {
            Ok(id) => {
                // A second hard link pins the inode/file ID across crashes and
                // rules out reuse. No PID, timestamp or mere ECONNREFUSED is proof.
                let proof = witness_path(path, id);
                if os::socket_id(&proof).ok() != Some(id) {
                    return Err(conflict());
                }
                match tokio::time::timeout(Duration::from_secs(1), os::connect(path)).await {
                    Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {}
                    _ => return Err(conflict()),
                }
                os::unlink_socket(path, id)?;
                os::unlink_socket(&proof, id)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let inner = os::Listener::bind(path)?;
        let id = inner.socket_id()?;
        let proof = witness_path(path, id);
        fs::hard_link(path, &proof)?;
        if os::socket_id(&proof)? != id {
            return Err(conflict());
        }
        Ok(Self {
            inner,
            _daemon: Some((Witness { path: proof, id }, lease)),
        })
    }

    pub async fn accept(&self) -> io::Result<Stream> {
        self.inner.accept().await
    }
}

/// Serialize clients starting the same socket, without taking the daemon's
/// bind lock. Never unlink this sibling: all launchers must lock the same file.
pub fn try_launch_lease(socket: &Path) -> io::Result<File> {
    ensure_private_dir(parent(socket)?)?;
    let mut name = socket.as_os_str().to_owned();
    name.push(".astynomux-launch-lock");
    lock_file(Path::new(&name))
}

/// The daemon takes its data-directory lease before restoring sessions and
/// binding the socket. Probe an existing lease only; don't create a store.
pub fn daemon_store_in_use(data_dir: &Path) -> io::Result<bool> {
    let probe = || {
        os::check_private_dir(data_dir)?;
        let lease = open_regular(&data_dir.join("state.lock"), OpenOptions::new().read(true))?;
        lease.try_lock_shared().map_err(io::Error::from)
    };
    match probe() {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(e) => Err(e),
    }
}

/// After an absent/refused connection, reject foreign or non-socket entries.
/// A daemon can reclaim only its own witnessed endpoint; the client never does.
pub fn check_launch_endpoint(socket: &Path) -> io::Result<()> {
    match os::socket_id(socket) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(id) if os::socket_id(&witness_path(socket, id)).ok() == Some(id) => Ok(()),
        Ok(_) => Err(conflict()),
        Err(e) => Err(e),
    }
}

pub async fn connect(path: &Path) -> io::Result<Stream> {
    os::check_private_dir(parent(path)?)?;
    os::connect(path).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn conflicting_bind_preserves_live_listener_and_clean_drop_allows_rebind() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("ipc/s");
        let listener = Listener::bind(&p).unwrap();
        assert!(Listener::bind(&p).is_err());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for byte in [b'x', b'y'] {
                let (client, server) = tokio::join!(connect(&p), listener.accept());
                let (mut client, mut server) = (client.unwrap(), server.unwrap());
                client.write_all(&[byte]).await.unwrap();
                assert_eq!(server.read_u8().await.unwrap(), byte);
            }
        })
        .await
        .expect("two successive AF_UNIX connections");
        drop(listener);
        drop(Listener::bind(&p).unwrap());
        assert!(!p.exists());
    }

    #[tokio::test]
    async fn unrelated_file_at_socket_name_is_never_removed() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("ipc");
        ensure_private_dir(&dir).unwrap();
        let p = dir.join("s");
        fs::write(&p, b"keep").unwrap();
        assert!(Listener::bind(&p).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"keep");
    }
}

#[cfg(test)]
mod daemon_tests {
    use super::*;

    #[tokio::test]
    async fn only_the_proven_dead_daemon_can_be_replaced() {
        const CHILD: &str = "ASTYNOMUX_TEST_LEAVE_SOCKET";
        if let Some(path) = std::env::var_os(CHILD) {
            let _listener = Listener::bind_daemon(Path::new(&path)).await.unwrap();
            std::process::exit(71);
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ipc/sock");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "transport::daemon_tests::only_the_proven_dead_daemon_can_be_replaced",
            ])
            .env(CHILD, &path)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(71));
        let reaper = Listener::bind_daemon(&path).await.unwrap();
        assert!(Listener::bind_daemon(&path).await.is_err());
        let (c, s) = tokio::join!(connect(&path), reaper.accept());
        drop((c.unwrap(), s.unwrap()));
        drop(reaper);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn valid_witness_without_lock_is_not_permission_to_unlink_a_live_socket() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ipc/sock");
        let live = Listener::bind(&path).unwrap();
        let id = live.inner.socket_id().unwrap();
        let proof = witness_path(&path, id);
        fs::hard_link(&path, &proof).unwrap();
        assert!(Listener::bind_daemon(&path).await.is_err());
        assert_eq!(os::socket_id(&path).unwrap(), id);
        assert_eq!(os::socket_id(&proof).unwrap(), id);
        drop(live);
        os::unlink_socket(&proof, id).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unrelated_stale_socket_and_replaced_endpoint_are_not_reaped() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ipc/sock");
        let daemon = Listener::bind_daemon(&path).await.unwrap();
        fs::remove_file(&path).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let replacement = os::socket_id(&path).unwrap();
        drop(daemon);
        assert!(Listener::bind_daemon(&path).await.is_err());
        assert_eq!(os::socket_id(&path).unwrap(), replacement);
        fs::remove_file(&path).unwrap();
        fs::write(&path, "not a socket").unwrap();
        assert!(Listener::bind_daemon(&path).await.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"not a socket");
    }
}
