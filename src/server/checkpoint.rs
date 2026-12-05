//! The file is a projection of the actual registry at a committed layout. No
//! process, parser, lock, environment or client connection is deserialized.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::{
    Layout, Pane, PaneId, PaneLaunch, SessionId, Sessions, Size, Terminal, TerminalSnapshot,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::{AcpSession, Label, Registry, Server, launch};
use crate::conversation::{ConversationItem, Transcript};
use crate::protocol::{PaneMetadata, PaneMode};
use crate::{store::Store, worktree};

#[derive(Serialize, Deserialize)]
pub(super) struct Snapshot {
    next_id: u64,
    sessions: Vec<SavedSession>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    schedule_cursors: BTreeMap<String, super::scheduler::Cursor>,
}

#[derive(Serialize, Deserialize)]
struct SavedSession {
    id: u64,
    #[serde(flatten)]
    label: Label,
    size: Canvas,
    layout: Layout,
    focused: u64,
    panes: Vec<SavedPane>,
}

#[derive(Serialize, Deserialize)]
struct Canvas {
    cols: u16,
    rows: u16,
}

#[derive(Serialize, Deserialize)]
struct SavedPane {
    #[serde(flatten)]
    metadata: PaneMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal: Option<TerminalSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation: Option<Vec<Arc<ConversationItem>>>,
}

impl Snapshot {
    pub(super) fn restore(self, history_limit: usize) -> Result<Registry> {
        let mut registry = Registry::from(Sessions::with_scrollback_limit(history_limit)?);
        for (name, cursor) in &self.schedule_cursors {
            cursor.validate(name)?;
        }
        registry.schedule_cursors = self.schedule_cursors;
        let mut names = BTreeSet::new();
        let mut ids = BTreeSet::new();
        for saved in self.sessions {
            let id = SessionId(saved.id);
            ensure!(
                id.0 > 0 && id.0 < self.next_id && ids.insert(id.0),
                "invalid or duplicate session ID {} (high-water mark)",
                id.0
            );
            worktree::validate_name(&saved.label.name)?;
            ensure!(
                names.insert(saved.label.name.clone()),
                "duplicate session name: {}",
                saved.label.name
            );
            if let Some(tree) = &saved.label.worktree {
                launch::validate_path(&tree.path)?;
                ensure!(
                    tree.branch == saved.label.name,
                    "unexpected branch for worktree {}",
                    tree.path.display()
                );
                if let Some(base) = &tree.base {
                    ensure!(
                        matches!(base.len(), 40 | 64)
                            && base.bytes().all(|b| b.is_ascii_hexdigit()),
                        "invalid base commit for worktree {}",
                        tree.path.display()
                    );
                }
            }
            saved
                .label
                .settlement
                .validate(saved.label.worktree.is_some(), |id| {
                    saved.panes.iter().any(|pane| {
                        pane.metadata.id == id.0 && pane.metadata.mode == PaneMode::Terminal
                    })
                })?;
            if let Some(helper) = &saved.label.helper {
                ensure!(
                    helper.coordinator > 0 && helper.coordinator < saved.id,
                    "invalid helper coordinator for session {}",
                    saved.id
                );
                ensure!(
                    saved
                        .panes
                        .iter()
                        .any(|p| p.metadata.id == helper.pane && p.metadata.adapter.is_some()),
                    "helper root is not a native pane of session {}",
                    saved.id
                );
            }
            let size = Size::for_pane(saved.size.cols, saved.size.rows)?;
            let mut leaves: BTreeMap<_, _> = saved.layout.rectangles(size)?.into_iter().collect();
            let mut panes = BTreeMap::new();
            let pane_count = saved.panes.len();
            for SavedPane {
                metadata,
                terminal,
                conversation,
            } in saved.panes
            {
                let pane = PaneId(metadata.id);
                ensure!(
                    pane.0 > 0 && pane.0 < self.next_id && ids.insert(pane.0),
                    "invalid or duplicate pane ID {} (high-water mark)",
                    pane.0
                );
                let rect = leaves
                    .remove(&pane)
                    .with_context(|| format!("duplicate or unplaced pane {}", pane.0))?;
                launch::validate_path(&metadata.cwd)?;
                ensure!(
                    saved
                        .label
                        .worktree
                        .as_ref()
                        .is_none_or(|tree| tree.path == metadata.cwd),
                    "pane {} cwd is not its worktree",
                    pane.0
                );
                launch::validate_argv(&metadata.command)?;
                ensure!(
                    !metadata.command.is_empty()
                        && (!metadata.default_shell || metadata.command.len() == 1),
                    "invalid saved launch command for pane {}",
                    pane.0
                );
                if metadata.mode == PaneMode::Acp {
                    ensure!(
                        pane_count == 1
                            && saved.focused == pane.0
                            && saved.label.helper.is_none()
                            && !metadata.default_shell
                            && !metadata.tsp
                            && metadata.adapter.is_none()
                            && terminal.is_none(),
                        "inconsistent ACP pane {} layout or launch recipe",
                        pane.0
                    );
                    let items = conversation.context("ACP pane missing its conversation")?;
                    let transcript = Transcript::from_snapshot(items)?;
                    registry
                        .acp_sessions
                        .insert(id, AcpSession::new(metadata, size, transcript, None));
                    continue;
                }
                ensure!(
                    metadata.acp_adapter.is_none(),
                    "terminal pane has a stdio adapter"
                );
                ensure!(conversation.is_none(), "terminal pane has a conversation");
                let terminal = terminal.context("missing saved terminal")?;
                if let Some(name) = metadata.adapter {
                    registry.agents.restore(id, pane, name)?;
                }
                let launch = PaneLaunch {
                    command: metadata.command.into_iter().map(Into::into).collect(),
                    cwd: Some(metadata.cwd),
                    default_shell: metadata.default_shell,
                    tsp: metadata.tsp,
                };
                let terminal = Terminal::restore(terminal, rect.size, history_limit)
                    .with_context(|| format!("session {}, pane {} terminal", id.0, pane.0))?;
                panes.insert(
                    pane,
                    Pane::restored(launch, metadata.created_at_ms, terminal),
                );
            }
            ensure!(
                leaves.is_empty(),
                "session {} has a layout leaf with no pane",
                id.0
            );
            if !registry.acp_sessions.contains_key(&id) {
                registry.sessions.restore_session(
                    id,
                    size,
                    saved.layout,
                    PaneId(saved.focused),
                    panes,
                )?;
            }
            registry.labels.insert(id, saved.label);
        }
        // Do not let an invalid, partially decoded file poison future IDs.
        registry.sessions.reserve_ids(self.next_id)?;
        Ok(registry)
    }
}

