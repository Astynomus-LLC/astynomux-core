//! Session lifecycle is independent of any pane's normalized agent state.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{self, Instant, MissedTickBehavior},
};

use super::{
    Fault, Label, Outcome, PaneId, Registry, Reply, Server, SessionId, SessionRef, Trigger, Writer,
    pull_request::{self, PullState},
};
use crate::{
    action_key,
    agent::{AgentState, Confidence},
    config::{self, SettlingRules},
    protocol::{PullRequestLink, Settlement, SettlementUndo},
    worktree,
};

const DAY_MS: u64 = 86_400_000;
const UNDO: Duration = Duration::from_secs(5);
const SWEEP: Duration = Duration::from_secs(1);
const HOST_REFRESH: Duration = Duration::from_secs(30);
const RETRY_CLEANUP: Duration = Duration::from_secs(30);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone)]
struct Undo {
    offer: SettlementUndo,
    deadline: Instant,
    settled_at_ms: Option<u64>,
    pinned: bool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct State {
    settled_at_ms: Option<u64>,
    reactivated_at_ms: Option<u64>,
    pinned: bool,
    auto_settle_disabled: bool,
    last_activity_ms: u64,
    pub(super) stop_on_settle: BTreeSet<PaneId>,
    pub(super) pull_request: Option<PullRequestLink>,
    // A failed process reap cannot be treated as proof the checkout is unused.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    reap_failed: bool,
    #[serde(skip)]
    observed: Option<PullState>,
    #[serde(skip)]
    undo: Option<Undo>,
}

impl State {
    pub(super) fn is_default(&self) -> bool {
        self.settled_at_ms.is_none()
            && self.reactivated_at_ms.is_none()
            && !self.pinned
            && !self.auto_settle_disabled
            && self.last_activity_ms == 0
            && self.stop_on_settle.is_empty()
            && self.pull_request.is_none()
            && !self.reap_failed
    }

    fn current_undo(&self) -> Option<&Undo> {
        self.undo.as_ref().filter(|u| Instant::now() < u.deadline)
    }

    pub(super) fn view(&self) -> Settlement {
        Settlement {
            settled_at_ms: self.settled_at_ms,
            reactivated_at_ms: self.reactivated_at_ms,
            pinned: self.pinned,
            auto_settle_disabled: self.auto_settle_disabled,
            undo: self.current_undo().map(|u| u.offer),
        }
    }

    fn transition(&mut self, settled: bool, now: u64) -> Result<bool> {
        if self.settled_at_ms.is_some() == settled {
            return Ok(false);
        }
        self.undo = Some(Undo {
            offer: SettlementUndo {
                token: action_key()?,
                expires_at_ms: now + UNDO.as_millis() as u64,
            },
            deadline: Instant::now() + UNDO,
            settled_at_ms: self.settled_at_ms,
            pinned: self.pinned,
        });
        self.settled_at_ms = settled.then_some(now);
        if settled {
            self.pinned = false;
        } else {
            self.reactivated_at_ms = Some(now);
            self.last_activity_ms = self.last_activity_ms.max(now);
        }
        Ok(true)
    }

    fn reverse(&mut self, token: u64, now: u64) -> Outcome<bool> {
        let (settled_at_ms, pinned) = self
            .current_undo()
            .filter(|u| u.offer.token == token)
            .map(|u| (u.settled_at_ms, u.pinned))
            .ok_or_else(|| conflict("the settlement undo is no longer available"))?;
        self.settled_at_ms = settled_at_ms;
        self.pinned = pinned;
        self.undo = None;
        let settled = self.settled_at_ms.is_some();
        if !settled {
            // The same closed PR is not a reason to undo the user's undo.
            self.reactivated_at_ms = Some(now);
            self.last_activity_ms = self.last_activity_ms.max(now);
        }
        Ok(settled)
    }

