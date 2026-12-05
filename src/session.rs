//! The registry owns processes; an observer only borrows a pane or subscribes
//! to its screen revisions. Dropping the last observer has no lifecycle effect.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::layout::neighbor;
use crate::pty::Screen;
use crate::{
    Axis, CommandBuilder, Direction, ExitStatus, Layout, MAX_SCROLLBACK_LINES, PaneView, Pty, Rect,
    SCROLLBACK_LIMIT, Signal, Size, Terminal,
};

/// Registry key, never recycled within this process.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SessionId(pub u64);

/// Plain layout key. Registry-issued IDs are unique across sessions; a
/// numeric ID alone is not proof that the session still owns that pane.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PaneId(pub u64);

static NEXT: AtomicU64 = AtomicU64::new(1);

// Issued IDs remain unique across registries in one process. The local
// floor also protects a registry being assembled from a persisted image,
// without advancing the global allocator on an incomplete/corrupt restore.
fn next_id(floor: &AtomicU64) -> Result<u64> {
    let min = floor.load(Ordering::Relaxed);
    let previous = NEXT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            n.max(min).checked_add(1).filter(|&n| n < u64::MAX)
        })
        .map_err(|_| anyhow!("session/pane IDs exhausted"))?;
    let id = previous.max(min);
    floor.fetch_max(id + 1, Ordering::Relaxed);
    Ok(id)
}

/// Original executable and literal arguments, not a shell command string.
/// Environment variables are intentionally not retained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneLaunch {
    pub command: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub default_shell: bool,
    pub tsp: bool,
}

impl PaneLaunch {
    #[cfg(unix)]
    fn shell(builder: &CommandBuilder) -> OsString {
        builder.get_shell().into()
    }

    #[cfg(windows)]
    fn shell(builder: &CommandBuilder) -> OsString {
        builder
            .get_env("ComSpec")
            .unwrap_or_else(|| std::ffi::OsStr::new("cmd.exe"))
            .to_owned()
    }

    fn capture(builder: &CommandBuilder, tsp: bool) -> Self {
        let default_shell = builder.is_default_prog();
        let command = if default_shell {
            vec![Self::shell(builder)]
        } else {
            builder.get_argv().clone()
        };
        Self {
            command,
            cwd: builder.get_cwd().map(PathBuf::from),
            default_shell,
            tsp,
        }
    }

    fn matches(&self, builder: &CommandBuilder) -> bool {
        self.cwd.as_deref() == builder.get_cwd().map(std::path::Path::new)
            && self.default_shell == builder.is_default_prog()
            && if self.default_shell {
                self.command.as_slice() == [Self::shell(builder)]
            } else {
                self.command == *builder.get_argv()
            }
    }
}

enum Backend {
    Spawned(Pty),
    Restored(Arc<Screen>),
}

impl Backend {
    fn close(self) -> impl Future<Output = Result<()>> {
        let close = match self {
            Self::Spawned(pty) => Some(pty.close()),
            Self::Restored(_) => None,
        };
        async move {
            if let Some(close) = close {
                close.await?;
            }
            Ok(())
        }
    }
}

/// A terminal and its optional child. Layout, not a pane observer, owns resize.
/// Child exit leaves the final grid and history inspectable until explicit close.
pub struct Pane {
    backend: Backend,
    launch: PaneLaunch,
    shell_token: Option<String>,
    created_at_ms: u64,
}

impl Pane {
    pub(crate) async fn spawn(
        mut command: CommandBuilder,
        size: Size,
        history_limit: usize,
        tsp: bool,
    ) -> Result<Self> {
        let created_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .try_into()?;
        let launch = PaneLaunch::capture(&command, tsp);
        let shell_token = Self::bind_shell(&mut command, tsp)?;
        let pty = Pty::spawn_pane(command, size, history_limit, tsp).await?;
        Ok(Self {
            backend: Backend::Spawned(pty),
            launch,
            shell_token,
            created_at_ms,
        })
    }

