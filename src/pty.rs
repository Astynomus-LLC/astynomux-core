//! A session has one process owner. Only that thread can signal or reap the
//! primary child. Input and output have independent drives; neither waiting
//! for exit nor a stalled input consumer can stop the output drain.

#[cfg(unix)]
#[path = "pty/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "pty/windows.rs"]
mod platform;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::thread;

use anyhow::{Context, Result, anyhow, ensure};
use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};

use crate::{Size, Terminal};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Signal {
    /// Unix foreground SIGINT; ConPTY keyboard Ctrl-C (literal ETX in raw input).
    Interrupt,
    /// SIGTERM to the primary process. Windows has no equivalent.
    Terminate,
    /// Force termination of the primary process (SIGKILL / TerminateProcess).
    Kill,
}

fn winsize(size: Size) -> PtySize {
    PtySize {
        rows: size.rows(),
        cols: size.cols(),
        pixel_width: 0,
        pixel_height: 0,
    }
}

type Completion<T> = Option<Result<T, String>>;

async fn completed<T: Clone>(rx: &watch::Receiver<Completion<T>>) -> Result<T> {
    let mut rx = rx.clone();
    let result = rx
        .wait_for(Option::is_some)
        .await
        .context("PTY worker stopped")?;
    result.as_ref().unwrap().clone().map_err(anyhow::Error::msg)
}

type Ack = oneshot::Sender<Result<()>>;

struct Input {
    bytes: Vec<u8>,
    ack: Option<Ack>,
}

enum Control {
    Resize(Size, Ack),
    Signal(Signal, Ack),
    ChildEvent(io::Result<()>),
    FailedReply,
    Close,
}

struct Screen {
    terminal: Mutex<Terminal>,
    revision: watch::Sender<u64>,
    control: std_mpsc::Sender<Control>,
    reply_failed: AtomicBool,
}

impl Screen {
    fn lock(&self) -> std::sync::MutexGuard<'_, Terminal> {
        // Public inspection only lends &Terminal. A panicking observer
        // must not poison the grid and disable process cleanup.
        self.terminal.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn failed_reply(&self) {
        if !self.reply_failed.swap(true, Ordering::Relaxed) {
            let _ = self.control.send(Control::FailedReply);
        }
    }

    fn changed(&self) {
        self.revision.send_modify(|v| *v = v.wrapping_add(1));
    }

    fn feed(&self, bytes: &[u8], input: &mpsc::Sender<Input>) {
        let mut term = self.lock();
        term.feed(bytes);
        let replies = term.take_replies();
        let lost = term.take_replies_dropped() != 0;
        drop(term);
        self.changed();
        // Never backpressure the reader on input: the child may be blocked on
        // writing stdout. A full reply lane is an explicit session I/O error.
        let queued = replies.is_empty()
            || input
                .try_send(Input {
                    bytes: replies,
                    ack: None,
                })
                .is_ok();
        if !queued || lost {
            self.failed_reply();
        }
    }
}

struct Output {
    screen: Arc<Screen>,
    input: mpsc::Sender<Input>,
    drained: watch::Sender<Completion<()>>,
}

impl Output {
    fn feed(&self, bytes: &[u8]) {
        self.screen.feed(bytes, &self.input);
    }

    fn finish(self, result: io::Result<()>) {
        if result.is_err() {
            let _ = self.screen.control.send(Control::Close);
        }
        self.drained
            .send_replace(Some(result.map_err(|e| format!("read PTY output: {e}"))));
    }
}

impl Input {
    fn finish(self, result: io::Result<()>, screen: &Screen) {
        if let Some(ack) = self.ack {
            let _ = ack.send(result.context("write PTY input"));
        } else if result.is_err() {
            screen.failed_reply();
        }
    }
}

type Process = Box<dyn Child + Send + Sync>;

/// Dropping the session requests forced termination and reap of its primary
/// child, then releases its terminal. This is not process-tree containment:
/// on Unix, descendants which ignore hangup can outlive the terminal.
pub struct Pty {
    screen: Arc<Screen>,
    control: std_mpsc::Sender<Control>,
    input: mpsc::WeakSender<Input>,
    exited: watch::Receiver<Completion<ExitStatus>>,
    drained: watch::Receiver<Completion<()>>,
    _reader: platform::Reader,
}

impl Pty {
    pub async fn spawn(command: CommandBuilder, size: Size) -> Result<Self> {
        let (ready, received) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("pty-owner".into())
            .spawn(move || {
                let _runtime = runtime.enter();
                match Self::open(command, size) {
                    Err(e) => {
                        let _ = ready.send(Err(e));
                    }
                    Ok((pty, owner)) => {
                        // Cancellation during spawn drops the undelivered Pty, so
                        // the owner still receives Close and reaps its child.
                        let _ = ready.send(Ok(pty));
                        owner.run();
                    }
                }
            })
            .context("start PTY owner")?;
        received.await.context("PTY owner stopped during spawn")?
    }