    fn should_auto_settle(&self, rules: SettlingRules, created: u64, now: u64) -> bool {
        if self.settled_at_ms.is_some() || self.pinned || self.auto_settle_disabled {
            return false;
        }
        let pr_finished = match self.observed {
            Some(PullState::Closed(at) | PullState::Merged(at)) => {
                // GitHub times have one-second precision. A prior reopen is a
                // new anchor: only a newer PR outcome can settle it again.
                at >= created / 1000 * 1000
                    && self.reactivated_at_ms.is_none_or(|wake| at > wake)
                    && at <= now
            }
            _ => false,
        };
        (rules.settle_closed_pr && pr_finished)
            || (rules.inactivity_days != 0
                && now.saturating_sub(created.max(self.last_activity_ms))
                    >= u64::from(rules.inactivity_days) * DAY_MS)
    }

    fn should_cleanup(&self, rules: SettlingRules, now: u64) -> bool {
        self.settled_at_ms.is_some_and(|since| {
            !self.reap_failed
                && now.saturating_sub(since) >= UNDO.as_millis() as u64
                && self.current_undo().is_none()
                && ((rules.cleanup_merged_pr
                    && matches!(self.observed, Some(PullState::Merged(_))))
                    || rules
                        .cleanup_after_days
                        .is_some_and(|days| now.saturating_sub(since) >= u64::from(days) * DAY_MS))
        })
    }

    pub(super) fn validate(
        &self,
        label_has_worktree: bool,
        terminal_panes: impl Fn(PaneId) -> bool,
    ) -> Result<()> {
        anyhow::ensure!(
            self.settled_at_ms.is_none() || !self.pinned,
            "settled session is pinned"
        );
        anyhow::ensure!(
            self.stop_on_settle.iter().copied().all(terminal_panes),
            "settlement action references a missing terminal"
        );
        if let Some(link) = &self.pull_request {
            anyhow::ensure!(
                label_has_worktree,
                "pull request link without a managed branch"
            );
            pull_request::validate(link)?;
        }
        Ok(())
    }
}

fn conflict(message: &'static str) -> Fault {
    Fault {
        code: "conflict",
        cause: anyhow!(message),
    }
}

fn latest_shell_prompt(session: &crate::Session) -> Option<u64> {
    session
        .rectangles()
        .iter()
        .filter_map(|&(pane, _)| session.pane(pane).unwrap().last_shell_prompt_at_ms())
        .max()
}

fn in_checkout(cwd: &Path, canonical_checkout: &Path) -> bool {
    // Canonicalize known launch paths to catch an ACP session opened via a
    // symlink, including a provider launched from a subdirectory of the tree.
    cwd.starts_with(canonical_checkout)
        || cwd
            .canonicalize()
            .is_ok_and(|dir| dir.starts_with(canonical_checkout))
}

impl Registry {
    fn label_mut(&mut self, id: SessionId) -> Outcome<&mut Label> {
        self.labels
            .get_mut(&id)
            .ok_or_else(|| Fault::missing("session", id.0))
    }

    pub(super) fn record_activity(&mut self, id: SessionId) {
        if let Some(label) = self.labels.get_mut(&id) {
            let now = now_ms();
            if now > label.settlement.last_activity_ms {
                label.settlement.last_activity_ms = now;
                self.topology += 1;
            }
        }
    }

    pub(super) fn note_activity(&mut self, id: SessionId) -> Result<()> {
        let Some(label) = self.labels.get_mut(&id) else {
            return Ok(());
        };
        if label.settlement.transition(false, now_ms())? {
            self.topology += 1;
        }
        self.record_activity(id);
        Ok(())
    }

    fn sample_shell_activity(&mut self) {
        let mut changed = false;
        for (&id, label) in &mut self.labels {
            if let Some(at) = self.sessions.get(id).and_then(latest_shell_prompt)
                && at > label.settlement.last_activity_ms
            {
                label.settlement.last_activity_ms = at;
                changed = true;
            }
        }
        self.topology += u64::from(changed);
    }