    fn bind_shell(command: &mut CommandBuilder, tsp: bool) -> Result<Option<String>> {
        use crate::intercept::{DIR_ENV, ROUTES_ENV, TOKEN_ENV, supports};
        if !tsp
            && command.get_env(DIR_ENV).is_some()
            && command.get_env(crate::agent::ADAPTER_ENV).is_none()
            && let Some(session) = command.get_env(crate::SESSION_ENV).and_then(|s| s.to_str())
            && supports(command)
        {
            let token = format!("{session}:{}", crate::action_key()?);
            command.env(TOKEN_ENV, &token);
            return Ok(Some(token));
        }
        command.env_remove(TOKEN_ENV);
        command.env_remove(DIR_ENV);
        command.env_remove(ROUTES_ENV);
        Ok(None)
    }

    pub(crate) fn shell_token(&self) -> Option<&str> {
        self.shell_token.as_deref()
    }

    pub(crate) fn exit_notice(
        &self,
    ) -> Result<impl Future<Output = Result<ExitStatus>> + Send + use<>> {
        Ok(self.pty()?.exit_notice())
    }

    pub(crate) fn close(self) -> impl Future<Output = Result<()>> {
        self.backend.close()
    }

    /// Keep the grid, history and existing observers, but retire the PTY.
    /// The transition is synchronous; the returned release barrier owns no
    /// registry borrow and completes only after the child and I/O close.
    pub fn stop_retaining(&mut self) -> impl Future<Output = Result<()>> + Send + use<> {
        let backend = match &self.backend {
            Backend::Spawned(pty) => {
                let screen = pty.screen().clone();
                self.shell_token = None;
                Some(std::mem::replace(
                    &mut self.backend,
                    Backend::Restored(screen),
                ))
            }
            Backend::Restored(_) => None,
        };
        let close = backend.map(Backend::close);
        async move {
            if let Some(close) = close {
                close.await?;
            }
            Ok(())
        }
    }

    /// Own a restored grid without opening a PTY or inventing an exit status.
    pub fn restored(launch: PaneLaunch, created_at_ms: u64, terminal: Terminal) -> Self {
        Self {
            backend: Backend::Restored(Screen::new(terminal, false)),
            launch,
            shell_token: None,
            created_at_ms,
        }
    }

    pub fn launch(&self) -> &PaneLaunch {
        &self.launch
    }

    pub fn created_at_ms(&self) -> u64 {
        self.created_at_ms
    }

    pub fn is_running(&self) -> bool {
        matches!(&self.backend, Backend::Spawned(pty) if pty.is_running())
    }

    pub(crate) fn presentation(&self) -> (bool, Option<String>) {
        if self.launch.tsp && self.is_running() {
            self.screen().presentation()
        } else {
            (false, None)
        }
    }

    /// A descendant may keep the slave live after the primary exits.
    pub fn has_live_terminal(&self) -> bool {
        matches!(&self.backend, Backend::Spawned(pty) if pty.has_live_terminal())
    }

    /// Requires a current integration prompt and the shell in control of the
    /// terminal; a missing agent classification is not an idle signal.
    pub fn is_idle_shell(&self) -> bool {
        matches!(&self.backend, Backend::Spawned(pty) if pty.is_idle_shell())
    }

    pub(crate) fn last_shell_prompt_at_ms(&self) -> Option<u64> {
        match &self.backend {
            Backend::Spawned(pty) => pty.last_shell_prompt_at_ms(),
            Backend::Restored(_) => None,
        }
    }

    fn pty(&self) -> Result<&Pty> {
        match &self.backend {
            Backend::Spawned(pty) => Ok(pty),
            Backend::Restored(_) => Err(anyhow!("restored pane has no PTY child")),
        }
    }

