//! Local daemon. Only the registry owns sessions; connections hold at most a
//! weak pane view. Never hold the registry or grid lock while writing to a peer
//! or waiting for a child to consume input.

mod agents;
mod checkpoint;
mod conversation;
mod handoff;
mod launch;
mod log;
mod mailbox;
mod orchestration;
mod scheduler;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::{Pane, PaneId, Session, SessionId, Sessions, Size, Terminal};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinSet;

use crate::acp::Control;
use crate::config::Config;
use crate::protocol::{
    FrameCursor, HelperLink, PaneInfo, Reply, Request, SessionDetails, SessionInfo, read_request,
    write_reply,
};
use crate::schedule::Schedule;
use crate::store::Store;
use crate::transport;
use agents::{Agents, Binding};
use checkpoint::{Snapshot, Trigger, Writer};
use conversation::AcpSession;
use orchestration::SessionLaunch;

const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Serialize, Deserialize)]
struct Worktree {
    path: PathBuf,
    branch: String,
    // Original task fork, including across handoffs. Unknown in 1.1/1.2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Label {
    name: String,
    #[serde(deserialize_with = "Option::deserialize")]
    worktree: Option<Worktree>,
    created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    helper: Option<HelperLink>,
}

struct Registry {
    sessions: Sessions,
    acp_sessions: BTreeMap<SessionId, AcpSession>,
    // Presentation metadata shared by terminal and conversation sessions.
    labels: BTreeMap<SessionId, Label>,
    agents: Agents,
    mailboxes: mailbox::Mailboxes,
    schedule_cursors: BTreeMap<String, scheduler::Cursor>,
    topology: u64,
}

impl From<Sessions> for Registry {
    fn from(sessions: Sessions) -> Self {
        Self {
            sessions,
            acp_sessions: BTreeMap::new(),
            labels: BTreeMap::new(),
            agents: Agents::default(),
            mailboxes: mailbox::Mailboxes::default(),
            schedule_cursors: BTreeMap::new(),
            topology: 0,
        }
    }
}

struct Server {
    registry: Mutex<Registry>,
    data_dir: PathBuf,
    socket_path: PathBuf,
    harnesses: BTreeMap<String, Vec<String>>,
    schedules: Arc<[Schedule]>,
    // Serialize the name check and creation without blocking the registry
    // (including detach, input and list) on an external Git checkout.
    creating: Mutex<()>,
}

#[derive(Debug)]
struct Fault {
    code: &'static str,
    cause: anyhow::Error,
}

type Outcome<T> = Result<T, Fault>;

impl Fault {
    fn invalid(cause: impl Into<anyhow::Error>) -> Self {
        Self {
            code: "invalid_request",
            cause: cause.into(),
        }
    }

    fn missing(kind: &str, id: u64) -> Self {
        Self {
            code: "not_found",
            cause: anyhow!("no such {kind}: {id}"),
        }
    }
}

impl From<anyhow::Error> for Fault {
    fn from(cause: anyhow::Error) -> Self {
        Self {
            code: "operation_failed",
            cause,
        }
    }
}

impl From<Fault> for Reply {
    fn from(f: Fault) -> Self {
        error(f.code, format!("{:#}", f.cause))
    }
}

fn error(code: &str, message: String) -> Reply {
    Reply::Error {
        code: code.to_owned(),
        message,
    }
}

/// Layout/roster identity is shared; a conversation does not allocate a PTY or grid.
#[derive(Clone, Copy)]
enum SessionRef<'a> {
    Terminal(&'a Session),
    Acp(&'a AcpSession),
}

impl<'a> SessionRef<'a> {
    fn focused(self) -> PaneId {
        match self {
            Self::Terminal(s) => s.focused(),
            Self::Acp(s) => s.pane(),
        }
    }

    fn size(self) -> Size {
        match self {
            Self::Terminal(s) => s.size(),
            Self::Acp(s) => s.size,
        }
    }

    fn cwd(self) -> Result<&'a Path> {
        match self {
            Self::Terminal(s) => s
                .pane(s.focused())
                .unwrap()
                .launch()
                .cwd
                .as_deref()
                .context("no recorded cwd"),
            Self::Acp(s) => Ok(&s.metadata.cwd),
        }
    }
}