    fn blocks_auto_settle(&self, id: SessionId) -> bool {
        match self.session(id.0).expect("registered session") {
            SessionRef::Acp(s) => s.host.as_ref().is_some_and(|host| {
                let status = host.settlement_status();
                status.working || status.pending
            }),
            SessionRef::Terminal(s) => s.rectangles().iter().any(|&(pane, _)| {
                if let Some(foreground) = self.foregrounds.get(&pane) {
                    return foreground.blocks_auto_settle();
                }
                let p = s.pane(pane).unwrap();
                if !p.has_live_terminal() {
                    return false;
                }
                if p.is_idle_shell() {
                    return false;
                }
                // An idle-looking grid is not evidence a background job or
                // permission has finished. Native adapters can prove completion.
                !self.agents.last(pane).is_some_and(|e| {
                    e.confidence == Confidence::High && e.state == AgentState::Done
                })
            }),
        }
    }

    fn checkout_in_use(&self, id: SessionId, path: &Path) -> bool {
        if self.blocks_auto_settle(id) || self.info(id).running == Some(true) {
            return true;
        }
        self.foregrounds
            .values()
            .any(|f| in_checkout(f.cwd(), path))
            || self
                .acp_sessions
                .values()
                .any(|s| s.is_running() && in_checkout(&s.metadata.cwd, path))
            || self.sessions.list().any(|id| {
                let s = self.sessions.get(id).unwrap();
                s.rectangles().iter().any(|&(pane, _)| {
                    let p = s.pane(pane).unwrap();
                    p.has_live_terminal()
                        && p.launch()
                            .cwd
                            .as_deref()
                            .is_some_and(|cwd| in_checkout(cwd, path))
                })
            })
    }

    fn apply_settle_effects(
        &mut self,
        id: SessionId,
        dismiss_requests: bool,
    ) -> impl Future<Output = Result<()>> + Send + use<> {
        let mut stops = Vec::new();
        if let Some(acp) = self.acp_sessions.get_mut(&id) {
            // An automatic settle never dismisses a request that arrived
            // between the eligibility check and the transition.
            if dismiss_requests {
                acp.dismiss_permissions();
            }
        } else if let Some(s) = self.sessions.get_mut(id) {
            let panes: Vec<_> = s.rectangles().iter().map(|&(pane, _)| pane).collect();
            for pane in panes {
                if let Some(foreground) = self.foregrounds.get_mut(&pane) {
                    if dismiss_requests && let Some(acp) = foreground.conversation_mut() {
                        acp.dismiss_permissions();
                    }
                    continue;
                }
                let terminal = s.pane_mut(pane).unwrap();
                let marked = self.labels[&id].settlement.stop_on_settle.contains(&pane);
                if terminal.has_live_terminal() && (marked || terminal.is_idle_shell()) {
                    stops.push(terminal.stop_retaining());
                    // Retire the generations and their observers, not the pane
                    // or its saved launch recipe.
                    let adapter = self.agents.adapter(pane).map(str::to_owned);
                    self.agents.install(id, pane, adapter, None, self.topology);
                }
            }
        }
        async move {
            let mut result = Ok(());
            for stop in stops {
                result = result.and(stop.await);
            }
            result
        }
    }
}

impl Server {
    async fn finish_settle(
        &self,
        id: SessionId,
        stop: impl Future<Output = Result<()>>,
    ) -> Outcome<()> {
        if let Err(e) = stop.await {
            let mut r = self.registry.lock().await;
            r.label_mut(id)?.settlement.reap_failed = true;
            r.topology += 1;
            return Err(e.into());
        }
        Ok(())
    }

