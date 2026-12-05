//! The shell's foreground helper owns one launch lease. A desktop subscription
//! never owns it. The PTY primary, durable recipe and split leaf stay in place.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use super::{AcpSession, Fault, Outcome, Registry, Server, launch};
use crate::acp::{Host, HostEvent};
use crate::protocol::{
    AcpAdapter, ForegroundInfo, PaneMetadata, PaneMode, Reply, read_request, write_reply,
};
use crate::{
    CommandBuilder, Pane, PaneId, SessionId, Size, Terminal, action_key, agent, intercept,
};

#[derive(Clone, Copy)]
enum Engine {
    Acp(Option<AcpAdapter>, &'static [&'static str]),
    Tsp,
}

pub(crate) struct Route {
    pub(crate) name: &'static str,
    engine: Engine,
}

pub(crate) const ROUTES: &[Route] = &[
    Route {
        name: "claude",
        engine: Engine::Acp(Some(AcpAdapter::Claude), &[]),
    },
    Route {
        name: "codex",
        engine: Engine::Acp(Some(AcpAdapter::Codex), &[]),
    },
    Route {
        name: "gemini",
        engine: Engine::Acp(None, &["--acp"]),
    },
    Route {
        name: "opencode",
        engine: Engine::Acp(None, &["acp"]),
    },
    Route {
        name: "omp",
        engine: Engine::Tsp,
    },
];

pub(super) struct Invocation {
    pub harness: String,
    pub executable: PathBuf,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Copy)]
struct Address {
    session: SessionId,
    pane: PaneId,
    launch: u64,
}

enum Surface {
    Acp(AcpSession),
    Tsp(Pane),
}

pub(super) struct Foreground {
    info: ForegroundInfo,
    // Reserved while starting; never expose a conversation before session/new.
    surface: Option<Surface>,
    released: oneshot::Sender<()>,
}

impl Foreground {
    pub(super) fn id(&self) -> u64 {
        self.info.id
    }

    pub(super) fn cwd(&self) -> &Path {
        &self.info.cwd
    }

    pub(super) fn blocks_auto_settle(&self) -> bool {
        match &self.surface {
            // A terminal foreground remains a running command through the
            // release barrier, regardless of its last reported TSP activity.
            None | Some(Surface::Tsp(_)) => true,
            Some(Surface::Acp(session)) => session.host.as_ref().is_some_and(|host| {
                let status = host.settlement_status();
                status.working || status.pending
            }),
        }
    }

    pub(super) fn visible(&self) -> Option<ForegroundInfo> {
        self.surface.as_ref().map(|_| self.info.clone())
    }

    pub(super) fn presentation(&self) -> (bool, Option<String>) {
        match &self.surface {
            Some(Surface::Acp(s)) => (false, s.model()),
            Some(Surface::Tsp(p)) => p.presentation(),
            None => (false, None),
        }
    }

    pub(super) fn conversation(&self) -> Option<&AcpSession> {
        match &self.surface {
            Some(Surface::Acp(s)) => Some(s),
            _ => None,
        }
    }

    pub(super) fn conversation_mut(&mut self) -> Option<&mut AcpSession> {
        match &mut self.surface {
            Some(Surface::Acp(s)) => Some(s),
            _ => None,
        }
    }

    pub(super) fn terminal(&self) -> Option<&Pane> {
        match &self.surface {
            Some(Surface::Tsp(p)) => Some(p),
            _ => None,
        }
    }

    pub(super) async fn close(self) -> Result<()> {
        let result = match self.surface {
            Some(Surface::Acp(s)) => s.host.expect("live launch").close().await,
            Some(Surface::Tsp(p)) => p.close().await,
            None => Ok(()),
        };
        // The shell may run the next command only after its child is reaped.
        let _ = self.released.send(());
        result
    }
}

impl Registry {
    fn shell(&self, token: &str) -> Outcome<(SessionId, PaneId, &Pane)> {
        let found = token.split_once(':').and_then(|(session, _)| {
            let id = SessionId(session.parse().ok()?);
            let s = self.sessions.get(id)?;
            s.rectangles().iter().find_map(|&(key, _)| {
                let p = s.pane(key)?;
                (p.shell_token() == Some(token) && p.is_running()).then_some((id, key, p))
            })
        });
        found.ok_or_else(|| Fault::invalid(anyhow!("unknown or stopped shell generation")))
    }