pub(super) struct Writer {
    store: Store,
    committed: Option<Stamp>,
}

struct Stamp {
    topology: u64,
    revisions: Vec<u64>, // Same topology means identical traversal order.
}

impl Registry {
    fn snapshot(&self) -> Result<(Snapshot, Stamp)> {
        let mut revisions = Vec::new();
        let mut sessions = self
            .sessions
            .list()
            .map(|id| -> Result<_> {
                let s = self.sessions.get(id).unwrap();
                let panes = s
                    .rectangles()
                    .iter()
                    .map(|&(id, _)| -> Result<_> {
                        let pane = s.pane(id).unwrap();
                        let terminal = pane.inspect(|revision, term| {
                            revisions.push(revision);
                            term.snapshot()
                        });
                        Ok(SavedPane {
                            metadata: launch::metadata(id, pane, self.agents.adapter(id))?,
                            terminal: Some(terminal),
                            conversation: None,
                        })
                    })
                    .collect::<Result<_>>()?;
                Ok(SavedSession {
                    id: id.0,
                    label: self.labels[&id].clone(),
                    size: Canvas {
                        cols: s.size().cols(),
                        rows: s.size().rows(),
                    },
                    layout: s.layout().clone(),
                    focused: s.focused().0,
                    panes,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        for (&id, acp) in &self.acp_sessions {
            revisions.push(acp.revision);
            sessions.push(SavedSession {
                id: id.0,
                label: self.labels[&id].clone(),
                size: Canvas {
                    cols: acp.size.cols(),
                    rows: acp.size.rows(),
                },
                layout: Layout::new(acp.pane()),
                focused: acp.metadata.id,
                panes: vec![SavedPane {
                    metadata: acp.metadata.clone(),
                    terminal: None,
                    conversation: Some(acp.transcript.snapshot()),
                }],
            });
        }
        Ok((
            Snapshot {
                next_id: self.sessions.next_id_hint(),
                sessions,
                schedule_cursors: self.schedule_cursors.clone(),
            },
            Stamp {
                topology: self.topology,
                revisions,
            },
        ))
    }

    fn revisions(&self) -> impl Iterator<Item = u64> + '_ {
        self.sessions
            .list()
            .flat_map(|id| {
                let s = self.sessions.get(id).unwrap();
                s.rectangles()
                    .iter()
                    .map(move |&(pane, _)| s.pane(pane).unwrap().revision())
            })
            .chain(self.acp_sessions.values().map(|s| s.revision))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Trigger {
    Mutation,
    Tick,
    Shutdown,
}

impl Writer {
    pub(super) fn new(store: Store) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            store,
            committed: None,
        }))
    }

    pub(super) async fn checkpoint(
        writer: &Arc<Mutex<Self>>,
        server: &Arc<Server>,
        trigger: Trigger,
    ) -> Result<()> {
        // The blocking job owns the writer guard. Cancelling a client (including
        // on shutdown) cannot let a late rename clobber a newer checkpoint.
        let mut writer = Arc::clone(writer).lock_owned().await;
        let server = Arc::clone(server);
        tokio::task::spawn_blocking(move || {
            let registry = server.registry.blocking_lock();
            if let Some(last) = &writer.committed
                && last.topology == registry.topology
                && (trigger == Trigger::Mutation
                    || (trigger == Trigger::Tick
                        && registry.revisions().eq(last.revisions.iter().copied())))
            {
                return Ok(());
            }
            let (snapshot, stamp) = registry.snapshot()?;
            drop(registry); // No JSON encoding, fsync or disk I/O under the model lock.
            writer.store.save(&snapshot)?;
            writer.committed = Some(stamp);
            Ok(())
        })
        .await
        .context("checkpoint worker stopped")?
    }
}
