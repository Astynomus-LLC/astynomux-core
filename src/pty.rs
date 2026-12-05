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
use std::sync::{Arc, Mutex, MutexGuard, Weak, mpsc as std_mpsc};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};

use crate::protocol::{GRAPHIC_CELL_HEIGHT, GRAPHIC_CELL_WIDTH};
use crate::{Size, Terminal};
use crate::{surface::TreeInput, tsp};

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
        // winsize's pixel fields are u16. Report unknown rather than wrapping
        // a very large virtual canvas; CSI 14t has no such field-width limit.
        pixel_width: (u32::from(size.cols()) * GRAPHIC_CELL_WIDTH)
            .try_into()
            .unwrap_or(0),
        pixel_height: (u32::from(size.rows()) * GRAPHIC_CELL_HEIGHT)
            .try_into()
            .unwrap_or(0),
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
    shell_input: Option<ShellInput>,
}

enum Control {
    Resize(Size, Ack),
    Signal(Signal, Ack),
    ChildEvent(io::Result<()>),
    FailedReply,
    Close,
}

struct ScreenState {
    terminal: Terminal,
    revision: u64,
    tree: tsp::Lane,
}

pub(crate) struct Screen {
    state: Mutex<ScreenState>,
    revision: watch::Sender<u64>,
}