    pub(crate) fn write_tree_input(
        &self,
        id: u64,
        node: u64,
        input: &crate::surface::TreeInput,
    ) -> Result<impl Future<Output = Result<()>> + use<>> {
        let queued = self
            .screen()
            .tree_input(id, node, input, |bytes| self.pty()?.try_write_input(bytes))?;
        Ok(async move { queued?.await })
    }

    pub(crate) fn screen(&self) -> &Arc<Screen> {
        match &self.backend {
            Backend::Spawned(pty) => pty.screen(),
            Backend::Restored(screen) => screen,
        }
    }

    pub(crate) fn resize(&self, size: Size) -> Result<()> {
        match &self.backend {
            Backend::Spawned(pty) => pty.resize_pane(size),
            Backend::Restored(screen) => screen.resize(size, |_| Ok(())),
        }
    }

    pub fn revision(&self) -> u64 {
        self.inspect(|revision, _| revision)
    }

    /// Atomically inspect the screen and the revision describing its cells.
    pub fn inspect<R>(&self, read: impl FnOnce(u64, &Terminal) -> R) -> R {
        self.screen().inspect(read)
    }

    /// Live and scrolled cells can be inspected under the same short-lived lock.
    pub fn with_terminal<R>(&self, inspect: impl FnOnce(&Terminal) -> R) -> R {
        self.inspect(|_, t| inspect(t))
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.screen().subscribe()
    }

    /// Observe without borrowing the registry across socket I/O.
    pub fn view(&self) -> PaneView {
        self.screen().view()
    }

    pub fn scroll_up(&self, lines: usize) {
        self.screen().scroll(|t| t.scroll_up(lines));
    }

    pub fn scroll_down(&self, lines: usize) {
        self.screen().scroll(|t| t.scroll_down(lines));
    }

    pub async fn write(&self, bytes: &[u8]) -> Result<()> {
        self.pty()?.write(bytes).await
    }

    /// Queue owned input without holding a registry borrow while the child is
    /// backpressured. This capability cannot keep the PTY alive after kill.
    pub fn write_owned(&self, bytes: Vec<u8>) -> impl Future<Output = Result<()>> + Send + use<> {
        let write = self.pty().map(|pty| pty.write_input(bytes));
        async move { write?.await }
    }

    pub async fn signal(&self, signal: Signal) -> Result<()> {
        self.pty()?.signal(signal).await
    }

    pub async fn exited(&self) -> Result<ExitStatus> {
        self.pty()?.exited().await
    }

    /// Wait for both primary exit and the last output bytes, just like `Pty::wait`.
    pub async fn wait(&self) -> Result<ExitStatus> {
        self.pty()?.wait().await
    }

    pub fn take_graphics(&self) -> Vec<Vec<u8>> {
        self.screen().take_graphics()
    }

    pub fn take_graphics_dropped(&self) -> u64 {
        self.screen().take_graphics_dropped()
    }
}

/// Always nonempty: each leaf names exactly one owned pane, and focus names
/// one of those leaves. Only the registry can remove the final pane.
pub struct Session {
    id_floor: Arc<AtomicU64>,
    size: Size,
    history_limit: usize,
    layout: Layout,
    rectangles: Vec<(PaneId, Rect)>,
    panes: BTreeMap<PaneId, Pane>,
    focused: PaneId,
}

