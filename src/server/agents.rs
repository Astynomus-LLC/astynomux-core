//! Agent state is metadata of a pane generation, not another process
//! registry. All changes, removals and subscription cuts use the registry lock.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{CommandBuilder, PaneId, PaneView, SessionId};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use super::{Fault, Outcome, Registry, Server};
use crate::agent::{self, Adapter, AgentEvent, AgentState, Confidence, Observation};
use crate::mail::MailBody;
use crate::protocol::Reply;
use crate::tsp::{Activity, ActivityCut};

const STREAM_CAPACITY: usize = 256;

pub(super) struct Binding {
    name: String,
    run: String,
}

impl Binding {
    pub(super) fn prepare(name: Option<String>) -> Outcome<Option<Self>> {
        let Some(name) = name else { return Ok(None) };
        validate(&name).map_err(Fault::invalid)?;
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|e| anyhow::anyhow!("allocate pane generation: {e}"))?;
        Ok(Some(Self {
            name,
            run: format!("{:032x}", u128::from_ne_bytes(nonce)),
        }))
    }

    pub(super) fn configure(binding: Option<&Self>, command: &mut CommandBuilder, socket: &Path) {
        if let Some(binding) = binding {
            command.env(agent::ADAPTER_ENV, &binding.name);
            command.env(agent::RUN_ENV, &binding.run);
            command.env(agent::SOCKET_ENV, socket);
        } else {
            // A daemon started inside another native pane must not route a
            // no-hook child's observations back into its parent's generation.
            for key in [agent::ADAPTER_ENV, agent::RUN_ENV, agent::SOCKET_ENV] {
                command.env_remove(key);
            }
        }
    }
}

pub(super) fn validate(name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        agent::native(name).is_some(),
        "unknown native adapter: {name:?}"
    );
    Ok(())
}

struct Lane {
    session: SessionId,
    adapter: Option<String>,
    run: Option<String>,
    generation: u64,
    observer: Option<JoinHandle<()>>,
    display: Option<JoinHandle<()>>,
    last: Option<Arc<AgentEvent>>,
}

impl Drop for Lane {
    fn drop(&mut self) {
        if let Some(task) = &self.observer {
            task.abort();
        }
        if let Some(task) = &self.display {
            task.abort();
        }
    }
}

#[derive(Clone)]
pub(super) enum Change {
    State(Arc<AgentEvent>),
    Cleared { session: u64, pane: u64 },
}

impl From<Change> for Reply {
    fn from(change: Change) -> Self {
        match change {
            Change::State(event) => Self::AgentEvent { event },
            Change::Cleared { session, pane } => Self::AgentCleared { session, pane },
        }
    }
}

pub(super) struct Agents {
    panes: BTreeMap<PaneId, Lane>,
    runs: HashMap<String, PaneId>,
    changes: broadcast::Sender<Change>,
}

impl Default for Agents {
    fn default() -> Self {
        Self {
            panes: BTreeMap::new(),
            runs: HashMap::new(),
            changes: broadcast::channel(STREAM_CAPACITY).0,
        }
    }
}

impl Agents {
    pub(super) fn adapter(&self, pane: PaneId) -> Option<&str> {
        self.panes.get(&pane)?.adapter.as_deref()
    }

    pub(super) fn last(&self, pane: PaneId) -> Option<Arc<AgentEvent>> {
        self.panes.get(&pane)?.last.clone()
    }

    pub(super) fn subscribe(&self) -> (Vec<Arc<AgentEvent>>, broadcast::Receiver<Change>) {
        (
            self.panes
                .values()
                .filter_map(|lane| lane.last.clone())
                .collect(),
            self.changes.subscribe(),
        )
    }

    pub(super) fn remove(&mut self, pane: PaneId) {
        if let Some(lane) = self.panes.remove(&pane) {
            if let Some(run) = &lane.run {
                self.runs.remove(run);
            }
            if lane.last.is_some() {
                let _ = self.changes.send(Change::Cleared {
                    session: lane.session.0,
                    pane: pane.0,
                });
            }
        }
    }

    pub(super) fn install(
        &mut self,
        session: SessionId,
        pane: PaneId,
        adapter: Option<String>,
        run: Option<String>,
        generation: u64,
    ) {
        self.remove(pane);
        if let Some(key) = &run {
            self.runs.insert(key.clone(), pane);
        }
        self.panes.insert(
            pane,
            Lane {
                session,
                adapter,
                run,
                generation,
                observer: None,
                display: None,
                last: None,
            },
        );
    }

    pub(super) fn current(&self, pane: PaneId, generation: u64) -> bool {
        self.panes
            .get(&pane)
            .is_some_and(|lane| lane.generation == generation)
    }

    pub(super) fn restore(
        &mut self,
        session: SessionId,
        pane: PaneId,
        name: String,
    ) -> anyhow::Result<()> {
        validate(&name)?;
        // A checkpoint is a launch recipe, not evidence of current activity.
        self.install(session, pane, Some(name), None, 0);
        Ok(())
    }