impl Screen {
    pub(crate) fn new(terminal: Terminal, tsp: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ScreenState {
                terminal,
                revision: 0,
                tree: tsp::Lane::new(tsp),
            }),
            revision: watch::channel(0).0,
        })
    }

    pub(crate) fn inspect<R>(&self, read: impl FnOnce(u64, &Terminal) -> R) -> R {
        let state = self.lock();
        read(state.revision, &state.terminal)
    }

    pub(crate) fn tree_cut(&self) -> tsp::Cut {
        self.lock().tree.cut()
    }

    pub(crate) fn presentation(&self) -> (bool, Option<String>) {
        let state = self.lock();
        (!state.tree.rows(), state.tree.model().map(str::to_owned))
    }

    pub(crate) fn activity_cut(&self) -> Option<tsp::ActivityCut> {
        self.lock().tree.activity_cut()
    }

    pub(crate) fn tree_input<R>(
        &self,
        id: u64,
        node: u64,
        input: &TreeInput,
        enqueue: impl FnOnce(Vec<u8>) -> R,
    ) -> Result<R> {
        let state = self.lock();
        // Validate and enqueue against one surface; don't await queue space
        // and then deliver an old node address to a different foreground app.
        Ok(enqueue(state.tree.input(id, node, input)?))
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    pub(crate) fn view(self: &Arc<Self>) -> PaneView {
        PaneView {
            screen: Arc::downgrade(self),
            revisions: self.subscribe(),
        }
    }

    pub(crate) fn take_graphics(&self) -> Vec<Vec<u8>> {
        self.lock().terminal.take_graphics()
    }

    pub(crate) fn take_graphics_dropped(&self) -> u64 {
        self.lock().terminal.take_graphics_dropped()
    }

    pub(crate) fn scroll(&self, change: impl FnOnce(&mut Terminal)) {
        let mut state = self.lock();
        let old = state.terminal.scroll_offset();
        change(&mut state.terminal);
        if state.terminal.scroll_offset() != old {
            self.publish(state);
        }
    }

    pub(crate) fn resize(
        &self,
        size: Size,
        resize_pty: impl FnOnce(&tsp::Lane) -> Result<()>,
    ) -> Result<()> {
        let mut state = self.lock();
        if state.terminal.size() != size {
            resize_pty(&state.tree)?;
            state.terminal.resize(size);
            self.publish(state);
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, ScreenState> {
        // Public inspection only lends &Terminal. A panicking observer
        // must not poison the grid and disable process cleanup.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self, mut state: MutexGuard<'_, ScreenState>) {
        state.revision += 1;
        let revision = state.revision;
        drop(state);
        // Never nest the watch write lock inside the grid lock: a subscriber
        // might be inspecting the screen while holding a watch reference.
        self.revision.send_if_modified(|last| {
            if *last >= revision {
                return false;
            }
            *last = revision;
            true
        });
    }
}

/// Only an integrated shell can assert a primary prompt with no jobs. The
/// generation token is kept by the shell, not exported to its commands.
struct ShellPrompt {
    marker: Box<[u8]>,
    matched: usize,
    pending_input: usize,
    idle: bool,
    last_prompt_at_ms: Option<u64>,
}

impl ShellPrompt {
    fn new(token: &str) -> Self {
        Self {
            marker: format!("\x1b]777;astynomux;{token}\x07")
                .into_bytes()
                .into_boxed_slice(),
            matched: 0,
            pending_input: 0,
            idle: false,
            last_prompt_at_ms: None,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        if self.pending_input != 0 {
            return;
        }
        for &byte in bytes {
            if byte == self.marker[self.matched] {
                self.matched += 1;
                if self.matched == self.marker.len() {
                    self.idle = true;
                    self.last_prompt_at_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .ok()
                        .and_then(|now| now.as_millis().try_into().ok());
                    self.matched = 0;
                }
            } else {
                self.matched = usize::from(byte == self.marker[0]);
            }
        }
    }
}

struct ShellInput(Arc<PtyScreen>);

impl Drop for ShellInput {
    fn drop(&mut self) {
        self.0
            .shell_prompt
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .pending_input -= 1;
    }
}

// The live I/O error lane is separate from the grid: an offline screen
// has no channels to workers, process owner, or invented completion.
struct PtyScreen {
    grid: Arc<Screen>,
    control: std_mpsc::Sender<Control>,
    reply_failed: AtomicBool,
    shell_prompt: Option<Mutex<ShellPrompt>>,
}

impl PtyScreen {
    fn shell_input(self: &Arc<Self>) -> Option<ShellInput> {
        let mut prompt = self.shell_prompt.as_ref()?.lock().unwrap();
        prompt.pending_input += 1;
        prompt.matched = 0;
        prompt.idle = false;
        Some(ShellInput(self.clone()))
    }

    fn failed_reply(&self) {
        if !self.reply_failed.swap(true, Ordering::Relaxed) {
            let _ = self.control.send(Control::FailedReply);
        }
    }

    fn feed(&self, bytes: &[u8], input: &mpsc::Sender<Input>) {
        if let Some(prompt) = &self.shell_prompt {
            prompt.lock().unwrap().feed(bytes);
        }
        let mut state = self.grid.lock();
        let ScreenState { terminal, tree, .. } = &mut *state;
        let vt = tree.feed(bytes, terminal);
        let replies = terminal.take_replies();
        let lost = terminal.take_replies_dropped() != 0;
        // Never backpressure the reader on input: the child may be blocked on
        // writing stdout. A full reply lane is an explicit session I/O error.
        let queued = replies.is_empty()
            || input
                .try_send(Input {
                    bytes: replies,
                    ack: None,
                    shell_input: None,
                })
                .is_ok();
        if vt {
            self.grid.publish(state);
        } else {
            drop(state);
        }
        if !queued || lost {
            self.failed_reply();
        }
    }
}

/// A non-owning grid subscription. It keeps neither the PTY nor its revision
/// publisher alive. The revision and the inspected cells are one atomic cut.
pub struct PaneView {
    screen: Weak<Screen>,
    revisions: watch::Receiver<u64>,
}

impl PaneView {
    pub fn inspect<R>(&self, read: impl FnOnce(u64, &Terminal) -> R) -> Option<R> {
        let screen = self.screen.upgrade()?;
        Some(screen.inspect(read))
    }

    pub(crate) fn inspect_rows<R>(
        &self,
        read: impl FnOnce(&Terminal) -> R,
    ) -> Option<(u64, Option<R>)> {
        let screen = self.screen.upgrade()?;
        let state = screen.lock();
        Some((
            state.revision,
            state.tree.rows().then(|| read(&state.terminal)),
        ))
    }

    pub(crate) fn activity_cut(&self) -> Option<tsp::ActivityCut> {
        self.screen.upgrade()?.activity_cut()
    }

    /// A slow reader skips obsolete redraws; no queue grows behind it.
    /// False means the pane has been released, not merely that its child exited.
    pub async fn changed_after(&mut self, revision: u64) -> bool {
        self.revisions.wait_for(|&n| n > revision).await.is_ok()
    }
}

struct Output {
    screen: Arc<PtyScreen>,
    input: mpsc::Sender<Input>,
    drained: watch::Sender<Completion<()>>,
}

impl Output {
    fn feed(&self, bytes: &[u8]) {
        self.screen.feed(bytes, &self.input);
    }

    fn finish(self, result: io::Result<()>) {
        self.screen.grid.lock().tree.stop();
        if result.is_err() {
            let _ = self.screen.control.send(Control::Close);
        }
        self.drained
            .send_replace(Some(result.map_err(|e| format!("read PTY output: {e}"))));
    }
}

impl Input {
    fn finish(self, result: io::Result<()>, screen: &PtyScreen) {
        drop(self.shell_input);
        if let Some(ack) = self.ack {
            let _ = ack.send(result.context("write PTY input"));
        } else if result.is_err() {
            screen.failed_reply();
        }
    }
}

type Process = Box<dyn Child + Send + Sync>;

// Only the process owner may signal/reap. A session can also resize the
// window, without an await between resizing its panes and publishing layout.
// The I/O workers own Screen, not Window: they never keep the master alive.
struct Window {
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    child_pid: Option<u32>,
    screen: Arc<PtyScreen>,
    input: mpsc::WeakSender<Input>,
}

impl Window {
    fn is_idle_shell(&self) -> bool {
        let (Some(prompt), Some(pid)) = (&self.screen.shell_prompt, self.child_pid) else {
            return false;
        };
        let prompt = prompt.lock().unwrap();
        prompt.idle
            && self
                .master
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|master| platform::shell_controls_terminal(&**master, pid))
    }

    fn resize(&self, size: Size) -> Result<()> {
        self.screen.grid.resize(size, |tree| {
            if let Some(master) = self.master.lock().unwrap().as_ref() {
                master.resize(winsize(size))?;
                if let Some(bytes) = tree.resize(size.cols()) {
                    let queued = self.input.upgrade().is_some_and(|tx| {
                        tx.try_send(Input {
                            bytes,
                            ack: None,
                            shell_input: None,
                        })
                        .is_ok()
                    });
                    if !queued {
                        self.screen.failed_reply();
                    }
                }
            }
            Ok(())
        })
    }

    fn signal(&self, child: &dyn Child, signal: Signal) -> Result<()> {
        let master = self.master.lock().unwrap();
        platform::signal(
            child,
            &**master.as_ref().expect("owner holds master"),
            signal,
        )
    }
}

struct CloseOnDrop(std_mpsc::Sender<Control>);

/// Dropping the session requests forced termination and reap of its primary
/// child, then releases its terminal. This is not process-tree containment:
/// on Unix, descendants which ignore hangup can outlive the terminal.
pub struct Pty {
    window: Arc<Window>,
    control: CloseOnDrop,
    input: mpsc::WeakSender<Input>,
    exited: watch::Receiver<Completion<ExitStatus>>,
    drained: watch::Receiver<Completion<()>>,
    reader: platform::Reader,
}

impl Pty {
    pub async fn spawn(command: CommandBuilder, size: Size) -> Result<Self> {
        Self::spawn_pane(command, size, 0, false).await
    }

    pub(crate) async fn spawn_pane(
        command: CommandBuilder,
        size: Size,
        history_limit: usize,
        tsp: bool,
    ) -> Result<Self> {
        let (ready, received) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("pty-owner".into())
            .spawn(move || {
                let _runtime = runtime.enter();
                match Self::open(command, size, history_limit, tsp) {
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

    fn open(
        mut command: CommandBuilder,
        size: Size,
        history_limit: usize,
        tsp: bool,
    ) -> Result<(Self, Owner)> {
        crate::intercept::before_spawn(&mut command)?;
        let shell_prompt = if cfg!(unix) {
            command
                .get_env(crate::intercept::TOKEN_ENV)
                .and_then(|token| token.to_str())
                .map(ShellPrompt::new)
                .map(Mutex::new)
        } else {
            None
        };
        let pair = native_pty_system()
            .openpty(winsize(size))
            .context("open PTY")?;
        let (control, requests) = std_mpsc::channel();
        let (input, writes) = mpsc::channel(32);
        let (exit, exited) = watch::channel(None);
        let (drain, drained) = watch::channel(None);
        let screen = Arc::new(PtyScreen {
            grid: Screen::new(Terminal::with_history_limit(size, history_limit), tsp),
            control: control.clone(),
            reply_failed: AtomicBool::new(false),
            shell_prompt,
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
        let window = Arc::new(Window {
            master: Mutex::new(Some(pair.master)),
            child_pid: child.process_id(),
            input: input.downgrade(),
            screen,
        });
        let owner = Owner {
            window: window.clone(),
            child,
            exit,
            requests,
            _notification: notification,
        };
        Ok((
            Self {
                window,
                control: CloseOnDrop(control),
                input: input.downgrade(),
                exited,
                drained,
                reader,
            },
            owner,
        ))
    }

    /// Keep this synchronous inspection short; output and resize share its lock.
    pub fn with_terminal<R>(&self, f: impl FnOnce(&Terminal) -> R) -> R {
        self.screen().inspect(|_, t| f(t))
    }

    /// Subscribe before inspecting the grid, then wait for `changed` and
    /// inspect again. Revisions coalesce; they are not per-byte events.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.screen().subscribe()
    }

    pub(crate) fn screen(&self) -> &Arc<Screen> {
        &self.window.screen.grid
    }

    pub(crate) fn exit_notice(&self) -> impl Future<Output = Result<ExitStatus>> + Send + use<> {
        let exited = self.exited.clone();
        async move { completed(&exited).await }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.exited.borrow().is_none()
    }

    pub(crate) fn has_live_terminal(&self) -> bool {
        // Each lane closes only after its own handle has been released.
        self.exited.has_changed().is_ok() || self.drained.has_changed().is_ok()
    }

    pub(crate) fn is_idle_shell(&self) -> bool {
        self.is_running() && self.window.is_idle_shell()
    }

    pub(crate) fn last_shell_prompt_at_ms(&self) -> Option<u64> {
        self.window
            .screen
            .shell_prompt
            .as_ref()?
            .lock()
            .unwrap()
            .last_prompt_at_ms
    }

    pub fn take_graphics(&self) -> Vec<Vec<u8>> {
        self.screen().take_graphics()
    }

    pub fn take_graphics_dropped(&self) -> u64 {
        self.screen().take_graphics_dropped()
    }

    /// Serialize complete writes with terminal-generated replies. Once queued,
    /// a write is not withdrawn by cancellation of the awaiting caller.
    pub async fn write(&self, bytes: &[u8]) -> Result<()> {
        self.write_input(bytes).await
    }

    /// Semantic gestures are never retried as keys, including on backpressure.
    pub(crate) fn try_write_input(
        &self,
        bytes: Vec<u8>,
    ) -> Result<impl Future<Output = Result<()>> + use<>> {
        ensure!(self.is_running(), "PTY child has exited");
        let (ack, result) = oneshot::channel();
        self.input
            .upgrade()
            .context("PTY input closed")?
            .try_send(Input {
                bytes,
                ack: Some(ack),
                shell_input: self.window.screen.shell_input(),
            })
            .map_err(|_| anyhow!("PTY input full or closed"))?;
        Ok(async move { result.await.context("PTY input closed during write")? })
    }

    pub(crate) fn write_input<B: Into<Vec<u8>>>(
        &self,
        bytes: B,
    ) -> impl Future<Output = Result<()>> + use<B> {
        let input = self
            .is_running()
            .then(|| (self.input.clone(), self.window.screen.shell_input()));
        async move {
            let (input, shell_input) = input.context("PTY child has exited")?;
            let sender = input.upgrade().context("PTY input closed")?;
            let slot = sender
                .reserve_owned()
                .await
                .map_err(|_| anyhow!("PTY input closed"))?;
            let (ack, result) = oneshot::channel();
            slot.send(Input {
                bytes: bytes.into(),
                ack: Some(ack),
                shell_input,
            });
            result.await.context("PTY input closed during write")?
        }
    }

    async fn request(&self, f: impl FnOnce(Ack) -> Control) -> Result<()> {
        let (ack, result) = oneshot::channel();
        self.control
            .0
            .send(f(ack))
            .map_err(|_| anyhow!("PTY child has exited"))?;
        result.await.context("PTY owner stopped")?
    }

    pub async fn resize(&self, size: Size) -> Result<()> {
        self.request(|ack| Control::Resize(size, ack)).await
    }

    pub(crate) fn resize_pane(&self, size: Size) -> Result<()> {
        self.window.resize(size)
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
            !self.window.screen.reply_failed.load(Ordering::Relaxed),
            "could not deliver terminal-generated PTY reply"
        );
        Ok(status)
    }

    /// Request close now, even if the returned completion is not polled.
    /// Unlike wait(), closing does not depend on a descendant reaching EOF.
    pub(crate) fn close(self) -> impl Future<Output = Result<()>> {
        let Self {
            control,
            mut exited,
            reader,
            ..
        } = self;
        drop(control);
        async move {
            let owner = async {
                // The owner's sender is dropped *after* the master. A child
                // exit notification alone is too early for a release barrier.
                while exited.changed().await.is_ok() {}
                exited
                    .borrow()
                    .clone()
                    .context("PTY owner stopped before reap")?
                    .map(drop)
                    .map_err(anyhow::Error::msg)
            };
            let reaped = owner.await;
            reaped.and(reader.stop().await)
        }
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(Control::Close);
    }
}

struct Owner {
    window: Arc<Window>,
    child: Process,
    exit: watch::Sender<Completion<ExitStatus>>,
    requests: std_mpsc::Receiver<Control>,
    _notification: platform::Notification,
}

impl Owner {
    fn run(mut self) {
        let status: Result<ExitStatus> = loop {
            match self.requests.recv() {
                Ok(Control::Resize(size, ack)) => {
                    let _ = ack.send(self.window.resize(size));
                }
                Ok(Control::Signal(signal, ack)) => {
                    let _ = ack.send(self.window.signal(&*self.child, signal));
                }
                Ok(Control::ChildEvent(Ok(()))) => match platform::check_exit(&mut *self.child) {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => continue,
                    Err(e) => break Err(e.into()),
                },
                Ok(Control::ChildEvent(Err(e))) => {
                    let _ = self.window.signal(&*self.child, Signal::Kill);
                    let _ = self.child.wait();
                    break Err(e.into());
                }
                Ok(Control::Close | Control::FailedReply) | Err(_) => {
                    let _ = self.window.signal(&*self.child, Signal::Kill);
                    break self.child.wait().context("reap PTY child");
                }
            }
        };
        let master = self.window.master.lock().unwrap().take();
        self.window.screen.grid.lock().tree.stop();
        self.exit
            .send_replace(Some(status.map_err(|e| format!("{e:#}"))));
        drop(self.requests);
        // Especially on ConPTY: close HPCON here, not after output EOF. Its
        // close may wait for the reader to drain, so never hold the grid lock.
        drop(master);
    }
}
