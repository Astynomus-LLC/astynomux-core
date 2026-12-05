//! One ACP v1 stdio connection and one session per owned process. Only the
//! actor knows its wire session/request IDs. A prompt acknowledges delivery to
//! stdin; the independently owned turn permit lives until the correlated reply.

mod adapters;
mod control;
mod fs;
mod models;
mod normalize;
mod rpc;

use std::{
    collections::HashSet,
    future::Future,
    io,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader},
    process::{Child, Command},
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::{JoinHandle, spawn_blocking},
    time::{Instant, timeout, timeout_at},
};

use crate::{
    action_key,
    agent::{AgentState, Observation},
    conversation::{ConversationControls, ConversationUpdate, TurnState},
    protocol::AcpAdapter,
};
use control::PendingPermission;
use models::Models;
use normalize::Normalizer;
use rpc::{Id, Message, Wire};

const STARTUP_LIMIT: Duration = Duration::from_secs(30);
const EXIT_GRACE: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct HostEvent {
    pub changes: Vec<ConversationUpdate>,
    pub observation: Option<Observation>,
    pub controls: Option<ConversationControls>,
    /// Completed by the registry after it publishes this cut.
    pub applied: Option<oneshot::Sender<()>>,
}

#[derive(Debug)]
pub(crate) enum ControlError {
    Conflict(&'static str),
    Invalid(&'static str),
    Failed(anyhow::Error),
}

pub(crate) enum Control {
    Prompt(String),
    AnswerPermission { request_key: u64, option_id: String },
    CancelTurn { turn_id: u64 },
    SetModel { model_id: String },
}

type Ack = oneshot::Sender<Result<(), ControlError>>;

struct Envelope {
    command: Control,
    ack: Ack,
    permit: Option<OwnedSemaphorePermit>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SettlementStatus {
    pub working: bool,
    pub pending: bool,
}

#[derive(Default)]
struct Live {
    permission_keys: Vec<u64>,
    standalone_tools: HashSet<String>,
    handling_request: bool,
}

pub(crate) struct Host {
    commands: mpsc::Sender<Envelope>,
    initial: ConversationControls,
    permit: Arc<Semaphore>,
    live: Arc<Mutex<Live>>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<()>>,
}

impl Host {
    pub(crate) async fn open(
        mut command: Command,
        cwd: &Path,
        adapter: Option<AcpAdapter>,
    ) -> Result<(Self, mpsc::Receiver<HostEvent>)> {
        let deadline = Instant::now() + STARTUP_LIMIT;
        let cwd_str = cwd
            .to_str()
            .context("ACP requires a UTF-8 workspace path")?;
        let path = cwd.to_path_buf();
        let root = timeout_at(deadline, spawn_blocking(move || fs::Root::open(path)))
            .await
            .context("ACP startup timed out")???;
        let root = Arc::new(root);
        let bridge = adapter.map(|kind| adapters::Bridge::new(kind, &mut command, root.clone()));
        let mut child = command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("spawning ACP agent")?;
        let mut wire = Wire::new(
            BufReader::new(child.stdout.take().unwrap()),
            child.stdin.take().unwrap(),
        );
        wire.set_bridge(bridge);
        let mut process = Process {
            child: Some(child),
            runtime: Handle::current(),
        };
        let startup = timeout_at(deadline, wire.handshake(cwd_str))
            .await
            .context("ACP startup timed out")
            .and_then(|r| r);
        let (session, models) = match startup {
            Ok(session) => session,
            Err(error) => {
                process.terminate().await?;
                return Err(error);
            }
        };
        let (actor, updates) = Actor::new(session, models, root, cwd);
        Ok((Self::serve(process, wire, actor), updates))
    }

    fn serve(
        process: Process,
        wire: Wire<
            impl AsyncBufRead + Unpin + Send + 'static,
            impl AsyncWrite + Unpin + Send + 'static,
        >,
        actor: Actor,
    ) -> Self {
        let (commands, inbox) = mpsc::channel(1);
        let initial = actor.controls();
        let (stop, stopped) = oneshot::channel();
        let live = actor.live.clone();
        let task = tokio::spawn(supervise(process, wire, actor, inbox, stopped));
        Self {
            commands,
            initial,
            permit: Arc::new(Semaphore::new(1)),
            live,
            stop,
            task,
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        // Do not admit respawn while the old primary is being reaped or a
        // host file operation is still finishing in its workspace.
        !self.task.is_finished()
    }

    pub(crate) fn settlement_status(&self) -> SettlementStatus {
        if !self.is_running() {
            return SettlementStatus::default();
        }
        let live = self.live.lock().unwrap();
        SettlementStatus {
            working: self.permit.available_permits() == 0
                || live.handling_request
                || !live.standalone_tools.is_empty(),
            pending: !live.permission_keys.is_empty(),
        }
    }

    /// Revoke local authority immediately, even if the actor is blocked on
    /// I/O or publishing an older cut. This never writes to the agent.
    pub(crate) fn dismiss_permissions(&self) -> bool {
        let mut live = self.live.lock().unwrap();
        let dismissed = !live.permission_keys.is_empty();
        live.permission_keys.clear();
        dismissed
    }

    pub(crate) fn retain_live_permissions(&self, keys: &mut Vec<u64>) {
        if !keys.is_empty() {
            let live = self.live.lock().unwrap();
            keys.retain(|key| live.permission_keys.contains(key));
        }
    }

    pub(crate) fn initial_controls(&self) -> &ConversationControls {
        &self.initial
    }

    pub(crate) fn control(
        &self,
        command: Control,
    ) -> impl Future<Output = Result<(), ControlError>> + Send + use<> {
        let sender = self.commands.clone();
        // Reserve now, while the registry still orders local submissions. A
        // second prompt or model switch must not wait for the first to finish.
        let reservation = matches!(&command, Control::Prompt(_) | Control::SetModel { .. })
            .then(|| self.permit.clone().try_acquire_owned())
            .transpose()
            .map_err(|_| ControlError::Conflict("an ACP request is already in flight"));
        async move {
            let closed = || ControlError::Failed(anyhow!("ACP connection is closed"));
            if sender.is_closed() {
                return Err(closed());
            }
            let permit = reservation?;
            let (ack, received) = oneshot::channel();
            sender
                .send(Envelope {
                    command,
                    ack,
                    permit,
                })
                .await
                .map_err(|_| closed())?;
            received.await.map_err(|_| closed())?
        }
    }

    pub(crate) async fn close(self) -> Result<()> {
        // Out of band: never queue shutdown behind a pending RPC, a full pipe,
        // or downstream event backpressure. Dropping Host also closes `stop`.
        let _ = self.stop.send(());
        self.task.await?
    }
}

/// Includes the window while an open future is still handshaking, before a
/// Host exists. Dropping that future must not orphan a long-lived agent.
struct Process {
    child: Option<Child>,
    runtime: Handle,
}

impl Process {
    async fn terminate(&mut self) -> Result<()> {
        let child = self.child.as_mut().unwrap();
        if child.try_wait()?.is_none() {
            if let Err(error) = child.start_kill()
                && child.try_wait()?.is_none()
            {
                return Err(error.into());
            }
            child.wait().await?;
        }
        self.child.take();
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            self.runtime.spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

struct InFlight {
    id: u64,
    _permit: OwnedSemaphorePermit,
    kind: RequestKind,
}

enum RequestKind {
    Prompt,
    Model {
        legacy: bool,
        requested: String,
        previous: TurnState,
        ack: Ack,
    },
}

struct Actor {
    session: String,
    root: Arc<fs::Root>,
    normalizer: Normalizer,
    turn: TurnState,
    in_flight: Option<InFlight>,
    models: Models,
    next_id: u64,
    permissions: Vec<PendingPermission>,
    live: Arc<Mutex<Live>>,
    fs_worker: Option<JoinHandle<Result<fs::Reply>>>,
    events: mpsc::Sender<HostEvent>,
}

async fn supervise(
    mut process: Process,
    mut wire: Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
    mut actor: Actor,
    mut inbox: mpsc::Receiver<Envelope>,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    // Wait on the process as well as stdout: a grandchild may inherit the
    // pipe. When the direct child exits, drain final *complete* records first.
    let (run, status) = {
        let run = actor.run(&mut wire, &mut inbox);
        tokio::pin!(run);
        tokio::select! {
            biased;
            _ = &mut stop => (None, None),
            result = &mut run => (Some(result), None),
            status = process.child.as_mut().unwrap().wait() => {
                let end = tokio::select! {
                    biased;
                    _ = &mut stop => None,
                    drain = timeout(EXIT_GRACE, &mut run) => Some(drain.context("ACP stdout did not close after exit").and_then(|r| r)),
                };
                (end, Some(status))
            }
        }
    };
    drop(inbox);
    drop(wire);
    // EOF at a record boundary can precede the wait notification. A successful
    // exit while idle preserves the last real observation (including Done).
    let report_failure = match run {
        None => None,
        Some(Err(_)) => Some(true),
        Some(Ok(())) => match status {
            Some(result) => Some(!result.is_ok_and(|s| s.success())),
            None => tokio::select! {
                _ = &mut stop => None,
                result = timeout(EXIT_GRACE, process.child.as_mut().unwrap().wait()) =>
                    Some(!matches!(result, Ok(Ok(status)) if status.success())),
            },
        },
    };
    let reaped = process.terminate().await;
    // A bounded regular-file operation already handed to the blocking pool may
    // be finishing. Never return from close with our own file write in flight.
    if let Some(worker) = actor.fs_worker.take() {
        let _ = worker.await;
    }
    if let Some(failed) = report_failure {
        actor.turn = TurnState::Stopped;
        actor.live().permission_keys.clear();
        let event = HostEvent {
            observation: failed
                .then(|| Observation::reason(AgentState::Error, "ACP connection failed")),
            ..actor.controls_event()
        };
        tokio::select! {
            _ = &mut stop => {},
            _ = actor.emit(event) => {},
        }
    }
    reaped
}

impl Actor {
    fn new(
        session: String,
        models: Models,
        root: impl Into<Arc<fs::Root>>,
        cwd: &Path,
    ) -> (Self, mpsc::Receiver<HostEvent>) {
        let (events, updates) = mpsc::channel(16);
        let actor = Self {
            session,
            root: root.into(),
            normalizer: Normalizer::new(cwd.to_owned()),
            turn: TurnState::Ready,
            in_flight: None,
            models,
            next_id: 2,
            permissions: Vec::new(),
            live: Arc::default(),
            fs_worker: None,
            events,
        };
        (actor, updates)
    }

    fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap()
    }

    fn has_permissions(&self) -> bool {
        !self.live().permission_keys.is_empty()
    }

    fn controls(&self) -> ConversationControls {
        let live = self.live();
        ConversationControls {
            turn: match self.turn {
                TurnState::Ready | TurnState::Interrupted if !live.permission_keys.is_empty() => {
                    TurnState::AwaitingPermission
                }
                turn => turn,
            },
            model: self.models.offer.as_ref().map(|o| o.state.clone()),
            permission_keys: Some(live.permission_keys.clone()),
        }
    }

    fn controls_event(&self) -> HostEvent {
        HostEvent {
            controls: Some(self.controls()),
            ..HostEvent::default()
        }
    }

    async fn commit(&self, mut event: HostEvent) -> Result<()> {
        let (applied, received) = oneshot::channel();
        event.applied = Some(applied);
        self.emit(event).await?;
        received.await.context("ACP event was not applied")
    }

    async fn emit(&self, event: HostEvent) -> Result<()> {
        if !event.changes.is_empty()
            || event.observation.is_some()
            || event.controls.is_some()
            || event.applied.is_some()
        {
            self.events
                .send(event)
                .await
                .map_err(|_| anyhow!("ACP event receiver closed"))?;
        }
        Ok(())
    }

    async fn run(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        inbox: &mut mpsc::Receiver<Envelope>,
    ) -> Result<()> {
        self.emit(HostEvent {
            observation: Some(Observation::reason(
                AgentState::WaitingForInput,
                "ready for a prompt",
            )),
            ..HostEvent::default()
        })
        .await?;
        loop {
            // Drain all effects of one native record before accepting another
            // control (e.g. withdrawal followed by native turn completion).
            if let Some(message) = wire.queued() {
                self.receive(wire, message).await?;
                continue;
            }
            tokio::select! {
                command = inbox.recv() => {
                    let Some(command) = command else { return Ok(()); };
                    self.handle(wire, command).await?;
                }
                record = wire.read_record() => match record? {
                    Some(record) => if let Some(message) = wire.decode(record).await? {
                        self.receive(wire, message).await?;
                    },
                    None => {
                        ensure!(self.in_flight.is_none() && !self.has_permissions(), "agent exited during ACP request");
                        return Ok(());
                    }
                },
            }
        }
    }

    fn next_request_id(&mut self) -> Result<u64> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).context("ACP request ids exhausted")?;
        Ok(id)
    }

    async fn send_prompt(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        text: String,
        permit: OwnedSemaphorePermit,
        ack: Ack,
    ) -> Result<()> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Params<'a> {
            session_id: &'a str,
            prompt: [Text<'a>; 1],
        }
        #[derive(Serialize)]
        struct Text<'a> {
            r#type: &'static str,
            text: &'a str,
        }
        let id = self.next_request_id()?;
        let turn_id = action_key()?;
        let params = Params {
            session_id: &self.session,
            prompt: [Text {
                r#type: "text",
                text: &text,
            }],
        };
        if let Err(error) = wire.call(Some(id), "session/prompt", params).await {
            let _ = ack.send(Err(ControlError::Failed(error)));
            bail!("could not write ACP prompt");
        }
        self.turn = TurnState::Running { turn_id };
        self.in_flight = Some(InFlight {
            id,
            _permit: permit,
            kind: RequestKind::Prompt,
        });
        let changes = self.normalizer.start_turn(text);
        self.commit(HostEvent {
            changes,
            observation: Some(Observation::new(AgentState::Working)),
            ..self.controls_event()
        })
        .await?;
        let _ = ack.send(Ok(())); // A disconnected caller does not end the turn.
        Ok(())
    }

    async fn receive(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        message: Message,
    ) -> Result<()> {
        match message {
            Message::Withdraw(id) => self.withdraw(&id).await,
            Message::Response { id, outcome } => self.response(wire, id, outcome).await,
            Message::Call {
                method,
                id: None,
                mut params,
            } if method == "session/update" => {
                ensure!(
                    params.get("sessionId").and_then(Value::as_str) == Some(self.session.as_str()),
                    "invalid ACP update session"
                );
                let mut update = params
                    .get_mut("update")
                    .context("missing session update")?
                    .take();
                if update["sessionUpdate"] == "config_option_update" {
                    let previous = self.controls().model;
                    self.models.update_config(&mut update)?;
                    if previous != self.controls().model {
                        self.emit(self.controls_event()).await?;
                    }
                    return Ok(());
                }
                // Ongoing execution is direct evidence of work, even between
                // prompts. Parallel tools never imply a dialog was answered.
                let tool = matches!(
                    update["sessionUpdate"].as_str(),
                    Some("tool_call" | "tool_call_update")
                );
                let status = update["status"].as_str();
                if tool && let Some(id) = update["toolCallId"].as_str() {
                    match status {
                        Some("pending" | "in_progress")
                            if !matches!(
                                self.in_flight.as_ref().map(|f| &f.kind),
                                Some(RequestKind::Prompt)
                            ) =>
                        {
                            let mut live = self.live();
                            if !live.standalone_tools.contains(id) {
                                live.standalone_tools.insert(id.to_owned());
                            }
                        }
                        Some("completed" | "failed") => {
                            self.live().standalone_tools.remove(id);
                        }
                        _ => {}
                    }
                }
                let working = tool
                    && status == Some("in_progress")
                    && !self.has_permissions()
                    && !matches!(self.turn, TurnState::Cancelling { .. });
                let changes = self.normalizer.update(update)?;
                self.emit(HostEvent {
                    changes,
                    observation: working.then(|| Observation::new(AgentState::Working)),
                    ..HostEvent::default()
                })
                .await
            }
            Message::Call { id: None, .. } => Ok(()),
            Message::Call {
                method,
                id: Some(id),
                params,
            } => {
                ensure!(!self.awaiting(&id), "duplicate live agent request id");
                if !matches!(
                    method.as_str(),
                    "session/request_permission" | "fs/read_text_file" | "fs/write_text_file"
                ) {
                    return wire.error(&id, -32601, "Method not found").await;
                }
                match params.get("sessionId").and_then(Value::as_str) {
                    None => return wire.error(&id, -32602, "Expected sessionId").await,
                    Some(session) if session != self.session => {
                        return wire.error(&id, -32002, "Unknown session").await;
                    }
                    Some(_) => {}
                }
                if method == "session/request_permission" {
                    return self.permission(wire, id, params).await;
                }
                let parsed = if method == "fs/read_text_file" {
                    serde_json::from_value(params).map(fs::Request::Read)
                } else {
                    serde_json::from_value(params).map(fs::Request::Write)
                };
                let Ok(request) = parsed else {
                    return wire.error(&id, -32602, "Invalid file parameters").await;
                };
                self.live().handling_request = true;
                let result = self.file_request(wire, &id, request).await;
                self.live().handling_request = false;
                result
            }
        }
    }

    async fn file_request(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        id: &Id,
        request: fs::Request,
    ) -> Result<()> {
        let root = self.root.clone();
        let worker = self
            .fs_worker
            .insert(spawn_blocking(move || root.handle(request)));
        let result = worker.await;
        self.fs_worker.take();
        match result? {
            Ok(fs::Reply::Content(content)) => {
                #[derive(Serialize)]
                struct ReadResult {
                    content: String,
                }
                wire.result(id, ReadResult { content }).await
            }
            Ok(fs::Reply::Written {
                path,
                before,
                after,
            }) => {
                let changes = self.normalizer.wrote_file(path, before, after);
                self.emit(HostEvent {
                    changes,
                    ..HostEvent::default()
                })
                .await?;
                wire.result(id, serde_json::json!({})).await
            }
            Err(error) => {
                let code = match error.downcast_ref::<io::Error>().map(io::Error::kind) {
                    Some(io::ErrorKind::NotFound) => -32002,
                    Some(
                        io::ErrorKind::StorageFull
                        | io::ErrorKind::WriteZero
                        | io::ErrorKind::Other,
                    ) => -32603,
                    _ => -32602,
                };
                wire.error(id, code, &error.to_string()).await
            }
        }
    }
}

fn turn_result(outcome: Result<Value, rpc::Error>) -> Result<(TurnState, Observation)> {
    use AgentState::{Blocked, Done, Error, WaitingForInput};
    let interrupted = || {
        (
            TurnState::Interrupted,
            Observation::reason(WaitingForInput, "turn cancelled"),
        )
    };
    let observed = match outcome {
        Err(error) => match error.code {
            -32000 => Observation::reason(Blocked, "authentication required"),
            -32800 => return Ok(interrupted()),
            _ => Observation::reason(Error, "agent rejected prompt"),
        },
        Ok(result) => match result.get("stopReason").and_then(Value::as_str) {
            Some("end_turn") => Observation::new(Done),
            Some("max_tokens") => Observation::reason(Blocked, "token limit reached"),
            Some("max_turn_requests") => Observation::reason(Blocked, "turn request limit reached"),
            Some("refusal") => Observation::reason(Blocked, "agent refused to continue"),
            Some("cancelled") => return Ok(interrupted()),
            _ => bail!("invalid ACP prompt stop reason"),
        },
    };
    Ok((TurnState::Ready, observed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn foreign_sessions_cannot_write_and_unsupported_requests_get_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut actor, _events) = Actor::new(
            "local".into(),
            Models::default(),
            fs::Root::open(dir.path().into())?,
            dir.path(),
        );
        let path = dir.path().join("denied");
        let mut replies = Vec::new();
        let mut wire = Wire::new(tokio::io::empty(), &mut replies);
        for (id, method) in [
            (Id::Text("01".into()), "fs/write_text_file"),
            (Id::Number((-1).into()), "terminal/create"),
        ] {
            actor
                .receive(
                    &mut wire,
                    Message::Call {
                        id: Some(id),
                        method: method.into(),
                        params: json!({"sessionId":"other","path":path,"content":"no"}),
                    },
                )
                .await?;
        }
        assert!(!path.try_exists()?);
        let replies: Vec<Value> = serde_json::Deserializer::from_slice(&replies)
            .into_iter()
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(replies[0]["id"], "01");
        assert_eq!(replies[0]["error"]["code"], -32002);
        assert_eq!(replies[1]["id"], -1);
        assert_eq!(replies[1]["error"]["code"], -32601);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn disconnect_during_blocked_write_stays_busy_and_close_reaps() -> Result<()> {
        use nix::{
            errno::Errno,
            sys::wait::{WaitPidFlag, waitpid},
            unistd::Pid,
        };
        use tokio::io::{AsyncReadExt, duplex, split};
        let dir = tempfile::tempdir()?;
        let (actor, _events) = Actor::new(
            "local".into(),
            Models::default(),
            fs::Root::open(dir.path().into())?,
            dir.path(),
        );
        let child = Command::new("sleep").arg("30").kill_on_drop(true).spawn()?;
        let pid = Pid::from_raw(child.id().unwrap() as i32);
        let process = Process {
            child: Some(child),
            runtime: Handle::current(),
        };
        let (client, mut peer) = duplex(64);
        let (rx, tx) = split(client);
        let host = Host::serve(process, Wire::new(BufReader::new(rx), tx), actor);
        let first = tokio::spawn(host.control(Control::Prompt("x".repeat(4096))));
        // A positive barrier: serialization is already writing, and the
        // entire request cannot fit until `peer` reads more.
        timeout(Duration::from_secs(2), peer.read_u8()).await??;
        first.abort();
        assert!(matches!(
            host.control(Control::Prompt("overlap".into())).await,
            Err(ControlError::Conflict(_))
        ));
        timeout(Duration::from_secs(2), host.close()).await??;
        assert_eq!(waitpid(pid, Some(WaitPidFlag::WNOHANG)), Err(Errno::ECHILD));
        Ok(())
    }

    #[test]
    fn turn_failures_are_not_successful_completions_or_content_leaks() -> Result<()> {
        let (_, error) = turn_result(Err(rpc::Error {
            code: -32603,
            message: "secret prompt text".into(),
        }))?;
        assert_eq!(error.state, AgentState::Error);
        assert!(!error.detail.unwrap().contains("secret"));
        assert_eq!(
            turn_result(Ok(json!({"stopReason":"max_tokens"})))?.1.state,
            AgentState::Blocked
        );
        assert!(turn_result(Ok(json!({}))).is_err());
        Ok(())
    }
}
