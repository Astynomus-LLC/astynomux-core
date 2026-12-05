//! One stdio primary, one addressed pane. Only normalized changes leave the
//! host boundary. Session discovery and agent state use the ordinary registry.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc};

use super::{
    Fault, Label, Outcome, Registry, Server, SessionRef, Worktree, launch, stream_changes,
};
use crate::acp::{Control, ControlError, Host, HostEvent};
use crate::conversation::{ConversationControls, ConversationUpdate, Transcript, TurnState};
use crate::protocol::{AcpAdapter, PaneMetadata, PaneMode, Reply, write_reply};
use crate::{CONTROL_SOCKET_ENV, PaneId, SESSION_ENV, SessionId, Size, agent, worktree};

#[derive(Clone)]
enum Change {
    Content(u64, Arc<ConversationUpdate>),
    Controls(Arc<ConversationControls>),
}

pub(super) struct AcpSession {
    pub metadata: PaneMetadata,
    pub size: Size,
    pub host: Option<Host>,
    pub transcript: Transcript,
    pub revision: u64,
    controls: Arc<ConversationControls>,
    changes: broadcast::Sender<Change>,
}

impl AcpSession {
    pub(super) fn new(
        metadata: PaneMetadata,
        size: Size,
        transcript: Transcript,
        host: Option<Host>,
    ) -> Self {
        Self {
            metadata,
            size,
            transcript,
            controls: Arc::new(
                host.as_ref()
                    .map(|h| h.initial_controls().clone())
                    .unwrap_or_else(|| ConversationControls {
                        permission_keys: Some(Vec::new()),
                        ..Default::default()
                    }),
            ),
            host,
            revision: 0,
            changes: broadcast::channel(256).0,
        }
    }

    pub(super) fn pane(&self) -> PaneId {
        PaneId(self.metadata.id)
    }

    pub(super) fn target(&self, pane: Option<u64>) -> Outcome<()> {
        if let Some(id) = pane
            && id != self.metadata.id
        {
            return Err(Fault::missing("pane", id));
        }
        Ok(())
    }

    pub(super) fn is_running(&self) -> bool {
        self.host.as_ref().is_some_and(Host::is_running)
    }

    pub(super) fn model(&self) -> Option<String> {
        let model = self.controls.model.as_ref()?;
        (self.is_running() && !model.current.is_empty()).then(|| model.current.clone())
    }

    pub(super) fn dismiss_permissions(&mut self) {
        let Some(host) = &self.host else {
            return;
        };
        host.dismiss_permissions();
        if self
            .controls
            .permission_keys
            .as_ref()
            .is_some_and(|keys| !keys.is_empty())
        {
            self.set_controls((*self.controls).clone());
        }
    }

    fn apply(&mut self, change: ConversationUpdate) {
        self.transcript
            .apply(&change)
            .expect("ordered, normalized host change");
        self.revision += 1;
        if self.changes.receiver_count() != 0 {
            let _ = self
                .changes
                .send(Change::Content(self.revision, Arc::new(change)));
        }
    }

    fn set_controls(&mut self, mut controls: ConversationControls) {
        if let Some(keys) = &mut controls.permission_keys {
            if let Some(host) = &self.host {
                host.retain_live_permissions(keys);
            }
            if keys.is_empty() && controls.turn == TurnState::AwaitingPermission {
                controls.turn = TurnState::Ready;
            }
        }
        if *self.controls != controls {
            self.controls = Arc::new(controls);
            let _ = self.changes.send(Change::Controls(self.controls.clone()));
        }
    }
}

impl Registry {
    fn conversation(&self, session: u64, pane: Option<u64>) -> Outcome<&AcpSession> {
        match self.session(session)? {
            SessionRef::Acp(s) => {
                s.target(pane)?;
                Ok(s)
            }
            SessionRef::Terminal(s) => {
                let id = pane.map_or_else(|| s.focused(), PaneId);
                if s.pane(id).is_none() {
                    return Err(Fault::missing("pane", id.0));
                }
                self.foregrounds
                    .get(&id)
                    .and_then(super::Foreground::conversation)
                    .ok_or_else(|| {
                        Fault::invalid(anyhow!("operation requires a conversation pane"))
                    })
            }
        }
    }