impl Session {
    pub fn size(&self) -> Size {
        self.size
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The committed projection, in tree order (top/left before bottom/right).
    pub fn rectangles(&self) -> &[(PaneId, Rect)] {
        &self.rectangles
    }

    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.get(&id)
    }

    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.panes.get_mut(&id)
    }

    pub fn focused(&self) -> PaneId {
        self.focused
    }

    pub fn focus(&mut self, id: PaneId) -> Result<()> {
        ensure!(self.panes.contains_key(&id), "no such pane: {id:?}");
        self.focused = id;
        Ok(())
    }

    /// No wrapping at an outer edge; focus remains on the current pane.
    pub fn move_focus(&mut self, direction: Direction) -> PaneId {
        if let Some(next) = neighbor(&self.rectangles, self.focused, direction) {
            self.focused = next;
        }
        self.focused
    }

    /// Split and focus the new pane. Size validation and spawn precede any
    /// change to existing windows; cancelling the spawn cannot leave a sliver.
    pub async fn split(
        &mut self,
        target: PaneId,
        axis: Axis,
        command: CommandBuilder,
    ) -> Result<PaneId> {
        self.split_with(target, axis, command, false).await
    }

    pub(crate) async fn split_with(
        &mut self,
        target: PaneId,
        axis: Axis,
        command: CommandBuilder,
        tsp: bool,
    ) -> Result<PaneId> {
        let id = PaneId(next_id(&self.id_floor)?);
        let layout = self.layout.split(target, axis, id)?;
        let rectangles = layout.rectangles(self.size)?;
        // The old and new leaf replace target, in that order. No other pane moves.
        let child = rectangles.iter().position(|&(pane, _)| pane == id).unwrap();
        let pane = Pane::spawn(command, rectangles[child].1.size, self.history_limit, tsp).await?;
        self.panes[&target].resize(rectangles[child - 1].1.size)?;
        self.panes.insert(id, pane);
        self.layout = layout;
        self.rectangles = rectangles;
        self.focused = id;
        Ok(id)
    }

    /// A successful exec replaces only the backend. A refused or failed
    /// exec leaves the old screen, its subscribers and launch metadata intact.
    pub async fn respawn(&mut self, id: PaneId, mut command: CommandBuilder) -> Result<()> {
        let pane = self
            .panes
            .get_mut(&id)
            .with_context(|| format!("no such pane: {id:?}"))?;
        ensure!(!pane.is_running(), "pane {id:?} is still running");
        // The caller supplies host environment policy (e.g. Git overrides).
        // It cannot replace the recorded executable, argv or launch directory.
        ensure!(
            pane.launch.matches(&command),
            "respawn command or directory differs from pane {id:?}"
        );
        if let Some(cwd) = &pane.launch.cwd {
            ensure!(
                cwd.is_dir(),
                "recorded working directory {} is missing",
                cwd.display()
            );
        }
        let size = pane.with_terminal(Terminal::size);
        let shell_token = Pane::bind_shell(&mut command, pane.launch.tsp)?;
        let pty = Pty::spawn_pane(command, size, self.history_limit, pane.launch.tsp).await?;
        // A reaped primary may still have a reader (e.g. a descendant holds
        // the slave open). Retire that worker before committing the new PTY.
        // Cancellation or a cleanup error still leaves an inspectable grid.
        pane.stop_retaining().await?;
        pane.backend = Backend::Spawned(pty);
        pane.shell_token = shell_token;
        Ok(())
    }

    /// Reject an undersized canvas before changing any window. Like terminal
    /// reflow itself, the layout commit is synchronous: there is no suspension
    /// point between resizing children and publishing the new rectangles.
    pub fn resize(&mut self, size: Size) -> Result<()> {
        if size != self.size {
            let rectangles = self.layout.rectangles(size)?;
            self.reflow(&rectangles)?;
            self.size = size;
            self.rectangles = rectangles;
        }
        Ok(())
    }

    /// Resize this leaf through the layout. An ancestor remains a half split
    /// and retains its rounding parity; sibling PTYs receive their new extents.
    pub fn resize_pane(&mut self, id: PaneId, size: Size) -> Result<()> {
        let old = self
            .rectangles
            .iter()
            .find(|(pane, _)| *pane == id)
            .with_context(|| format!("no such pane: {id:?}"))?
            .1
            .size;
        let canvas = self.layout.canvas_for_pane(self.size, id, old, size)?;
        self.resize(canvas)
    }

    fn reflow(&self, rectangles: &[(PaneId, Rect)]) -> Result<()> {
        for &(id, rect) in rectangles {
            if let Err(e) = self.panes[&id].resize(rect.size) {
                let mut error = e.context(format!("resize {id:?} to {:?}", rect.size));
                // Restore the committed geometry on a backend failure. A pane
                // already at its old size does not issue an ioctl or reflow.
                for &(old, rect) in &self.rectangles {
                    if let Err(e) = self.panes[&old].resize(rect.size) {
                        error = error.context(format!("also failed to restore {old:?}: {e:#}"));
                    }
                }
                return Err(error);
            }
        }
        Ok(())
    }

    fn remove(&mut self, id: PaneId) -> Result<Pane> {
        let (layout, sibling) = self.layout.close(id)?;
        let rectangles = layout.rectangles(self.size)?;
        self.reflow(&rectangles)?;
        self.layout = layout;
        self.rectangles = rectangles;
        if self.focused == id {
            self.focused = sibling;
        }
        Ok(self.panes.remove(&id).expect("closed leaf owns a pane"))
    }
}