    pub(super) fn require_shell(&self, pane: PaneId) -> Outcome<()> {
        if self.foregrounds.contains_key(&pane) {
            return Err(Fault {
                code: "conflict",
                cause: anyhow!(
                    "shell is waiting for a native foreground; address the launch instead"
                ),
            });
        }
        Ok(())
    }

    /// Existing subscriptions keep their original source. Opening a new one
    /// while omp is foreground selects its actual PTY, never synthetic rows.
    pub(super) fn display_terminal(
        &self,
        session: u64,
        pane: Option<u64>,
    ) -> Outcome<(PaneId, &Pane)> {
        let (id, shell) = self.pane(session, pane)?;
        Ok((
            id,
            self.foregrounds
                .get(&id)
                .and_then(Foreground::terminal)
                .unwrap_or(shell),
        ))
    }

    pub(super) fn fit_foregrounds(&self, session: SessionId) -> Result<()> {
        if !self.foregrounds.is_empty()
            && let Some(s) = self.sessions.get(session)
        {
            for &(id, rect) in s.rectangles() {
                if let Some(t) = self.foregrounds.get(&id).and_then(Foreground::terminal)
                    && t.is_running()
                {
                    t.resize(rect.size)?;
                }
            }
        }
        Ok(())
    }
}

impl Invocation {
    async fn spawn(
        mut self,
        route: &Route,
        address: Address,
        size: Size,
        history: usize,
    ) -> Result<(Surface, Option<mpsc::Receiver<HostEvent>>)> {
        launch::validate_path(&self.executable)?;
        launch::validate_path(&self.cwd)?;
        ensure!(
            self.env
                .iter()
                .all(|(k, v)| !k.is_empty() && !k.contains(['=', '\0']) && !v.contains('\0')),
            "invalid process environment"
        );
        // These are credentials for a particular shell/producer generation,
        // not configuration for the harness or the commands it may run.
        for key in [
            intercept::TOKEN_ENV,
            intercept::DIR_ENV,
            intercept::ROUTES_ENV,
            agent::ADAPTER_ENV,
            agent::RUN_ENV,
            agent::SOCKET_ENV,
        ] {
            self.env.remove(key);
        }
        match route.engine {
            Engine::Acp(adapter, args) => {
                let mut cmd = Command::new(&self.executable);
                cmd.args(args).env_clear().envs(self.env);
                let (host, events) = Host::open(cmd, &self.cwd, adapter)
                    .await
                    .with_context(|| format!("open {} in {}", route.name, self.cwd.display()))?;
                let metadata = PaneMetadata {
                    id: address.pane.0,
                    mode: PaneMode::Acp,
                    tsp: false,
                    command: std::iter::once(self.executable.to_string_lossy().into_owned())
                        .chain(args.iter().map(|s| (*s).to_owned()))
                        .collect(),
                    cwd: self.cwd,
                    default_shell: false,
                    adapter: None,
                    acp_adapter: adapter,
                    created_at_ms: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_millis()
                        .try_into()?,
                };
                Ok((
                    Surface::Acp(AcpSession::new(
                        metadata,
                        size,
                        Default::default(),
                        Some(host),
                    )),
                    Some(events),
                ))
            }
            Engine::Tsp => {
                let mut cmd = CommandBuilder::new(self.executable);
                cmd.env_clear();
                for (k, v) in self.env {
                    cmd.env(k, v);
                }
                cmd.cwd(self.cwd);
                Ok((
                    Surface::Tsp(Pane::spawn(cmd, size, history, true).await?),
                    None,
                ))
            }
        }
    }
}

impl Server {
    /// Remove only the reserved incarnation. A delayed EOF or close from a
    /// previous run is not authority to touch the next foreground or the shell.
    fn take_foreground(self: &Arc<Self>, r: &mut Registry, address: Address) -> Option<Foreground> {
        if r.foregrounds.get(&address.pane)?.id() != address.launch {
            return None;
        }
        let f = r.foregrounds.remove(&address.pane)?;
        r.record_activity(address.session);
        if f.surface.is_some() {
            r.topology += 1;
            self.activate(r, address.session, address.pane, None);
        }
        Some(f)
    }

    pub(super) async fn close_foreground(
        self: &Arc<Self>,
        session: SessionId,
        pane: PaneId,
        launch: u64,
    ) -> Outcome<()> {
        let f = {
            let mut r = self.registry.lock().await;
            r.pane(session.0, Some(pane.0))?;
            self.take_foreground(
                &mut r,
                Address {
                    session,
                    pane,
                    launch,
                },
            )
            .ok_or_else(|| Fault::invalid(anyhow!("not the active foreground launch")))?
        };
        Ok(f.close().await?)
    }