    pub(super) fn apply_acp_event(&mut self, id: SessionId, pane: PaneId, event: HostEvent) {
        let session = self
            .acp_sessions
            .get_mut(&id)
            .or_else(|| {
                self.foregrounds
                    .get_mut(&pane)
                    .and_then(super::Foreground::conversation_mut)
            })
            .expect("current ACP generation");
        let active = !event.changes.is_empty()
            || (matches!(
                session.controls.turn,
                TurnState::Running { .. } | TurnState::Cancelling { .. }
            ) && event.controls.as_ref().is_some_and(|controls| {
                !matches!(
                    controls.turn,
                    TurnState::Running { .. } | TurnState::Cancelling { .. }
                )
            }));
        for change in event.changes {
            session.apply(change);
        }
        if let Some(controls) = event.controls {
            session.set_controls(controls);
        }
        let needs_input = session
            .controls
            .permission_keys
            .as_ref()
            .is_some_and(|keys| !keys.is_empty());
        if let Some(observation) = event.observation {
            self.agents.publish_acp(pane, observation);
        }
        if needs_input {
            // If a new approval arrived as the session was settling, do not
            // strand it behind the Settled header.
            if let Err(e) = self.note_activity(id) {
                eprintln!("reactivate session {} for approval: {e:#}", id.0);
            }
        } else if active {
            self.record_activity(id);
        }
        // Publish before acknowledging the control, including on a fresh subscription.
        if let Some(applied) = event.applied {
            let _ = applied.send(());
        }
    }
}

impl Server {
    async fn open_acp(
        &self,
        id: SessionId,
        metadata: &PaneMetadata,
        tree: Option<&Worktree>,
    ) -> Result<(Host, mpsc::Receiver<HostEvent>)> {
        let mut command = Command::new(&metadata.command[0]);
        command
            .args(&metadata.command[1..])
            .current_dir(&metadata.cwd)
            .env(SESSION_ENV, id.0.to_string())
            .env(CONTROL_SOCKET_ENV, &self.socket_path);
        for key in [agent::ADAPTER_ENV, agent::RUN_ENV, agent::SOCKET_ENV] {
            command.env_remove(key);
        }
        if let Some(tree) = tree {
            anyhow::ensure!(
                !tree.removed,
                "this session's worktree was cleaned up; its branch and history remain"
            );
            worktree::configure_child(&tree.path, &tree.branch, |key| {
                command.env_remove(key);
            })
            .await?;
        }
        Host::open(command, &metadata.cwd, metadata.acp_adapter)
            .await
            .with_context(|| format!("open ACP agent in {}", metadata.cwd.display()))
    }

    pub(super) async fn create_acp(
        self: &Arc<Self>,
        name: String,
        cwd: Option<PathBuf>,
        repo: Option<PathBuf>,
        mut command: Vec<String>,
        acp_adapter: Option<AcpAdapter>,
    ) -> Outcome<Reply> {
        let root = match (&cwd, &repo) {
            (Some(path), None) | (None, Some(path)) => path,
            _ => {
                return Err(Fault::invalid(anyhow!(
                    "create_acp requires exactly one workspace: cwd or repo"
                )));
            }
        };
        launch::validate_path(root).map_err(Fault::invalid)?;
        launch::validate_argv(&command).map_err(Fault::invalid)?;
        if command.is_empty() {
            command = match acp_adapter {
                Some(adapter) => vec![adapter.program().into()],
                None => vec!["omp".into(), "acp".into(), "--offline".into()],
            };
        }
        let _creating = self.creating.lock().await;
        self.check_name(&name).await?;
        let tree = self.checkout(&name, repo).await?;
        let cwd = cwd.unwrap_or_else(|| tree.as_ref().unwrap().path.clone());
        let (id, pane) = self.registry.lock().await.sessions.allocate_pair()?;
        let created_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("daemon clock")?
            .as_millis()
            .try_into()
            .context("creation time")?;
        let metadata = PaneMetadata {
            id: pane.0,
            mode: PaneMode::Acp,
            tsp: false,
            command,
            cwd,
            created_at_ms,
            default_shell: false,
            adapter: None,
            acp_adapter,
        };
        let (host, events) = self.open_acp(id, &metadata, tree.as_ref()).await?;
        let mut r = self.registry.lock().await;
        r.labels.insert(
            id,
            Label {
                name,
                worktree: tree,
                created_at_ms,
                helper: None,
                settlement: Default::default(),
            },
        );
        self.install_acp(
            &mut r,
            id,
            AcpSession::new(metadata, Size::default(), Transcript::default(), Some(host)),
            events,
        );
        Ok(Reply::Created {
            session: r.info(id),
        })
    }