/// In-process owner; listing or borrowing a session never starts a render loop.
pub struct Sessions {
    id_floor: Arc<AtomicU64>,
    sessions: BTreeMap<SessionId, Session>,
    history_limit: usize,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            id_floor: Arc::new(AtomicU64::new(1)),
            sessions: BTreeMap::new(),
            history_limit: SCROLLBACK_LIMIT,
        }
    }
}

impl Sessions {
    pub(crate) fn history_limit(&self) -> usize {
        self.history_limit
    }

    pub fn with_scrollback_limit(lines: usize) -> Result<Self> {
        ensure!(
            lines <= MAX_SCROLLBACK_LINES,
            "scrollback exceeds {MAX_SCROLLBACK_LINES} rows"
        );
        Ok(Self {
            history_limit: lines,
            ..Self::default()
        })
    }

    /// A session and its first pane share the ID space for every backend.
    pub(crate) fn allocate_pair(&self) -> Result<(SessionId, PaneId)> {
        Ok((
            SessionId(next_id(&self.id_floor)?),
            PaneId(next_id(&self.id_floor)?),
        ))
    }

    pub async fn create(&mut self, command: CommandBuilder, size: Size) -> Result<SessionId> {
        self.create_with(size, false, |_| command).await
    }

    /// Build the first command with its actual registry ID before the PTY starts.
    /// A failed launch cannot publish a partially initialized session.
    pub async fn create_with(
        &mut self,
        size: Size,
        tsp: bool,
        command: impl FnOnce(SessionId) -> CommandBuilder,
    ) -> Result<SessionId> {
        let (id, first) = self.allocate_pair()?;
        let layout = Layout::new(first);
        let rectangles = layout.rectangles(size)?;
        let pane = Pane::spawn(command(id), size, self.history_limit, tsp).await?;
        self.sessions.insert(
            id,
            Session {
                id_floor: self.id_floor.clone(),
                size,
                history_limit: self.history_limit,
                layout,
                rectangles,
                panes: BTreeMap::from([(first, pane)]),
                focused: first,
            },
        );
        Ok(id)
    }

    /// Next unused value, including IDs belonging to already closed panes.
    pub fn next_id_hint(&self) -> u64 {
        NEXT.load(Ordering::Relaxed)
            .max(self.id_floor.load(Ordering::Relaxed))
    }

    /// Commit the saved high-water mark after *all* records have validated.
    pub fn reserve_ids(&mut self, next_id: u64) -> Result<()> {
        ensure!(
            (1..u64::MAX).contains(&next_id),
            "invalid next ID {next_id}"
        );
        ensure!(
            next_id >= self.id_floor.load(Ordering::Relaxed),
            "next ID precedes used IDs"
        );
        self.id_floor.store(next_id, Ordering::Relaxed);
        NEXT.fetch_max(next_id, Ordering::Relaxed);
        Ok(())
    }