    fn open(command: CommandBuilder, size: Size) -> Result<(Self, Owner)> {
        let pair = native_pty_system()
            .openpty(winsize(size))
            .context("open PTY")?;
        let (control, requests) = std_mpsc::channel();
        let (input, writes) = mpsc::channel(32);
        let (exit, exited) = watch::channel(None);
        let (drain, drained) = watch::channel(None);
        let screen = Arc::new(Screen {
            terminal: Mutex::new(Terminal::new(size)),
            revision: watch::channel(0).0,
            control: control.clone(),
            reply_failed: AtomicBool::new(false),
        });
        let output = Output {
            screen: screen.clone(),
            input: input.clone(),
            drained: drain,
        };
        #[cfg(unix)]
        let notification = platform::Notification::new(control.clone())?;
        let reader = platform::start_io(&*pair.master, output, writes)?;
        let child = pair
            .slave
            .spawn_command(command)
            .context("spawn PTY child")?;
        drop(pair.slave);
        #[cfg(windows)]
        let notification = match platform::Notification::new(control.clone(), &*child) {
            Ok(notification) => notification,
            Err(e) => {
                let _ = platform::signal(&*child, &*pair.master, Signal::Kill);
                let mut child = child;
                let _ = child.wait();
                return Err(e);
            }
        };
        let owner = Owner {
            master: pair.master,
            child,
            exit,
            requests,
            _notification: notification,
            screen: screen.clone(),
        };
        Ok((
            Self {
                screen,
                control,
                input: input.downgrade(),
                exited,
                drained,
                _reader: reader,
            },
            owner,
        ))
    }

    /// Keep this synchronous inspection short; output and resize share its lock.
    pub fn with_terminal<R>(&self, f: impl FnOnce(&Terminal) -> R) -> R {
        f(&self.screen.lock())
    }

    /// Subscribe before inspecting the grid, then wait for `changed` and
    /// inspect again. Revisions coalesce; they are not per-byte events.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.screen.revision.subscribe()
    }

    pub fn take_graphics(&self) -> Vec<Vec<u8>> {
        self.screen.lock().take_graphics()
    }

    pub fn take_graphics_dropped(&self) -> u64 {
        self.screen.lock().take_graphics_dropped()
    }

    /// Serialize complete writes with terminal-generated replies. Once queued,
    /// a write is not withdrawn by cancellation of the awaiting caller.
    pub async fn write(&self, bytes: &[u8]) -> Result<()> {
        ensure!(self.exited.borrow().is_none(), "PTY child has exited");
        let sender = self.input.upgrade().context("PTY input closed")?;
        let slot = sender
            .reserve_owned()
            .await
            .map_err(|_| anyhow!("PTY input closed"))?;
        let (ack, result) = oneshot::channel();
        slot.send(Input {
            bytes: bytes.to_owned(),
            ack: Some(ack),
        });
        result.await.context("PTY input closed during write")?
    }

    async fn request(&self, f: impl FnOnce(Ack) -> Control) -> Result<()> {
        let (ack, result) = oneshot::channel();
        self.control
            .send(f(ack))
            .map_err(|_| anyhow!("PTY child has exited"))?;
        result.await.context("PTY owner stopped")?
    }

    pub async fn resize(&self, size: Size) -> Result<()> {
        self.request(|ack| Control::Resize(size, ack)).await
    }

    pub async fn signal(&self, signal: Signal) -> Result<()> {
        #[cfg(windows)]
        if signal == Signal::Interrupt {
            return self.write(b"\x03").await;
        }
        self.request(|ack| Control::Signal(signal, ack)).await
    }

    /// Primary process status, independent of output EOF. Descendants can
    /// keep a Unix slave open after the primary process has been reaped.
    pub async fn exited(&self) -> Result<ExitStatus> {
        completed(&self.exited).await
    }

    /// Primary status after all output through EOF has been fed to the grid.
    pub async fn wait(&self) -> Result<ExitStatus> {
        let (status, drained) = tokio::join!(self.exited(), completed(&self.drained));
        let status = status?;
        drained?;
        ensure!(
            !self.screen.reply_failed.load(Ordering::Relaxed),
            "could not deliver terminal-generated PTY reply"
        );
        Ok(status)
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Close);
    }
}

struct Owner {
    master: Box<dyn MasterPty + Send>,
    child: Process,
    exit: watch::Sender<Completion<ExitStatus>>,
    requests: std_mpsc::Receiver<Control>,
    _notification: platform::Notification,
    screen: Arc<Screen>,
}

impl Owner {
    fn run(mut self) {
        let status: Result<ExitStatus> = loop {
            match self.requests.recv() {
                Ok(Control::Resize(size, ack)) => {
                    let result = {
                        let mut term = self.screen.lock();
                        self.master
                            .resize(winsize(size))
                            .map(|()| term.resize(size))
                    };
                    if result.is_ok() {
                        self.screen.changed();
                    }
                    let _ = ack.send(result);
                }
                Ok(Control::Signal(signal, ack)) => {
                    let _ = ack.send(platform::signal(&*self.child, &*self.master, signal));
                }
                Ok(Control::ChildEvent(Ok(()))) => match platform::check_exit(&mut *self.child) {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => continue,
                    Err(e) => break Err(e.into()),
                },
                Ok(Control::ChildEvent(Err(e))) => {
                    let _ = platform::signal(&*self.child, &*self.master, Signal::Kill);
                    let _ = self.child.wait();
                    break Err(e.into());
                }
                Ok(Control::Close | Control::FailedReply) | Err(_) => {
                    let _ = platform::signal(&*self.child, &*self.master, Signal::Kill);
                    break self.child.wait().context("reap PTY child");
                }
            }
        };
        self.exit
            .send_replace(Some(status.map_err(|e| format!("{e:#}"))));
        drop(self.requests);
        // Especially on ConPTY: close HPCON here, not after output EOF. Its
        // close may wait for the reader to drain, so never hold the grid lock.
        drop(self.master);
    }
}
