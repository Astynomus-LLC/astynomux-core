//! Local daemon. Only the registry owns sessions; connections hold at most a
//! weak pane view. Never hold the registry or grid lock while writing to a peer
//! or waiting for a child to consume input.

mod agents;
mod checkpoint;
mod conversation;
pub(crate) mod foreground;
mod handoff;
mod launch;
mod lifecycle;
mod log;
mod mailbox;
mod orchestration;
mod pull_request;
mod scheduler;
mod settlement;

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
use crate::config::{Config, SettlingRules};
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
use foreground::{Foreground, Invocation};
use orchestration::SessionLaunch;

const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Serialize, Deserialize)]
struct Worktree {
    path: PathBuf,
    branch: String,
    // Original task fork, including across handoffs. Unknown in 1.1/1.2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    removed: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Label {
    name: String,
    #[serde(deserialize_with = "Option::deserialize")]
    worktree: Option<Worktree>,
    created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    helper: Option<HelperLink>,
    #[serde(default, skip_serializing_if = "settlement::State::is_default")]
    settlement: settlement::State,
}

struct Registry {
    sessions: Sessions,
    acp_sessions: BTreeMap<SessionId, AcpSession>,
    foregrounds: BTreeMap<PaneId, Foreground>,
    native_ui: bool,
    // Presentation metadata shared by terminal and conversation sessions.
    labels: BTreeMap<SessionId, Label>,
    agents: Agents,
    mailboxes: mailbox::Mailboxes,
    schedule_cursors: BTreeMap<String, scheduler::Cursor>,
    topology: u64,
    stopping: bool,
    settling_rules: SettlingRules,
}

impl From<Sessions> for Registry {
    fn from(sessions: Sessions) -> Self {
        Self {
            sessions,
            acp_sessions: BTreeMap::new(),
            foregrounds: BTreeMap::new(),
            native_ui: false,
            labels: BTreeMap::new(),
            agents: Agents::default(),
            mailboxes: mailbox::Mailboxes::default(),
            schedule_cursors: BTreeMap::new(),
            topology: 0,
            stopping: false,
            settling_rules: SettlingRules::default(),
        }
    }
}

struct Server {
    registry: Mutex<Registry>,
    data_dir: PathBuf,
    socket_path: PathBuf,
    intercept_harnesses: String,
    harnesses: BTreeMap<String, Vec<String>>,
    schedules: Arc<[Schedule]>,
    // Serialize the name check and creation without blocking the registry
    // (including detach, input and list) on an external Git checkout.
    creating: Mutex<()>,
    // Serialize cleanup with session transitions and process reaps.
    // When both gates are needed, acquire creating before settling.
    settling: Mutex<()>,
    config_path: PathBuf,
    identity: Option<crate::managed::ChildIdentity>,
    pr_changed: tokio::sync::Notify,
}

#[derive(Debug)]
struct Fault {
    code: &'static str,
    cause: anyhow::Error,
}

type Outcome<T> = Result<T, Fault>;