    async fn run_foreground(
        self: &Arc<Self>,
        address: Address,
        command: Invocation,
        route: &Route,
        size: Size,
        history: usize,
        write: &mut (impl AsyncWrite + Unpin),
    ) -> Outcome<()> {
        let (surface, events) = command.spawn(route, address, size, history).await?;
        let exited = match &surface {
            Surface::Tsp(p) => Some(p.exit_notice()?),
            Surface::Acp(_) => None,
        };
        {
            let mut r = self.registry.lock().await;
            // Split/resize can change this leaf during an external handshake.
            if let Surface::Tsp(p) = &surface {
                let (_, shell) = r.pane(address.session.0, Some(address.pane.0))?;
                p.resize(shell.with_terminal(Terminal::size))?;
            }
            r.foregrounds
                .get_mut(&address.pane)
                .filter(|f| f.id() == address.launch)
                .ok_or_else(|| Fault::invalid(anyhow!("shell launch retired during startup")))?
                .surface = Some(surface);
            r.topology += 1;
            self.activate(&mut r, address.session, address.pane, None);
        }
        write_reply(write, &Reply::Ok)
            .await
            .context("acknowledge foreground launch")?;
        if let Some(mut events) = events {
            while let Some(event) = events.recv().await {
                let mut r = self.registry.lock().await;
                if r.foregrounds.get(&address.pane).map(Foreground::id) != Some(address.launch) {
                    break;
                }
                r.apply_acp_event(address.session, address.pane, event);
            }
        } else if let Some(exited) = exited {
            let status = exited.await?;
            if !status.success() {
                return Err(anyhow!("{} exited: {status}", route.name).into());
            }
        }
        Ok(())
    }

    async fn lease(
        self: &Arc<Self>,
        token: &str,
        command: Invocation,
        read: &mut (impl AsyncBufRead + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
    ) -> Outcome<Option<Reply>> {
        let route = ROUTES
            .iter()
            .find(|r| r.name == command.harness)
            .ok_or_else(|| Fault::invalid(anyhow!("unknown launch route")))?;
        let (address, size, history, shell_exit, mut released) = {
            let _creating = self.creating.lock().await;
            let _settling = self.settling.lock().await;
            let mut r = self.registry.lock().await;
            let (session, pane, shell) = r.shell(token)?;
            if !r.native_ui || !intercept::allows(&self.intercept_harnesses, route.name) {
                r.note_activity(session)?;
                return Ok(Some(Reply::LaunchRaw));
            }
            r.require_shell(pane)?;
            let size = shell.with_terminal(Terminal::size);
            let exited = shell.exit_notice()?;
            let address = Address {
                session,
                pane,
                launch: action_key()?,
            };
            let (release, released) = oneshot::channel();
            r.note_activity(session)?;
            r.foregrounds.insert(
                pane,
                Foreground {
                    info: ForegroundInfo {
                        id: address.launch,
                        harness: route.name.to_owned(),
                        cwd: command.cwd.clone(),
                        mode: match route.engine {
                            Engine::Acp(..) => PaneMode::Acp,
                            Engine::Tsp => PaneMode::Terminal,
                        },
                    },
                    surface: None,
                    released: release,
                },
            );
            (address, size, r.sessions.history_limit(), exited, released)
        };
        let result = tokio::select! {
            biased;
            _ = &mut released => return Ok(Some(Reply::Ended)),
            peer = read_request(read) => match peer {
                Ok(None) => Ok(None),
                _ => Err(Fault::invalid(anyhow!("launch lease accepts no further requests"))),
            },
            _ = shell_exit => Ok(Some(Reply::Ended)),
            r = self.run_foreground(address, command, route, size, history, write) => r.map(|()| Some(Reply::Ended)),
        };
        let settling = self.settling.lock().await;
        let f = self.take_foreground(&mut *self.registry.lock().await, address);
        if let Some(f) = f {
            f.close().await?;
        } else {
            drop(settling);
            // A close/kill won the race. Its intentional termination isn't
            // a failed omp run, even if waitpid beat the release signal.
            let _ = released.await;
            return Ok(Some(Reply::Ended));
        }
        result
    }

    pub(super) async fn launch_lease(
        self: &Arc<Self>,
        token: String,
        command: Invocation,
        read: &mut (impl AsyncBufRead + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()> {
        if let Some(reply) = self
            .lease(&token, command, read, write)
            .await
            .unwrap_or_else(|e| Some(e.into()))
        {
            write_reply(write, &reply).await?;
        }
        Ok(())
    }
}