    pub(super) async fn set_session_settled(&self, id: SessionId, settled: bool) -> Outcome<Reply> {
        let _gate = self.settling.lock().await;
        let stop = {
            let mut r = self.registry.lock().await;
            if !r.label_mut(id)?.settlement.transition(settled, now_ms())? {
                return Ok(Reply::Ok);
            }
            r.topology += 1;
            settled.then(|| r.apply_settle_effects(id, true))
        };
        if let Some(stop) = stop {
            self.finish_settle(id, stop).await?;
        }
        Ok(Reply::Ok)
    }

    pub(super) async fn undo_session_settlement(
        &self,
        id: SessionId,
        token: u64,
    ) -> Outcome<Reply> {
        let _gate = self.settling.lock().await;
        let stop = {
            let mut r = self.registry.lock().await;
            let settled = r.label_mut(id)?.settlement.reverse(token, now_ms())?;
            r.topology += 1;
            settled.then(|| r.apply_settle_effects(id, true))
        };
        if let Some(stop) = stop {
            self.finish_settle(id, stop).await?;
        }
        Ok(Reply::Ok)
    }

    pub(super) async fn set_pinned(&self, id: SessionId, pinned: bool) -> Outcome<Reply> {
        let _gate = self.settling.lock().await;
        let mut r = self.registry.lock().await;
        let state = &mut r.label_mut(id)?.settlement;
        if pinned && state.settled_at_ms.is_some() {
            return Err(conflict("un-settle this session before pinning it"));
        }
        if state.pinned != pinned {
            state.pinned = pinned;
            r.topology += 1;
            if !pinned {
                self.pr_changed.notify_one();
            }
        }
        Ok(Reply::Ok)
    }

    pub(super) async fn set_auto_settle_disabled(
        &self,
        id: SessionId,
        disabled: bool,
    ) -> Outcome<Reply> {
        let _gate = self.settling.lock().await;
        let mut r = self.registry.lock().await;
        let state = &mut r.label_mut(id)?.settlement;
        if state.auto_settle_disabled != disabled {
            state.auto_settle_disabled = disabled;
            r.topology += 1;
            if !disabled {
                self.pr_changed.notify_one();
            }
        }
        Ok(Reply::Ok)
    }

    pub(super) async fn set_stop_on_settle(
        &self,
        id: SessionId,
        pane: Option<u64>,
        enabled: bool,
    ) -> Outcome<Reply> {
        let _gate = self.settling.lock().await;
        let mut r = self.registry.lock().await;
        let (pane, terminal) = r.pane(id.0, pane)?;
        r.require_shell(pane)?;
        if enabled && terminal.shell_token().is_some() {
            return Err(Fault::invalid(anyhow!(
                "mark a terminal launched for an action, not an integrated agent shell"
            )));
        }
        let state = &mut r.label_mut(id)?.settlement;
        if enabled && state.settled_at_ms.is_some() {
            return Err(conflict("un-settle this session before marking an action"));
        }
        let changed = if enabled {
            state.stop_on_settle.insert(pane)
        } else {
            state.stop_on_settle.remove(&pane)
        };
        if changed {
            r.topology += 1;
        }
        Ok(Reply::Ok)
    }

    pub(super) async fn set_settling_rules(&self, rules: SettlingRules) -> Outcome<Reply> {
        let _gate = self.settling.lock().await;
        if self.registry.lock().await.settling_rules != rules {
            let path = self.config_path.clone();
            tokio::task::spawn_blocking(move || config::save_settling(&path, rules))
                .await
                .context("settings writer stopped")??;
            self.registry.lock().await.settling_rules = rules;
            self.pr_changed.notify_one();
        }
        Ok(Reply::Ok)
    }