enum PaneClose {
    Explicit,
    Split { launch: Option<u64> },
}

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
            worktree: label
                .worktree
                .as_ref()
                .filter(|tree| !tree.removed)
                .map(|tree| tree.path.clone()),
            running: Some(running),
            settlement: label.settlement.view(),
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
                    tsp_visible: false,
                    model: acp.model(),
                    foreground: None,
                    agent: self.agents.last(acp.pane()),
                }],
            ),
            SessionRef::Terminal(s) => (
                s.layout().clone(),
                s.rectangles()
                    .iter()
                    .map(|&(id, _)| -> Result<_> {
                        let p = s.pane(id).unwrap();
                        let foreground = self.foregrounds.get(&id);
                        let (tsp_visible, model) =
                            foreground.map_or_else(|| p.presentation(), Foreground::presentation);
                        Ok(PaneInfo {
                            metadata: launch::metadata(id, p, self.agents.adapter(id))?,
                            agent: self.agents.last(id),
                            foreground: foreground.and_then(Foreground::visible),
                            tsp_visible,
                            model,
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
            linked_pull_request: label.settlement.pull_request.clone(),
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
        let mut foregrounds = Vec::new();
        let (pty, acp) = if let Some(acp) = self.acp_sessions.remove(&id) {
            self.agents.remove(acp.pane());
            (None, acp.host)
        } else {
            for &(pane, _) in self.sessions.get(id).unwrap().rectangles() {
                self.agents.remove(pane);
                if let Some(launch) = self.foregrounds.remove(&pane) {
                    foregrounds.push(launch);
                }
            }
            (Some(self.sessions.kill(id)), None)
        };
        Ok(async move {
            let mut result = Ok(());
            for launch in foregrounds {
                result = result.and(launch.close().await);
            }
            if let Some(close) = pty {
                result = result.and(close.await);
            }
            if let Some(host) = acp {
                result = result.and(host.close().await);
            }
            result
        })
    }
}

impl Server {
    fn new(data_dir: PathBuf, socket_path: PathBuf, registry: impl Into<Registry>) -> Self {
        Self {
            registry: Mutex::new(registry.into()),
            data_dir,
            socket_path,
            intercept_harnesses: String::new(),
            harnesses: BTreeMap::new(),
            schedules: Arc::default(),
            creating: Mutex::new(()),
            settling: Mutex::new(()),
            config_path: PathBuf::new(),
            identity: None,
            pr_changed: tokio::sync::Notify::new(),
        }
    }

    async fn close_pane(&self, session: u64, pane: Option<u64>, mode: PaneClose) -> Outcome<Reply> {
        let id = SessionId(session);
        let _settling = self.settling.lock().await;
        let (primary, foreground, fit) = {
            let mut r = self.registry.lock().await;
            if let PaneClose::Split { .. } = mode
                && !matches!(r.session(session)?, SessionRef::Terminal(s) if s.rectangles().len() > 1)
            {
                return Err(Fault {
                    code: "conflict",
                    cause: anyhow!("not a split; the last pane was not closed"),
                });
            }
            if let Some(acp) = r.acp_sessions.get(&id) {
                acp.target(pane)?;
                let close = r.remove_session(id)?;
                drop(r);
                close.await?;
                return Ok(Reply::Ok);
            }
            let (target, _) = r.pane(session, pane)?;
            match mode {
                PaneClose::Explicit => r.require_shell(target)?,
                PaneClose::Split { launch } => {
                    if r.foregrounds.get(&target).map(Foreground::id) != launch {
                        return Err(Fault {
                            code: "conflict",
                            cause: anyhow!("pane foreground changed; nothing was closed"),
                        });
                    }
                }
            }
            let primary = r.sessions.close_pane(id, target);
            let mut foreground = None;
            if r.sessions.get(id).and_then(|s| s.pane(target)).is_none() {
                foreground = r.foregrounds.remove(&target);
                r.agents.remove(target);
                if let Some(label) = r.labels.get_mut(&id) {
                    label.settlement.stop_on_settle.remove(&target);
                    if label.helper.is_some_and(|link| link.pane == target.0) {
                        label.helper = None;
                    }
                }
            }
            if r.sessions.get(id).is_none() {
                r.labels.remove(&id);
                r.mailboxes.remove(id);
            }
            r.topology += 1;
            (primary, foreground, r.fit_foregrounds(id))
        };
        let reaped = match foreground {
            Some(foreground) => foreground.close().await,
            None => Ok(()),
        };
        primary.await.and(reaped)?;
        fit?;
        Ok(Reply::Ok)
    }

    async fn control(self: &Arc<Self>, request: Request) -> Outcome<Reply> {
        match request {
            Request::CoreInfo { challenge } => {
                let activity = self.registry.lock().await.activity();
                let release = crate::RELEASE_VERSION.to_owned();
                let proof = self
                    .identity
                    .as_ref()
                    .zip(challenge.as_ref())
                    .map(|(id, nonce)| {
                        id.proof(nonce, &release, crate::protocol::VERSION, &activity)
                    });
                Ok(Reply::CoreInfo {
                    release,
                    activity,
                    proof,
                })
            }
            Request::SetSettled { session, settled } => {
                self.set_session_settled(SessionId(session), settled).await
            }
            Request::UndoSettlement { session, token } => {
                self.undo_session_settlement(SessionId(session), token)
                    .await
            }
            Request::SetPinned { session, pinned } => {
                self.set_pinned(SessionId(session), pinned).await
            }
            Request::SetAutoSettleDisabled { session, disabled } => {
                self.set_auto_settle_disabled(SessionId(session), disabled)
                    .await
            }
            Request::SetStopOnSettle {
                session,
                pane,
                enabled,
            } => {
                self.set_stop_on_settle(SessionId(session), pane, enabled)
                    .await
            }
            Request::GetSettlingRules => Ok(Reply::SettlingRules {
                rules: self.registry.lock().await.settling_rules,
            }),
            Request::SetSettlingRules { rules } => self.set_settling_rules(rules).await,
            Request::LinkPullRequest { session, link } => {
                self.link_pull_request(SessionId(session), link).await
            }
            Request::SetNativeUi { enabled } => {
                self.registry.lock().await.native_ui = enabled;
                Ok(Reply::Ok)
            }
            Request::CloseForeground {
                session,
                pane,
                launch,
            } => {
                let _settling = self.settling.lock().await;
                self.close_foreground(SessionId(session), PaneId(pane), launch)
                    .await?;
                Ok(Reply::Ok)
            }
            Request::ForegroundInput {
                session,
                pane,
                launch,
                input,
            } => {
                let write = {
                    let r = self.registry.lock().await;
                    let id = PaneId(pane);
                    r.pane(session, Some(pane))?;
                    let p = r
                        .foregrounds
                        .get(&id)
                        .filter(|f| f.id() == launch)
                        .and_then(Foreground::terminal)
                        .ok_or_else(|| Fault::invalid(anyhow!("not the active terminal launch")))?;
                    p.write_owned(input.into_bytes(|| p.with_terminal(Terminal::modes)))
                };
                write.await?;
                self.registry
                    .lock()
                    .await
                    .note_activity(SessionId(session))?;
                Ok(Reply::Ok)
            }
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
                launch,
                text,
            } => {
                let result = self
                    .acp_control(session, pane, launch, Control::Prompt(text))
                    .await?;
                self.registry
                    .lock()
                    .await
                    .note_activity(SessionId(session))?;
                Ok(result)
            }
            Request::AnswerPermission {
                session,
                pane,
                request_key,
                option_id,
            } => {
                self.acp_control(
                    session,
                    pane,
                    None,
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
                self.acp_control(session, pane, None, Control::CancelTurn { turn_id })
                    .await
            }
            Request::SetModel {
                session,
                pane,
                launch,
                model_id,
            } => {
                self.acp_control(session, pane, launch, Control::SetModel { model_id })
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
                let _creating = self.creating.lock().await;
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
                r.fit_foregrounds(id)?;
                r.note_activity(id)?;
                Ok(Reply::Created {
                    session: r.info(id),
                })
            }
            Request::ClosePane { session, pane } => {
                self.close_pane(session, pane, PaneClose::Explicit).await
            }
            Request::CloseSplitPane {
                session,
                pane,
                launch,
            } => {
                self.close_pane(session, Some(pane), PaneClose::Split { launch })
                    .await
            }
            Request::Respawn { session, pane } => {
                let id = SessionId(session);
                {
                    let r = self.registry.lock().await;
                    if let Some(acp) = r.acp_sessions.get(&id) {
                        acp.target(pane)?;
                        drop(r);
                        return self.respawn_acp(id).await;
                    }
                }
                let _creating = self.creating.lock().await;
                let (target, command, cwd, tree, adapter) = {
                    let r = self.registry.lock().await;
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
                r.require_shell(target)?;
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
                r.note_activity(id)?;
                Ok(Reply::Ok)
            }
            Request::Kill { session } => {
                let _settling = self.settling.lock().await;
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
                    let (id, pane) = r.pane(session, pane)?;
                    r.require_shell(id)?;
                    let bytes = input.into_bytes(|| pane.with_terminal(Terminal::modes));
                    pane.write_owned(bytes)
                };
                write.await?;
                self.registry
                    .lock()
                    .await
                    .note_activity(SessionId(session))?;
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
                    let (_, pane) = r.display_terminal(session, Some(pane))?;
                    pane.write_tree_input(tree_id, node, &input)
                        .map_err(Fault::invalid)?
                };
                write.await?;
                self.registry
                    .lock()
                    .await
                    .note_activity(SessionId(session))?;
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
                r.fit_foregrounds(SessionId(session))?;
                Ok(Reply::Ok)
            }
            Request::Observe { run, observation } => {
                let mut r = self.registry.lock().await;
                let pane = r.agents.route(&run)?;
                r.agents.report(&run, observation)?;
                if let Some(event) = r.agents.last(pane) {
                    r.record_activity(SessionId(event.session));
                }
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
            | Request::LaunchHarness { .. }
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
            Ok(Some(Request::LaunchHarness {
                token,
                harness,
                executable,
                cwd,
                env,
            })) => {
                let command = Invocation {
                    harness,
                    executable,
                    cwd,
                    env,
                };
                return self
                    .launch_lease(token, command, &mut read, &mut write)
                    .await;
            }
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
                        | Request::CloseSplitPane { .. }
                        | Request::Resize { .. }
                        | Request::Respawn { .. }
                        | Request::SetSettled { .. }
                        | Request::UndoSettlement { .. }
                        | Request::SetPinned { .. }
                        | Request::SetAutoSettleDisabled { .. }
                        | Request::SetStopOnSettle { .. }
                        | Request::LinkPullRequest { .. }
                        | Request::SendMessage { .. }
                        | Request::HelperReport { .. }
                        | Request::Prompt { .. }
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
            .display_terminal(session, pane)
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
            .display_terminal(session, pane)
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
    run_inner(config, shutdown, None).await
}

pub(crate) async fn run_inner(
    config: Config,
    shutdown: impl Future<Output = io::Result<()>>,
    mut control: Option<crate::managed::ChildControl>,
) -> Result<()> {
    let empty = Sessions::with_scrollback_limit(config.scrollback_lines)?;
    let store = Store::open(&config.data_dir)?;
    store.check_socket_path(&config.socket_path)?;
    let mut registry = match store.load(|s: Snapshot| s.restore(config.scrollback_lines))? {
        Some(registry) => registry,
        None => Registry::from(empty),
    };
    registry.settling_rules = config.settling;
    let listener = transport::Listener::bind_daemon(&config.socket_path)
        .await
        .with_context(|| format!("listen on {}", config.socket_path.display()))?;
    let server = Arc::new(Server {
        identity: control.as_ref().map(|c| c.identity.clone()),
        intercept_harnesses: config.intercept_harnesses.join(" "),
        harnesses: config.harnesses,
        schedules: config.schedules.into(),
        config_path: config.config_path,
        ..Server::new(config.data_dir, config.socket_path, registry)
    });
    let writer = Writer::new(store);
    let scheduler = scheduler::Scheduler::start(Arc::clone(&server), Arc::clone(&writer)).await?;
    let (stop_settling, settling_tasks) = settlement::start(&server, &writer);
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
                Some(expected) = async {
                    match control.as_mut() {
                        Some(c) => c.requests.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // Drain in-flight launches first. Hold the registry from the
                    // comparison through cancellation: no new work can slip in.
                    let _creating = server.creating.lock().await;
                    let mut registry = server.registry.lock().await;
                    if registry.activity().fingerprint != expected {
                        crate::managed::ChildControl::reply(false)?;
                        continue;
                    }
                    registry.stopping = true;
                    clients.shutdown().await;
                    crate::managed::ChildControl::reply(true)?;
                    break Ok(());
                }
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
    let _ = stop_settling.send(());
    let result = result.and(settling_tasks.await.context("settlement tasks"));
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
