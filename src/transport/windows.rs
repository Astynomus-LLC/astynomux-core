//! WinSock pathname AF_UNIX, supported since Windows 10 1803. Tokio doesn't expose a
//! Windows UnixStream yet. Its stream adapter registers an already-open WinSock handle
//! with Mio/AFD; registration and byte I/O do not change the handle's address family.

use std::{
    fs, io,
    mem::MaybeUninit,
    os::windows::io::FromRawSocket,
    path::Path,
    pin::Pin,
    ptr,
    sync::LazyLock,
    task::{Context, Poll},
};

use socket2::{SockAddr, SockRef, Socket};
use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf},
    net::TcpStream as RegisteredSocket,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_UNIX, INVALID_SOCKET, SOCK_STREAM, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED, WSADATA,
    WSAGetLastError, WSASocketW, WSAStartup,
};

mod security;
pub(crate) use security::{
    check_private_dir, create_private_dir, ensure_private_dir, same_directory,
};

pub struct Stream(RegisteredSocket);

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

fn socket() -> io::Result<Socket> {
    // socket2::Socket::new initializes WinSock by binding a dummy UDP socket.
    // Initialize directly instead; keep the WinSock reference for the process lifetime.
    static STARTUP: LazyLock<i32> = LazyLock::new(|| {
        let mut data = MaybeUninit::<WSADATA>::uninit();
        // SAFETY: WSAStartup initializes the WSADATA output synchronously.
        unsafe { WSAStartup(0x0202, data.as_mut_ptr()) }
    });
    if *STARTUP != 0 {
        return Err(io::Error::from_raw_os_error(*STARTUP));
    }
    // SAFETY: No protocol-info pointer is needed for the built-in AF_UNIX provider.
    let raw = unsafe {
        WSASocketW(
            i32::from(AF_UNIX),
            SOCK_STREAM,
            0,
            ptr::null(),
            0,
            WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
        )
    };
    if raw == INVALID_SOCKET {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    // SAFETY: The successful call returned one exclusively owned stream socket.
    let socket = unsafe { Socket::from_raw_socket(raw as _) };
    socket.set_nonblocking(true)?;
    Ok(socket)
}

pub(crate) struct Listener {
    io: RegisteredSocket,
    // Fields drop in order: close the listener before removing its reparse point.
    _endpoint: security::Endpoint,
}

pub(super) fn socket_id(path: &Path) -> io::Result<super::SocketId> {
    security::file_id(&security::open_private_socket(path)?)
}

pub(super) fn unlink_socket(path: &Path, id: super::SocketId) -> io::Result<()> {
    let file = security::open_private_socket(path)?;
    if security::file_id(&file)? != id {
        return Err(super::conflict());
    }
    security::unlink_by_handle(&file)
}

impl Listener {
    pub(super) fn bind(path: &Path) -> io::Result<Self> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "socket path already exists",
                ));
            }
        }
        let socket = socket()?;
        socket.bind(&SockAddr::unix(path)?)?;
        let endpoint = security::Endpoint::capture(path)?;
        socket.listen(128)?;
        Ok(Self {
            io: RegisteredSocket::from_std(socket.into())?,
            _endpoint: endpoint,
        })
    }

    pub(super) fn socket_id(&self) -> io::Result<super::SocketId> {
        self._endpoint.socket_id()
    }

    pub(super) async fn accept(&self) -> io::Result<Stream> {
        // The peer address is AF_UNIX (often unnamed), not an IP SocketAddr. Accept
        // through SockRef rather than a TCP listener that would try to parse it as IP.
        let (socket, _) = self
            .io
            .async_io(Interest::READABLE, || SockRef::from(&self.io).accept())
            .await?;
        socket.set_nonblocking(true)?;
        RegisteredSocket::from_std(socket.into()).map(Stream)
    }
}

pub(super) async fn connect(path: &Path) -> io::Result<Stream> {
    let _file = security::open_private_socket(path)?;
    let socket = socket()?;
    let pending = match socket.connect(&SockAddr::unix(path)?) {
        Ok(()) => false,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
        Err(e) => return Err(e),
    };
    let io = RegisteredSocket::from_std(socket.into())?;
    if pending {
        io.writable().await?;
        if let Some(error) = io.take_error()? {
            return Err(error);
        }
    }
    Ok(Stream(io))
}