    /// Insert a complete restored session, never a partial tree. Session IDs
    /// and pane IDs share one namespace, including across session boundaries.
    pub fn restore_session(
        &mut self,
        id: SessionId,
        size: Size,
        layout: Layout,
        focused: PaneId,
        panes: BTreeMap<PaneId, Pane>,
    ) -> Result<()> {
        ensure!(
            id.0 != 0 && !self.sessions.contains_key(&id),
            "invalid or duplicate session {id:?}"
        );
        ensure!(
            !panes.contains_key(&PaneId(id.0)),
            "session {id:?} collides with a pane ID"
        );
        ensure!(
            panes.contains_key(&focused),
            "no such focused pane: {focused:?}"
        );
        let rectangles = layout.rectangles(size)?;
        ensure!(
            rectangles.len() == panes.len(),
            "pane count differs from layout"
        );
        let mut leaves = BTreeSet::new();
        let mut highest = id.0;
        for &(p, rect) in &rectangles {
            ensure!(
                p.0 != 0 && leaves.insert(p),
                "invalid or duplicate layout pane {p:?}"
            );
            ensure!(
                !self.sessions.contains_key(&SessionId(p.0)),
                "pane {p:?} collides with a session ID"
            );
            let pane = panes
                .get(&p)
                .with_context(|| format!("layout has no pane {p:?}"))?;
            ensure!(
                pane.with_terminal(Terminal::size) == rect.size,
                "grid size differs from layout for {p:?}"
            );
            highest = highest.max(p.0);
        }
        for session in self.sessions.values() {
            ensure!(
                !session.panes.contains_key(&PaneId(id.0)),
                "session {id:?} collides with another pane"
            );
            ensure!(
                !panes.keys().any(|p| session.panes.contains_key(p)),
                "another session owns a restored pane ID"
            );
        }
        ensure!(highest < u64::MAX - 1, "no usable next ID after {highest}");
        self.sessions.insert(
            id,
            Session {
                id_floor: self.id_floor.clone(),
                size,
                history_limit: self.history_limit,
                layout,
                rectangles,
                panes,
                focused,
            },
        );
        self.id_floor.fetch_max(highest + 1, Ordering::Relaxed);
        Ok(())
    }

    /// Creation order. No cloned session, pane, or PTY handles.
    pub fn list(&self) -> impl ExactSizeIterator<Item = SessionId> + '_ {
        self.sessions.keys().copied()
    }

    pub fn get(&self, id: SessionId) -> Option<&Session> {
        self.sessions.get(&id)
    }

    pub fn get_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        self.sessions.get_mut(&id)
    }

    /// Closing the final pane removes the session instead of leaving empty focus.
    pub fn close_pane(
        &mut self,
        session: SessionId,
        pane: PaneId,
    ) -> impl Future<Output = Result<()>> + use<> {
        let close = (|| -> Result<_> {
            let s = self
                .sessions
                .get_mut(&session)
                .with_context(|| format!("no such session: {session:?}"))?;
            let removed = if s.panes.len() == 1 && s.focused == pane {
                self.sessions
                    .remove(&session)
                    .unwrap()
                    .panes
                    .remove(&pane)
                    .unwrap()
            } else {
                s.remove(pane)?
            };
            Ok(removed.backend.close())
        })();
        async move { close?.await }
    }

    /// Remove the session, request every primary's termination, then join the
    /// reaps and PTY releases. No slave EOF or cooperating client is required.
    pub fn kill(&mut self, id: SessionId) -> impl Future<Output = Result<()>> + use<> {
        // Take ownership and request close before returning. Callers can now
        // release the registry lock and reap independently of other sessions.
        let closing = self.sessions.remove(&id).map(|session| {
            session
                .panes
                .into_iter()
                .map(|(id, pane)| (id, pane.backend.close()))
                .collect::<Vec<_>>()
        });
        async move {
            let mut result = Ok(());
            for (pane, close) in closing.with_context(|| format!("no such session: {id:?}"))? {
                result = result.and(close.await.with_context(|| format!("close {pane:?}")));
            }
            result
        }
    }
}