    pub(super) async fn link_pull_request(
        &self,
        id: SessionId,
        mut link: PullRequestLink,
    ) -> Outcome<Reply> {
        pull_request::validate(&link).map_err(Fault::invalid)?;
        link.repository.make_ascii_lowercase();
        let _gate = self.settling.lock().await;
        let mut r = self.registry.lock().await;
        let label = r.label_mut(id)?;
        if label.worktree.is_none() {
            return Err(Fault::invalid(anyhow!("session has no managed Git branch")));
        }
        if label.settlement.pull_request.as_ref() != Some(&link) {
            label.settlement.pull_request = Some(link);
            label.settlement.observed = None;
            r.topology += 1;
            self.pr_changed.notify_one();
        }
        Ok(Reply::Ok)
    }

    async fn sweep(
        self: &Arc<Self>,
        writer: &Arc<Mutex<Writer>>,
        retry: &mut HashMap<SessionId, Instant>,
    ) -> Result<()> {
        let now = now_ms();
        let mut changed = false;
        let candidates = {
            let mut r = self.registry.lock().await;
            r.sample_shell_activity();
            r.labels
                .iter()
                .filter_map(|(&id, label)| {
                    label
                        .settlement
                        .should_auto_settle(r.settling_rules, label.created_at_ms, now)
                        .then_some(id)
                })
                .collect::<Vec<_>>()
        };
        for id in candidates {
            let _gate = self.settling.lock().await;
            let stop = {
                let mut r = self.registry.lock().await;
                if let Some(at) = r.sessions.get(id).and_then(latest_shell_prompt)
                    && let Some(label) = r.labels.get_mut(&id)
                    && at > label.settlement.last_activity_ms
                {
                    label.settlement.last_activity_ms = at;
                    r.topology += 1;
                }
                let Some(label) = r.labels.get(&id) else {
                    continue;
                };
                if !label.settlement.should_auto_settle(
                    r.settling_rules,
                    label.created_at_ms,
                    now_ms(),
                ) || r.blocks_auto_settle(id)
                {
                    continue;
                }
                r.labels
                    .get_mut(&id)
                    .unwrap()
                    .settlement
                    .transition(true, now_ms())?;
                r.topology += 1;
                r.apply_settle_effects(id, false)
            };
            changed = true;
            if let Err(fault) = self.finish_settle(id, stop).await {
                eprintln!("settle session {}: {:#}", id.0, fault.cause);
            }
        }
        if changed {
            Writer::checkpoint(writer, self, Trigger::Tick).await?;
        }
        retry.retain(|_, until| Instant::now() < *until);
        let candidate = {
            let r = self.registry.lock().await;
            r.labels.iter().find_map(|(&id, label)| {
                (!retry.contains_key(&id) && Self::cleanup_candidate(&r, id, label, now))
                    .then_some(id)
            })
        };
        let Some(id) = candidate else { return Ok(()) };
        let Ok(_creating) = self.creating.try_lock() else {
            return Ok(());
        };
        let _gate = self.settling.lock().await;
        let tree = {
            let r = self.registry.lock().await;
            let Some(label) = r.labels.get(&id) else {
                return Ok(());
            };
            if !Self::cleanup_candidate(&r, id, label, now_ms()) {
                return Ok(());
            }
            label.worktree.as_ref().unwrap().clone()
        };
        let removed = if let Ok(path) = tree.path.canonicalize() {
            if self.registry.lock().await.checkout_in_use(id, &path) {
                // Live work is common. Check the next candidate before then.
                retry.insert(id, Instant::now() + SWEEP + SWEEP);
                return Ok(());
            }
            // Do not remove disk state until the session/branch/history have a
            // durable checkpoint. Both process/transition gates are still held.
            Writer::checkpoint(writer, self, Trigger::Tick).await?;
            retry.insert(id, Instant::now() + RETRY_CLEANUP);
            match time::timeout(
                Duration::from_secs(10),
                worktree::remove_clean(&self.data_dir, &tree.path, &tree.branch),
            )
            .await
            {
                Ok(Ok(removed)) => removed,
                Ok(Err(e)) => {
                    eprintln!("clean up worktree {}: {e:#}", tree.path.display());
                    false
                }
                Err(_) => {
                    eprintln!("worktree cleanup timed out: {}", tree.path.display());
                    false
                }
            }
        } else {
            retry.insert(id, Instant::now() + RETRY_CLEANUP);
            // If a crash landed between Git's removal and our checkpoint,
            // preserve the branch/recipe but no longer advertise a checkout.
            tree.path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        };
        if removed {
            let mut r = self.registry.lock().await;
            r.labels
                .get_mut(&id)
                .unwrap()
                .worktree
                .as_mut()
                .unwrap()
                .removed = true;
            r.topology += 1;
            retry.remove(&id);
            drop(r);
            Writer::checkpoint(writer, self, Trigger::Tick).await?;
        }
        Ok(())
    }