    pub(super) async fn respawn_acp(self: &Arc<Self>, id: SessionId) -> Outcome<Reply> {
        let _creating = self.creating.lock().await;
        let (metadata, tree) = {
            let r = self.registry.lock().await;
            let s = r.conversation(id.0, None)?;
            if s.is_running() {
                return Err(Fault {
                    code: "conflict",
                    cause: anyhow!("ACP agent is running"),
                });
            }
            (s.metadata.clone(), r.labels[&id].worktree.clone())
        };
        let (host, events) = self.open_acp(id, &metadata, tree.as_ref()).await?;
        let mut r = self.registry.lock().await;
        let size = r.conversation(id.0, None)?.size;
        self.install_acp(
            &mut r,
            id,
            AcpSession::new(metadata, size, Transcript::default(), Some(host)),
            events,
        );
        r.note_activity(id)?;
        Ok(Reply::Ok)
    }

    fn install_acp(
        self: &Arc<Self>,
        r: &mut Registry,
        id: SessionId,
        session: AcpSession,
        mut events: mpsc::Receiver<HostEvent>,
    ) {
        let pane = session.pane();
        r.acp_sessions.insert(id, session); // Ends subscribers of any old generation.
        r.topology += 1;
        let generation = r.topology;
        r.agents
            .install(id, pane, Some("acp".into()), None, generation);
        let server = Arc::downgrade(self);
        r.agents.observe_with(
            pane,
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    let Some(server) = server.upgrade() else {
                        break;
                    };
                    let mut r = server.registry.lock().await;
                    if !r.agents.current(pane, generation) {
                        break;
                    }
                    r.apply_acp_event(id, pane, event);
                }
            }),
        );
    }

    pub(super) async fn acp_control(
        &self,
        session: u64,
        pane: Option<u64>,
        launch: Option<u64>,
        control: Control,
    ) -> Outcome<Reply> {
        if matches!(&control, Control::Prompt(text) if text.trim().is_empty() || text.contains('\0'))
        {
            return Err(Fault::invalid(anyhow!(
                "prompt must be nonblank text without NUL"
            )));
        }
        let send = {
            let r = self.registry.lock().await;
            if let Some(launch) = launch {
                let (pane, _) = r.pane(session, pane)?;
                if !r.foregrounds.get(&pane).is_some_and(|f| f.id() == launch) {
                    return Err(Fault::invalid(anyhow!("not the active foreground launch")));
                }
            }
            let host = r
                .conversation(session, pane)?
                .host
                .as_ref()
                .filter(|h| h.is_running())
                .ok_or_else(|| Fault::invalid(anyhow!("no live ACP agent; respawn first")))?;
            host.control(control)
        };
        match send.await {
            Ok(()) => Ok(Reply::Ok),
            Err(ControlError::Conflict(reason)) => Err(Fault {
                code: "conflict",
                cause: anyhow!(reason),
            }),
            Err(ControlError::Invalid(reason)) => Err(Fault::invalid(anyhow!(reason))),
            Err(ControlError::Failed(e)) => Err(e.into()),
        }
    }

    pub(super) async fn conversation(
        &self,
        session: u64,
        pane: Option<u64>,
        controls: bool,
        read: &mut (impl AsyncBufRead + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()> {
        let cut = self
            .registry
            .lock()
            .await
            .conversation(session, pane)
            .map(|s| {
                let pane = s.metadata.id;
                (
                    pane,
                    Reply::ConversationSnapshot {
                        session,
                        pane,
                        revision: s.revision,
                        items: s.transcript.snapshot(),
                        controls: controls.then(|| s.controls.clone()),
                    },
                    s.changes.subscribe(),
                )
            });
        let (pane, snapshot, changes) = match cut {
            Ok(cut) => cut,
            Err(e) => return write_reply(write, &e.into()).await,
        };
        stream_changes(
            read,
            write,
            snapshot,
            changes,
            |event| match event {
                Change::Content(revision, change) => Some(Reply::ConversationUpdate {
                    session,
                    pane,
                    revision,
                    change,
                }),
                Change::Controls(state) => controls.then_some(Reply::ConversationControls {
                    session,
                    pane,
                    controls: state,
                }),
            },
            Some(Reply::Ended),
        )
        .await
    }
}
