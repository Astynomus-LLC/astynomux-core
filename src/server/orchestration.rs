//! All first-pane launches commit through the same session allocator, agent
//! binding and checkpointed registry, including ones with no requesting client.

use std::path::PathBuf;
use std::sync::Arc;

use crate::{CommandBuilder, SessionId, Size};
use anyhow::{Context, anyhow};

use super::{
    Binding, Fault, HelperLink, Label, Outcome, Reply, Server, SessionInfo, Worktree, agents,
    launch,
};
use crate::{CONTROL_SOCKET_ENV, SESSION_ENV, schedule::Schedule, worktree};

pub(super) struct SessionLaunch {
    pub name: String,
    pub command: Vec<String>,
    pub adapter: Option<String>,
    pub tsp: bool,
    pub size: Size,
    pub coordinator: Option<u64>,
}

impl Server {
    pub(super) fn identify_child(&self, id: SessionId, command: &mut CommandBuilder) {
        use crate::intercept::{DIR_ENV, ROUTES_ENV, TOKEN_ENV};
        command.env(SESSION_ENV, id.0.to_string());
        command.env(CONTROL_SOCKET_ENV, &self.socket_path);
        command.env_remove(TOKEN_ENV);
        if cfg!(windows) && self.intercept_harnesses.is_empty() {
            command.env_remove(DIR_ENV);
            command.env_remove(ROUTES_ENV);
        } else {
            command.env(DIR_ENV, &self.data_dir);
            command.env(ROUTES_ENV, &self.intercept_harnesses);
        }
    }

    /// Caller owns `creating` from this check until registry insertion.
    pub(super) async fn check_name(&self, name: &str) -> Outcome<()> {
        worktree::validate_name(name).map_err(Fault::invalid)?;
        let registry = self.registry.lock().await;
        if registry.stopping {
            return Err(Fault::invalid(anyhow!("daemon is shutting down")));
        }
        if registry.labels.values().any(|l| l.name == name) {
            return Err(Fault {
                code: "conflict",
                cause: anyhow!("session name already in use: {name}"),
            });
        }
        Ok(())
    }

    pub(super) fn harness_command(&self, harness: &str, prompt: String) -> Outcome<Vec<String>> {
        if prompt.trim().is_empty() || prompt.contains('\0') {
            return Err(Fault::invalid(anyhow!(
                "a harness prompt must be nonempty and contain no NUL"
            )));
        }
        let mut argv = if let Some(prefix) = self.harnesses.get(harness) {
            prefix.clone()
        } else {
            let prefix: &[&str] = match harness {
                "claude" => &["claude", "-p", "--"],
                "codex" => &["codex", "exec", "--"],
                "pi" => &["omp", "-p", "--"],
                "opencode" => &["opencode", "run", "--"],
                _ => return Err(Fault::invalid(anyhow!("unknown harness: {harness:?}"))),
            };
            prefix.iter().map(|&s| s.to_owned()).collect()
        };
        // The prompt is data, never a shell command or a sequence of PTY keys.
        argv.push(prompt);
        Ok(argv)
    }

    pub(super) async fn checkout(
        &self,
        name: &str,
        repo: Option<PathBuf>,
    ) -> Outcome<Option<Worktree>> {
        let Some(repo) = repo else { return Ok(None) };
        let (path, base) = worktree::create(&self.data_dir, name, &repo).await?;
        Ok(Some(Worktree {
            path,
            branch: name.to_owned(),
            base: Some(base),
            removed: false,
        }))
    }