    fn cleanup_candidate(r: &Registry, id: SessionId, label: &Label, now: u64) -> bool {
        label.worktree.as_ref().is_some_and(|tree| !tree.removed)
            && label.settlement.should_cleanup(r.settling_rules, now)
            && !r.blocks_auto_settle(id)
    }

    async fn poll_prs(&self) {
        let links = {
            let r = self.registry.lock().await;
            let rules = r.settling_rules;
            r.labels
                .iter()
                .filter_map(|(&id, label)| {
                    let s = &label.settlement;
                    let watch = (rules.settle_closed_pr
                        && s.settled_at_ms.is_none()
                        && !s.pinned
                        && !s.auto_settle_disabled)
                        || (rules.cleanup_merged_pr
                            && label.worktree.as_ref().is_some_and(|t| !t.removed));
                    if watch && !matches!(s.observed, Some(PullState::Merged(_))) {
                        s.pull_request.clone().map(|link| (id, link))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        let mut links = links.into_iter();
        let mut jobs = JoinSet::new();
        let mut spawn = |jobs: &mut JoinSet<_>| {
            if let Some((id, link)) = links.next() {
                jobs.spawn(async move {
                    let state = pull_request::observe(&link).await.ok();
                    (id, link, state)
                });
            }
        };
        for _ in 0..4 {
            spawn(&mut jobs);
        }
        while let Some(result) = jobs.join_next().await {
            if let Ok((id, link, state)) = result {
                let mut r = self.registry.lock().await;
                if let Some(label) = r.labels.get_mut(&id)
                    && label.settlement.pull_request.as_ref() == Some(&link)
                {
                    label.settlement.observed = state;
                }
            }
            spawn(&mut jobs);
        }
    }
}

pub(super) fn start(
    server: &Arc<Server>,
    writer: &Arc<Mutex<Writer>>,
) -> (oneshot::Sender<()>, JoinHandle<()>) {
    let (stop, stopping) = oneshot::channel();
    let server = Arc::clone(server);
    let writer = Arc::clone(writer);
    let worker = tokio::spawn(async move {
        let (done, mut sweep_done) = watch::channel(false);
        let mut pr_done = sweep_done.clone();
        let shutdown = async move {
            let _ = stopping.await;
            let _ = done.send(true);
        };
        let sweep = async {
            let mut ticks = time::interval(SWEEP);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut retry = HashMap::new();
            loop {
                tokio::select! {
                    biased;
                    _ = sweep_done.changed() => return,
                    _ = ticks.tick() => {
                        if let Err(e) = server.sweep(&writer, &mut retry).await {
                            eprintln!("settlement sweep: {e:#}");
                        }
                    }
                }
            }
        };
        let prs = async {
            let mut ticks = time::interval(HOST_REFRESH);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = pr_done.changed() => return,
                    _ = server.pr_changed.notified() => {},
                    _ = ticks.tick() => {},
                }
                tokio::select! {
                    biased;
                    _ = pr_done.changed() => return,
                    _ = server.poll_prs() => {},
                }
            }
        };
        tokio::join!(shutdown, sweep, prs);
    });
    (stop, worker)
}