    pub(super) fn route(&self, run: &str) -> Outcome<PaneId> {
        self.runs.get(run).copied().ok_or_else(|| Fault {
            code: "not_found",
            cause: anyhow::anyhow!("unknown or retired adapter generation"),
        })
    }

    pub(super) fn report(&mut self, run: &str, obs: Observation) -> Outcome<()> {
        let pane = self.route(run)?;
        if obs
            .detail
            .as_ref()
            .is_some_and(|s| s.len() > 256 || s.chars().any(char::is_control))
        {
            return Err(Fault::invalid(anyhow::anyhow!(
                "detail must be printable and at most 256 UTF-8 bytes"
            )));
        }
        self.publish(pane, obs);
        Ok(())
    }

    /// One reducer for the selected adapter and direct native UI evidence.
    pub(super) fn publish(&mut self, pane: PaneId, obs: Observation) {
        self.reduce(pane, obs, None);
    }

    pub(super) fn publish_acp(&mut self, pane: PaneId, obs: Observation) {
        self.reduce(pane, obs, Some("acp"));
    }

    fn reduce(&mut self, pane: PaneId, obs: Observation, direct: Option<&str>) {
        let lane = self.panes.get_mut(&pane).expect("validated generation");
        let previous = lane.last.as_ref().map(|e| e.state);
        if previous == Some(obs.state) {
            return;
        }
        let event = Arc::new(AgentEvent {
            session: lane.session.0,
            pane: pane.0,
            previous,
            state: obs.state,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            source: direct
                .or(lane.adapter.as_deref())
                .unwrap_or("screen")
                .to_owned(),
            confidence: if direct.is_some() || lane.adapter.is_some() {
                Confidence::High
            } else {
                Confidence::Low
            },
            detail: obs.detail,
        });
        lane.last = Some(event.clone());
        let _ = self.changes.send(Change::State(event));
    }

    fn clear_source(&mut self, pane: PaneId, source: &str) {
        let lane = self.panes.get_mut(&pane).expect("validated generation");
        if lane.last.as_ref().is_some_and(|e| e.source == source) {
            lane.last = None;
            let _ = self.changes.send(Change::Cleared {
                session: lane.session.0,
                pane: pane.0,
            });
        }
    }

    pub(super) fn following(&self, pane: PaneId) -> bool {
        self.panes[&pane]
            .observer
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    pub(super) fn observe_with(&mut self, pane: PaneId, task: JoinHandle<()>) {
        self.panes.get_mut(&pane).unwrap().observer = Some(task);
    }
}

impl Registry {
    /// Resolve through the native generation, never client-supplied or focused
    /// pane IDs. Other native panes (even siblings in the helper) own no link.
    fn helper_route(&self, run: &str) -> Outcome<(PaneId, u64)> {
        let pane = self.agents.route(run)?;
        let session = self.agents.panes[&pane].session;
        let link = self.labels[&session]
            .helper
            .as_ref()
            .filter(|link| link.pane == pane.0)
            .ok_or_else(|| Fault::invalid(anyhow::anyhow!("generation is not a helper root")))?;
        self.session(link.coordinator)?;
        Ok((pane, link.coordinator))
    }
}

impl Server {
    pub(super) async fn helper_start(&self, run: String) -> Outcome<Reply> {
        let mut r = self.registry.lock().await;
        let (pane, _) = r.helper_route(&run)?;
        r.agents
            .publish(pane, Observation::new(AgentState::Working));
        let session = r.agents.panes[&pane].session;
        r.note_activity(session)?;
        Ok(Reply::Ok)
    }

    pub(super) async fn helper_report(&self, run: String, report: String) -> Outcome<Reply> {
        let _settling = self.settling.lock().await;
        let mut r = self.registry.lock().await;
        let (pane, coordinator) = r.helper_route(&run)?;
        if report.trim().is_empty() {
            return Err(Fault::invalid(anyhow::anyhow!("report must not be blank")));
        }
        let lane = &r.agents.panes[&pane];
        if !lane
            .last
            .as_ref()
            .is_some_and(|e| e.state == AgentState::Working)
        {
            return Err(Fault {
                code: "conflict",
                cause: anyhow::anyhow!("report requires a helper currently working"),
            });
        }
        // Publish the ordinary transition and journal that *same* event before
        // releasing the lock. The report is private to the addressed inbox.
        r.agents.publish(pane, Observation::new(AgentState::Done));
        let event = r.agents.last(pane).expect("published Done");
        r.record_activity(SessionId(event.session));
        r.note_activity(SessionId(coordinator))?;
        r.mailboxes.append(
            event.session,
            coordinator,
            MailBody::Report { event, report },
        );
        Ok(Reply::Ok)
    }