    pub(super) async fn create_session(
        self: &Arc<Self>,
        spec: SessionLaunch,
        repo: Option<PathBuf>,
    ) -> Outcome<SessionInfo> {
        if let Some(path) = &repo {
            launch::validate_path(path).map_err(Fault::invalid)?;
        }
        launch::validate_argv(&spec.command).map_err(Fault::invalid)?;
        if let Some(adapter) = &spec.adapter {
            agents::validate(adapter).map_err(Fault::invalid)?;
        }
        let _creating = self.creating.lock().await;
        self.check_name(&spec.name).await?;
        let worktree = self.checkout(&spec.name, repo).await?;
        let cwd = match &worktree {
            Some(tree) => tree.path.clone(),
            None => launch::default_cwd()?,
        };
        self.install_session(spec, cwd, worktree).await
    }

    /// `creating` is still held; any checkout is ready. A child can issue a
    /// control on startup, but cannot beat the commit of its generation/parent.
    pub(super) async fn install_session(
        self: &Arc<Self>,
        spec: SessionLaunch,
        cwd: PathBuf,
        worktree: Option<Worktree>,
    ) -> Outcome<SessionInfo> {
        let SessionLaunch {
            name,
            command,
            adapter,
            tsp,
            size,
            coordinator,
        } = spec;
        let binding = Binding::prepare(adapter)?;
        let mut command =
            launch::prepare(launch::builder(command), &cwd, worktree.as_ref()).await?;
        Binding::configure(binding.as_ref(), &mut command, &self.socket_path);
        let mut r = self.registry.lock().await;
        if let Some(parent) = coordinator {
            r.session(parent)?;
        }
        let id = r
            .sessions
            .create_with(size, tsp, |id| {
                self.identify_child(id, &mut command);
                command
            })
            .await
            .with_context(|| match &worktree {
                Some(tree) => format!(
                    "create session {name}; worktree retained at {}",
                    tree.path.display()
                ),
                None => format!("create session {name}"),
            })?;
        let session = r.sessions.get(id).unwrap();
        let pane = session.focused();
        let created_at_ms = session.pane(pane).unwrap().created_at_ms();
        r.labels.insert(
            id,
            Label {
                name,
                worktree,
                created_at_ms,
                helper: coordinator.map(|coordinator| HelperLink {
                    coordinator,
                    pane: pane.0,
                }),
                settlement: Default::default(),
            },
        );
        r.topology += 1;
        self.activate(&mut r, id, pane, binding);
        Ok(r.info(id))
    }

    pub(super) async fn spawn_helper(
        self: &Arc<Self>,
        coordinator: u64,
        name: String,
        harness: String,
        task: String,
        repo: Option<PathBuf>,
    ) -> Outcome<Reply> {
        if task.trim().is_empty() {
            return Err(Fault::invalid(anyhow!("helper task must not be empty")));
        }
        let repo = {
            let r = self.registry.lock().await;
            r.session(coordinator)?;
            repo.or_else(|| {
                r.labels[&SessionId(coordinator)]
                    .worktree
                    .as_ref()
                    .map(|t| t.path.clone())
            })
        };
        let prompt = format!(
            "You are a helper for Astynomux session {coordinator}. Use your local command tool to run `astynomux-cli start-task` before doing the task. When finished, run `astynomux-cli report TEXT` with your actual result as one argument before ending your turn. These commands use this pane's inherited daemon connection.\n\nTask:\n{task}"
        );
        let command = self.harness_command(&harness, prompt)?;
        let session = self
            .create_session(
                SessionLaunch {
                    name,
                    command,
                    adapter: Some(harness),
                    tsp: false,
                    size: Size::default(),
                    coordinator: Some(coordinator),
                },
                repo,
            )
            .await?;
        Ok(Reply::Created { session })
    }

    pub(super) async fn spawn_scheduled(
        self: &Arc<Self>,
        name: String,
        schedule: &Schedule,
    ) -> Outcome<SessionInfo> {
        let command = self.harness_command(&schedule.harness, schedule.task.clone())?;
        self.create_session(
            SessionLaunch {
                name,
                command,
                adapter: Some(schedule.harness.clone()),
                tsp: false,
                size: Size::default(),
                coordinator: None,
            },
            Some(schedule.repo.clone()),
        )
        .await
    }
}
