use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::libc;
use nix::sys::signal::{Signal as UnixSignal, kill};
use nix::unistd::Pid;
use tokio::io::{Interest, unix::AsyncFd};
use tokio::signal::unix::{SignalKind, signal as listen};
use tokio::task::JoinHandle;

use super::*;

pub(super) struct Reader(JoinHandle<()>);

impl Reader {
    pub(super) async fn stop(mut self) -> Result<()> {
        self.0.abort();
        match (&mut self.0).await {
            Err(e) if e.is_cancelled() => Ok(()),
            result => result.context("join PTY I/O task"),
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) struct Notification {
    _task: Reader,
}

impl Notification {
    pub(super) fn new(events: std_mpsc::Sender<Control>) -> Result<Self> {
        // Register before fork: a child which exits immediately must not be
        // missed. SIGCHLD is process-wide and coalesced, so check our child.
        let mut signal = listen(SignalKind::child())?;
        let task = tokio::spawn(async move {
            while signal.recv().await.is_some() {
                if events.send(Control::ChildEvent(Ok(()))).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            _task: Reader(task),
        })
    }
}

pub(super) fn check_exit(child: &mut dyn Child) -> io::Result<Option<ExitStatus>> {
    loop {
        match child.try_wait() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

pub(super) fn signal(child: &dyn Child, master: &dyn MasterPty, signal: Signal) -> Result<()> {
    if signal == Signal::Interrupt {
        return interrupt(master);
    }
    // The owner thread is also the ONLY reaper. This pid cannot be recycled
    // between inspecting the child and kill(2), including when it's a zombie.
    let pid = Pid::from_raw(child.process_id().context("missing child PID")? as i32);
    Ok(kill(
        pid,
        if signal == Signal::Kill {
            UnixSignal::SIGKILL
        } else {
            UnixSignal::SIGTERM
        },
    )?)
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn interrupt(master: &dyn MasterPty) -> Result<()> {
    let fd = master.as_raw_fd().context("missing PTY descriptor")?;
    #[cfg(target_vendor = "apple")]
    const TIOCSIG: libc::c_ulong = 0x2000_745f; // Darwin sys/ttycom.h: _IO('t', 95).
    #[cfg(not(target_vendor = "apple"))]
    use libc::TIOCSIG;
    // Both XNU's tty_dev and Linux's pty_ioctl take the signal *by value*.
    // The driver selects and signals its foreground group atomically; a
    // tcgetpgrp/killpg pair could signal a recycled job id instead.
    if unsafe { libc::ioctl(fd, TIOCSIG, libc::SIGINT as libc::c_ulong) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn interrupt(_: &dyn MasterPty) -> Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "foreground PTY interrupt unavailable",
    )
    .into())
}

pub(super) fn start_io(
    master: &dyn MasterPty,
    output: Output,
    mut writes: mpsc::Receiver<Input>,
) -> Result<Reader> {
    let raw = master.as_raw_fd().context("missing PTY descriptor")?;
    // master owns raw for this borrow. Duplicate with CLOEXEC, then retain
    // only the owned File in the reactor (no portable-pty writer's drop-EOT).
    let fd = unsafe { BorrowedFd::borrow_raw(raw) }.try_clone_to_owned()?;
    let flags = OFlag::from_bits_retain(fcntl(fd.as_raw_fd(), FcntlArg::F_GETFL)?);
    fcntl(fd.as_raw_fd(), FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    // SAFETY: AsyncFd owns this File. Its descriptor is never replaced,
    // exposed to a caller, or closed before deregistration.
    let fd =
        unsafe { AsyncFd::register(File::from(fd)).context("register PTY descriptor with Tokio") }?;
    let task = tokio::spawn(async move {
        let result = {
            let read = async {
                let mut buf = [0; 8192];
                loop {
                    match fd
                        .async_io(Interest::READABLE, |mut f| f.read(&mut buf))
                        .await
                    {
                        Ok(0) => break Ok(()),
                        Ok(n) => output.feed(&buf[..n]),
                        // Linux PTY masters return EIO when the last slave closes.
                        Err(e) if e.raw_os_error() == Some(libc::EIO) => break Ok(()),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => break Err(e),
                    }
                }
            };
            let write = async {
                while let Some(msg) = writes.recv().await {
                    let mut bytes = msg.bytes.as_slice();
                    let result = loop {
                        if bytes.is_empty() {
                            break Ok(());
                        }
                        match fd
                            .async_io(Interest::WRITABLE, |mut f| f.write(bytes))
                            .await
                        {
                            Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
                            Ok(n) => bytes = &bytes[n..],
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => break Err(e),
                        }
                    };
                    msg.finish(result, &output.screen);
                }
            };
            tokio::pin!(read);
            // When the slave disappears even a partly accepted write may never
            // become writable again. Dropping the lane fails all outstanding acks.
            tokio::select! { result = &mut read => result, () = write => read.await }
        };
        output.finish(result);
    });
    Ok(Reader(task))
}