impl Registry {
    fn session(&self, id: u64) -> Outcome<SessionRef<'_>> {
        let key = SessionId(id);
        self.sessions
            .get(key)
            .map(SessionRef::Terminal)
            .or_else(|| self.acp_sessions.get(&key).map(SessionRef::Acp))
            .ok_or_else(|| Fault::missing("session", id))
    }

    fn pane(&self, session: u64, pane: Option<u64>) -> Outcome<(PaneId, &Pane)> {
        let session = match self.session(session)? {
            SessionRef::Terminal(s) => s,
            SessionRef::Acp(s) => {
                s.target(pane)?;
                return Err(Fault::invalid(anyhow!(
                    "operation requires a terminal pane"
                )));
            }
        };
        let id = pane.map_or_else(|| session.focused(), PaneId);
        session
            .pane(id)
            .map(|p| (id, p))
            .ok_or_else(|| Fault::missing("pane", id.0))
    }

    fn info(&self, id: SessionId) -> SessionInfo {
        let s = self.session(id.0).expect("registered session");
        let running = match s {
            SessionRef::Acp(s) => s.is_running(),
            SessionRef::Terminal(s) => s
                .rectangles()
                .iter()
                .any(|&(pane, _)| s.pane(pane).unwrap().is_running()),
        };
        Self::summary(id, &self.labels[&id], s.focused(), running)
    }

    fn summary(id: SessionId, label: &Label, pane: PaneId, running: bool) -> SessionInfo {
        SessionInfo {
            id: id.0,
            name: label.name.clone(),
            pane: pane.0,
            worktree: label.worktree.as_ref().map(|tree| tree.path.clone()),
            running: Some(running),
        }
    }

    fn details(&self, id: SessionId) -> Outcome<SessionDetails> {
        let s = self.session(id.0)?;
        let label = &self.labels[&id];
        let (layout, panes) = match s {
            SessionRef::Acp(acp) => (
                crate::Layout::new(acp.pane()),
                vec![PaneInfo {
                    metadata: acp.metadata.clone(),
                    running: acp.is_running(),
                    agent: self.agents.last(acp.pane()),
                }],
            ),
            SessionRef::Terminal(s) => (
                s.layout().clone(),
                s.rectangles()
                    .iter()
                    .map(|&(id, _)| -> Result<_> {
                        let p = s.pane(id).unwrap();
                        Ok(PaneInfo {
                            metadata: launch::metadata(id, p, self.agents.adapter(id))?,
                            agent: self.agents.last(id),
                            running: p.is_running(),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?,
            ),
        };
        Ok(SessionDetails {
            info: Self::summary(id, label, s.focused(), panes.iter().any(|p| p.running)),
            branch: label.worktree.as_ref().map(|tree| tree.branch.clone()),
            created_at_ms: label.created_at_ms,
            cols: s.size().cols(),
            rows: s.size().rows(),
            layout,
            helper: label.helper,
            panes,
        })
    }

    fn remove_session(
        &mut self,
        id: SessionId,
    ) -> Outcome<impl Future<Output = Result<()>> + use<>> {
        self.labels
            .remove(&id)
            .ok_or_else(|| Fault::missing("session", id.0))?;
        self.mailboxes.remove(id);
        self.topology += 1;
        let (pty, acp) = if let Some(acp) = self.acp_sessions.remove(&id) {
            self.agents.remove(acp.pane());
            (None, acp.host)
        } else {
            for &(pane, _) in self.sessions.get(id).unwrap().rectangles() {
                self.agents.remove(pane);
            }
            (Some(self.sessions.kill(id)), None)
        };
        Ok(async move {
            if let Some(close) = pty {
                close.await?;
            }
            if let Some(host) = acp {
                host.close().await?;
            }
            Ok(())
        })
    }
}

impl Server {
    fn new(data_dir: PathBuf, socket_path: PathBuf, registry: impl Into<Registry>) -> Self {
        Self {
            registry: Mutex::new(registry.into()),
            data_dir,
            socket_path,
            harnesses: BTreeMap::new(),
            schedules: Arc::default(),
            creating: Mutex::new(()),
        }
    }

    async fn control(self: &Arc<Self>, request: Request) -> Outcome<Reply> {
        match request {
            Request::List => {
                let r = self.registry.lock().await;
                Ok(Reply::Sessions {
                    sessions: r.labels.keys().map(|&id| r.info(id)).collect(),
                })
            }
            Request::Inspect { session } => {
                let r = self.registry.lock().await;
                Ok(Reply::Session {
                    session: r.details(SessionId(session))?,
                })
            }
            Request::Create {
                name,
                repo,
                adapter,
                tsp,
                command,
                cols,
                rows,
            } => {
                let session = self
                    .create_session(
                        SessionLaunch {
                            name,
                            command,
                            adapter,
                            tsp,
                            size: Size::for_pane(cols, rows).map_err(Fault::invalid)?,
                            coordinator: None,
                        },
                        repo,
                    )
                    .await?;
                Ok(Reply::Created { session })
            }
            Request::CreateAcp {
                name,
                cwd,
                repo,
                command,
            } => self.create_acp(name, cwd, repo, command, None).await,
            Request::CreateAcpAdapter {
                name,
                cwd,
                repo,
                command,
                adapter,
            } => {
                self.create_acp(name, cwd, repo, command, Some(adapter))
                    .await
            }
            Request::Prompt {
                session,
                pane,
                text,
            } => self.acp_control(session, pane, Control::Prompt(text)).await,
            Request::AnswerPermission {
                session,
                pane,
                request_key,
                option_id,
            } => {
                self.acp_control(
                    session,
                    pane,
                    Control::AnswerPermission {
                        request_key,
                        option_id,
                    },
                )
                .await
            }
            Request::CancelTurn {
                session,
                pane,
                turn_id,
            } => {
                self.acp_control(session, pane, Control::CancelTurn { turn_id })
                    .await
            }
            Request::SetModel {
                session,
                pane,
                model_id,
            } => {
                self.acp_control(session, pane, Control::SetModel { model_id })
                    .await
            }
            Request::Split {
                session,
                pane,
                axis,
                command,
                adapter,
                tsp,
            } => {
                launch::validate_argv(&command).map_err(Fault::invalid)?;
                let binding = Binding::prepare(adapter)?;
                let id = SessionId(session);
                let (target, cwd, tree) = {
                    let r = self.registry.lock().await;
                    let (target, p) = r.pane(session, pane)?;
                    (
                        target,
                        p.launch().cwd.clone().context("no recorded cwd")?,
                        r.labels[&id].worktree.clone(),
                    )
                };
                let mut command =
                    launch::prepare(launch::builder(command), &cwd, tree.as_ref()).await?;
                Binding::configure(binding.as_ref(), &mut command, &self.socket_path);
                self.identify_child(id, &mut command);
                let mut r = self.registry.lock().await;
                r.pane(session, Some(target.0))?;
                let child = r
                    .sessions
                    .get_mut(id)
                    .unwrap()
                    .split_with(target, axis, command, tsp)
                    .await?;
                r.topology += 1;
                self.activate(&mut r, id, child, binding);
                Ok(Reply::Created {
                    session: r.info(id),
                })
            }
            Request::ClosePane { session, pane } => {
                let id = SessionId(session);
                let close = {
                    let mut r = self.registry.lock().await;
                    if let Some(acp) = r.acp_sessions.get(&id) {
                        acp.target(pane)?;
                        let close = r.remove_session(id)?;
                        drop(r);
                        close.await?;
                        return Ok(Reply::Ok);
                    }
                    let (target, _) = r.pane(session, pane)?;
                    let release = r.sessions.close_pane(id, target);
                    if r.sessions.get(id).and_then(|s| s.pane(target)).is_none() {
                        r.agents.remove(target);
                        if let Some(label) = r.labels.get_mut(&id)
                            && label.helper.is_some_and(|link| link.pane == target.0)
                        {
                            label.helper = None;
                        }
                    }
                    if r.sessions.get(id).is_none() {
                        r.labels.remove(&id);
                        r.mailboxes.remove(id);
                    }
                    r.topology += 1;
                    release
                };
                close.await?;
                Ok(Reply::Ok)
            }
            Request::Respawn { session, pane } => {
                let id = SessionId(session);
                let (target, command, cwd, tree, adapter) = {
                    let r = self.registry.lock().await;
                    if let Some(acp) = r.acp_sessions.get(&id) {
                        acp.target(pane)?;
                        drop(r);
                        return self.respawn_acp(id).await;
                    }
                    let (target, p) = r.pane(session, pane)?;
                    if p.is_running() {
                        return Err(Fault {
                            code: "conflict",
                            cause: anyhow!("pane {} is running", target.0),
                        });
                    }
                    let spec = p.launch();
                    (
                        target,
                        launch::rebuild(spec)?,
                        spec.cwd.clone().context("no recorded cwd")?,
                        r.labels[&id].worktree.clone(),
                        r.agents.adapter(target).map(str::to_owned),
                    )
                };
                let binding = Binding::prepare(adapter)?;
                let mut command = launch::prepare(command, &cwd, tree.as_ref()).await?;
                Binding::configure(binding.as_ref(), &mut command, &self.socket_path);
                self.identify_child(id, &mut command);
                let mut r = self.registry.lock().await;
                let (_, p) = r.pane(session, Some(target.0))?;
                if p.is_running() {
                    return Err(Fault {
                        code: "conflict",
                        cause: anyhow!("pane {} is running", target.0),
                    });
                }
                r.sessions
                    .get_mut(id)
                    .unwrap()
                    .respawn(target, command)
                    .await?;
                r.topology += 1;
                self.activate(&mut r, id, target, binding);
                Ok(Reply::Ok)
            }
            Request::Kill { session } => {
                let close = self
                    .registry
                    .lock()
                    .await
                    .remove_session(SessionId(session))?;
                close.await?;
                Ok(Reply::Ok)
            }
            Request::Input {
                session,
                pane,
                input,
            } => {
                let write = {
                    let r = self.registry.lock().await;
                    let (_, pane) = r.pane(session, pane)?;
                    let bytes = input.into_bytes(|| pane.with_terminal(Terminal::modes));
                    pane.write_owned(bytes)
                };
                write.await?;
                Ok(Reply::Ok)
            }
            Request::TreeInput {
                session,
                pane,
                tree_id,
                node,
                input,
            } => {
                let write = {
                    let r = self.registry.lock().await;
                    let (_, pane) = r.pane(session, Some(pane))?;
                    pane.write_tree_input(tree_id, node, &input)
                        .map_err(Fault::invalid)?
                };
                write.await?;
                Ok(Reply::Ok)
            }
            Request::Resize {
                session,
                pane,
                cols,
                rows,
            } => {
                let size = Size::for_pane(cols, rows).map_err(Fault::invalid)?;
                let mut r = self.registry.lock().await;
                if let Some(acp) = r.acp_sessions.get_mut(&SessionId(session)) {
                    acp.target(pane)?;
                    acp.size = size;
                    r.topology += 1;
                    return Ok(Reply::Ok);
                }
                let (pane, _) = r.pane(session, pane)?;
                r.sessions
                    .get_mut(SessionId(session))
                    .unwrap()
                    .resize_pane(pane, size)?;
                r.topology += 1;
                Ok(Reply::Ok)
            }
            Request::Observe { run, observation } => {
                self.registry
                    .lock()
                    .await
                    .agents
                    .report(&run, observation)?;
                Ok(Reply::Ok)
            }
            Request::FollowLog { run, path } => self.follow(run, path).await,
            Request::Handoff {
                source,
                name,
                harness,
                input,
            } => self.handoff(source, name, harness, input).await,
            Request::SendMessage { from, to, text } => self.send_message(from, to, text).await,
            Request::SpawnHelper {
                coordinator,
                name,
                harness,
                task,
                repo,
            } => {
                self.spawn_helper(coordinator, name, harness, task, repo)
                    .await
            }
            Request::HelperStart { run } => self.helper_start(run).await,
            Request::HelperReport { run, report } => self.helper_report(run, report).await,
            Request::ListSchedules => Ok(Reply::Schedules {
                schedules: self.schedules.clone(),
            }),
            Request::Detach => Err(Fault::invalid(anyhow!(
                "detach must be sent on an attached connection"
            ))),
            Request::Attach { .. }
            | Request::Subscribe
            | Request::SubscribeConversation { .. }
            | Request::SubscribeTree { .. }
            | Request::Inbox { .. } => {
                unreachable!("stream request")
            }
        }
    }

    async fn connection(
        self: &Arc<Self>,
        stream: transport::Stream,
        writer: &Arc<Mutex<Writer>>,
    ) -> io::Result<()> {
        let (read, mut write) = tokio::io::split(stream);
        let mut read = BufReader::new(read);
        let reply = match read_request(&mut read).await {
            Ok(Some(Request::Attach {
                session,
                pane,
                graphics,
            })) => {
                return self
                    .attach(session, pane, graphics, &mut read, &mut write)
                    .await;
            }
            Ok(Some(Request::Subscribe)) => return self.events(&mut read, &mut write).await,
            Ok(Some(Request::SubscribeConversation {
                session,
                pane,
                controls,
            })) => {
                return self
                    .conversation(session, pane, controls, &mut read, &mut write)
                    .await;
            }
            Ok(Some(Request::SubscribeTree { session, pane })) => {
                return self.tree(session, pane, &mut read, &mut write).await;
            }
            Ok(Some(Request::Inbox { session, after })) => {
                return self.inbox(session, after, &mut read, &mut write).await;
            }
            Ok(Some(req)) => {
                let mutates = matches!(
                    req,
                    Request::Create { .. }
                        | Request::CreateAcp { .. }
                        | Request::CreateAcpAdapter { .. }
                        | Request::Handoff { .. }
                        | Request::SpawnHelper { .. }
                        | Request::Kill { .. }
                        | Request::Split { .. }
                        | Request::ClosePane { .. }
                        | Request::Resize { .. }
                        | Request::Respawn { .. }
                );
                let result = self.control(req).await;
                // Even an unsuccessful reap may have removed a session. Publish
                // the committed topology before acknowledging a control.
                if mutates && let Err(e) = Writer::checkpoint(writer, self, Trigger::Mutation).await
                {
                    eprintln!("checkpoint after control: {e:#}");
                    error(
                        "operation_failed",
                        format!("checkpoint failed; inspect current session state: {e:#}"),
                    )
                } else {
                    result.unwrap_or_else(Into::into)
                }
            }
            Ok(None) => return Ok(()),
            Err(e) => error(e.code, e.to_string()),
        };
        write_reply(&mut write, &reply).await
    }

    async fn events(
        &self,
        read: &mut (impl AsyncBufRead + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()> {
        let (states, changes) = self.registry.lock().await.agents.subscribe();
        stream_changes(
            read,
            write,
            Reply::Subscribed { states },
            changes,
            |change| Some(change.into()),
            None,
        )
        .await
    }

    async fn tree(
        &self,
        session: u64,
        pane: Option<u64>,
        read: &mut (impl AsyncBufRead + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()> {
        let cut = self
            .registry
            .lock()
            .await
            .pane(session, pane)
            .map(|(id, p)| (id.0, p.screen().tree_cut()));
        let (pane, (revision, tree, changes)) = match cut {
            Ok(cut) => cut,
            Err(e) => return write_reply(write, &e.into()).await,
        };
        stream_changes(
            read,
            write,
            Reply::TreeSnapshot {
                session,
                pane,
                revision,
                tree,
            },
            changes,
            |(revision, change)| {
                Some(Reply::TreeUpdate {
                    session,
                    pane,
                    revision,
                    change,
                })
            },
            Some(Reply::Ended),
        )
        .await
    }

    async fn attach(
        &self,
        session: u64,
        pane: Option<u64>,
        graphics: bool,
        read: &mut (impl AsyncBufRead + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()> {
        let subscription = self
            .registry
            .lock()
            .await
            .pane(session, pane)
            .map(|(id, p)| (id, p.view()));
        let (id, mut view) = match subscription {
            Ok(view) => view,
            Err(e) => return write_reply(write, &e.into()).await,
        };
        // read_request may have consumed a prefix at a redraw. Keep that same
        // future until it completes rather than racing a fresh read each time.
        let peer = read_request(read);
        tokio::pin!(peer);
        let mut cursor = FrameCursor::new(graphics);
        let last = loop {
            let Some(frame) = view.inspect(|rev, t| cursor.capture(t, session, id.0, rev)) else {
                break Reply::Ended;
            };
            let revision = frame.revision;
            write_reply(write, &Reply::Frame { frame }).await?;
            tokio::select! {
                biased;
                request = &mut peer => match request {
                    Ok(Some(Request::Detach)) => break Reply::Detached,
                    Ok(None) => return Ok(()),
                    Ok(Some(_)) => break Fault::invalid(anyhow!("only detach is valid on an attached connection")).into(),
                    Err(e) => break error(e.code, e.to_string()),
                },
                changed = view.changed_after(revision) => if !changed { break Reply::Ended; },
            }
        };
        write_reply(write, &last).await
    }
}

/// One atomic snapshot, then ordered deltas. The reader future survives every
/// write; an EOF releases even a subscriber stalled in a large snapshot.
async fn stream_changes<T: Clone>(
    read: &mut (impl AsyncBufRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    snapshot: Reply,
    mut changes: broadcast::Receiver<T>,
    encode: impl Fn(T) -> Option<Reply>,
    closed: Option<Reply>,
) -> io::Result<()> {
    let peer = async {
        match read_request(read).await {
            Ok(None) => None,
            Ok(Some(_)) => {
                Some(Fault::invalid(anyhow!("close the subscription to stop watching")).into())
            }
            Err(e) => Some(error(e.code, e.to_string())),
        }
    };
    tokio::pin!(peer);
    let mut outgoing = Some(snapshot);
    let last = loop {
        if let Some(reply) = outgoing.take() {
            let sending = write_reply(write, &reply);
            tokio::pin!(sending);
            tokio::select! {
                biased;
                last = &mut peer => {
                    if last.is_some() { sending.await?; }
                    break last;
                }
                sent = &mut sending => sent?,
            }
        }
        tokio::select! {
            biased;
            last = &mut peer => break last,
            next = changes.recv() => match next {
                Ok(change) => outgoing = encode(change),
                Err(broadcast::error::RecvError::Lagged(_)) => break Some(error("event_lagged", "event buffer overrun; subscribe again for a fresh snapshot".into())),
                Err(broadcast::error::RecvError::Closed) => break closed,
            }
        }
    };
    if let Some(last) = last {
        write_reply(write, &last).await?;
    }
    Ok(())
}

/// Bind only the configured filesystem socket. Shutdown stops admission,
/// releases clients, then reaps the owned sessions; it never removes worktrees.
pub async fn run(config: Config, shutdown: impl Future<Output = io::Result<()>>) -> Result<()> {
    let empty = Sessions::with_scrollback_limit(config.scrollback_lines)?;
    let store = Store::open(&config.data_dir)?;
    store.check_socket_path(&config.socket_path)?;
    let registry = match store.load(|s: Snapshot| s.restore(config.scrollback_lines))? {
        Some(registry) => registry,
        None => Registry::from(empty),
    };
    let listener = transport::Listener::bind_daemon(&config.socket_path)
        .await
        .with_context(|| format!("listen on {}", config.socket_path.display()))?;
    let server = Arc::new(Server {
        harnesses: config.harnesses,
        schedules: config.schedules.into(),
        ..Server::new(config.data_dir, config.socket_path, registry)
    });
    let writer = Writer::new(store);
    let scheduler = scheduler::Scheduler::start(Arc::clone(&server), Arc::clone(&writer)).await?;
    eprintln!("listening on {}", server.socket_path.display());
    let mut clients = JoinSet::new();
    let result = {
        let snapshots = async {
            let mut ticks = tokio::time::interval_at(
                tokio::time::Instant::now() + SNAPSHOT_INTERVAL,
                SNAPSHOT_INTERVAL,
            );
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                if let Err(e) = Writer::checkpoint(&writer, &server, Trigger::Tick).await {
                    eprintln!("periodic checkpoint failed: {e:#}");
                }
            }
        };
        tokio::pin!(snapshots);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                r = &mut shutdown => break r.context("shutdown signal"),
                () = &mut snapshots => unreachable!("snapshot timer never completes"),
                Some(result) = clients.join_next(), if !clients.is_empty() => {
                    if let Err(e) = result { eprintln!("client task: {e}"); }
                }
                next = listener.accept() => {
                    let stream = match next {
                        Ok(stream) => stream,
                        Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => continue,
                        Err(e) => break Err(e).context("accept local client"),
                    };
                    let server = Arc::clone(&server);
                    let writer = Arc::clone(&writer);
                    clients.spawn(async move {
                        if let Err(e) = server.connection(stream, &writer).await
                            && !matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted) {
                            eprintln!("client I/O: {e}");
                        }
                    });
                }
            }
        }
    };
    clients.shutdown().await;
    let result = result.and(scheduler.stop().await);
    // No clients can now mutate the registry. Save the final grids BEFORE
    // intentional process teardown; never persist the cleanup as user kills.
    let mut result = result.and(Writer::checkpoint(&writer, &server, Trigger::Shutdown).await);
    let ids: Vec<_> = server
        .registry
        .lock()
        .await
        .labels
        .keys()
        .copied()
        .collect();
    drop(listener);
    for id in ids {
        let close = server
            .registry
            .lock()
            .await
            .remove_session(id)
            .expect("listed session");
        result = result.and(close.await);
    }
    result
}

#[cfg(all(test, unix))]
mod tests;