    /// Called under the same lock that commits create/split/respawn: even a
    /// synchronous startup hook cannot get ahead of its route or race a screen.
    pub(super) fn activate(
        self: &Arc<Self>,
        r: &mut Registry,
        session: SessionId,
        pane: PaneId,
        binding: Option<Binding>,
    ) {
        let generation = r.topology;
        let sample_rows = binding.is_none();
        if let Some(Binding { name, run }) = binding {
            r.agents
                .install(session, pane, Some(name), Some(run), generation);
        } else {
            r.agents.install(session, pane, None, None, generation);
        }
        let p = if let Some(launch) = r.foregrounds.get(&pane) {
            let Some(terminal) = launch.terminal() else {
                return;
            };
            terminal
        } else {
            r.sessions.get(session).unwrap().pane(pane).unwrap()
        };
        let tree = p.screen().activity_cut();
        if sample_rows || tree.is_some() {
            r.agents.panes.get_mut(&pane).unwrap().display = Some(tokio::spawn(display(
                Arc::downgrade(self),
                p.view(),
                pane,
                generation,
                sample_rows,
                tree,
            )));
        }
    }
}

async fn display(
    server: Weak<Server>,
    mut view: PaneView,
    pane: PaneId,
    generation: u64,
    sample_rows: bool,
    mut tree: Option<ActivityCut>,
) {
    let mut previous = Activity::Rows;
    loop {
        let activity = tree.as_ref().map_or(Activity::Rows, |(state, _)| *state);
        let (revision, obs) = match activity {
            Activity::Rows if sample_rows => {
                match view.inspect_rows(|t| agent::Screen.observe(t)) {
                    Some((rev, obs)) => (rev, obs.flatten()),
                    None => return,
                }
            }
            Activity::Rows => (0, None),
            Activity::Tree(state) => (0, state.map(Observation::new)),
        };
        if obs.is_some() || previous != activity {
            let Some(server) = server.upgrade() else {
                return;
            };
            let mut r = server.registry.lock().await;
            if !r.agents.current(pane, generation) {
                return;
            }
            let native = matches!(activity, Activity::Tree(_));
            if native && previous == Activity::Rows {
                r.agents.clear_source(pane, "screen");
            }
            if previous != activity && matches!(activity, Activity::Rows | Activity::Tree(None)) {
                r.agents.clear_source(pane, "tsp");
            }
            if let Some(obs) = obs {
                let previous = r.agents.panes[&pane].last.as_ref().map(|event| event.state);
                let changed = previous != Some(obs.state);
                r.agents.reduce(pane, obs, native.then_some("tsp"));
                if changed && native {
                    let session = r.agents.panes[&pane].session;
                    r.record_activity(session);
                }
            }
        }
        previous = activity;
        tokio::select! {
            biased;
            next = async { tree.as_mut().unwrap().1.recv().await }, if tree.is_some() => match next {
                Ok(state) => tree.as_mut().unwrap().0 = state,
                Err(broadcast::error::RecvError::Closed) => return,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    tree = view.activity_cut();
                    if tree.is_none() { return; }
                }
            },
            changed = view.changed_after(revision), if sample_rows && activity == Activity::Rows => {
                if !changed { return; }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sessions;
    use crate::{agent::AgentState, protocol::read_reply};
    use tokio::io::{BufReader, duplex};

    #[tokio::test]
    async fn slow_consumer_gets_explicit_gap_and_can_recover_the_last_transition() {
        let server = Server::new(Default::default(), Default::default(), Sessions::default());
        let (session, pane) = (SessionId(1), PaneId(2));
        server.registry.lock().await.agents.install(
            session,
            pane,
            Some("pi".into()),
            Some("r".into()),
            1,
        );
        let (client, endpoint) = duplex(256);
        let (r, mut w) = tokio::io::split(endpoint);
        let mut r = BufReader::new(r);
        let mut client = BufReader::new(client);
        let exercise = async {
            assert!(
                matches!(read_reply(&mut client).await.unwrap(), Some(Reply::Subscribed { states }) if states.is_empty())
            );
            // No yield between samples: the consumer cannot drain in time.
            let mut registry = server.registry.lock().await;
            for i in 0..=STREAM_CAPACITY {
                registry
                    .agents
                    .report(
                        "r",
                        Observation::new(if i % 2 == 0 {
                            AgentState::Working
                        } else {
                            AgentState::Done
                        }),
                    )
                    .unwrap();
            }
            drop(registry);
            assert!(
                matches!(read_reply(&mut client).await.unwrap(), Some(Reply::Error {code, ..}) if code == "event_lagged")
            );
            let (states, _) = server.registry.lock().await.agents.subscribe();
            let [last] = &states[..] else {
                panic!("missing post-gap snapshot")
            };
            assert_eq!(
                (last.previous, last.state),
                (Some(AgentState::Done), AgentState::Working)
            );
        };
        let (served, ()) = tokio::join!(server.events(&mut r, &mut w), exercise);
        served.unwrap();
    }
}
