//! Ordered, harness-independent conversation data. Item IDs are local to a
//! conversation and remain stable as its messages stream and its tools progress.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Agent,
    Thought,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ToolLocation {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ToolCall {
    pub tool_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Arc<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ToolStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Arc<Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<ToolLocation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionIntent {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct PermissionOption {
    pub id: String,
    pub label: String,
    pub intent: PermissionIntent,
}

/// Recorded only after the host has sent the response to the agent. An
/// unanswered item in a saved transcript is not authority to answer it.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PermissionOutcome {
    Selected { option_id: String },
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ModelChoice {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ModelState {
    pub current: String,
    pub choices: Vec<ModelChoice>,
}

/// Live input availability, distinct from both the process lifetime and the
/// agent's global activity classification. Never restored from a checkpoint.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TurnState {
    Ready,
    /// The harness requested a decision outside a client-started prompt.
    AwaitingPermission,
    Running {
        turn_id: u64,
    },
    Cancelling {
        turn_id: u64,
    },
    Interrupted,
    SwitchingModel,
    #[default]
    Stopped,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct ConversationControls {
    pub turn: TurnState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Arc<ModelState>>,
    /// Keys that can currently be answered. An empty list explicitly grants
    /// no authority; an absent list is the legacy controls shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_keys: Option<Vec<u64>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanPriority {
    High,
    Medium,
    Low,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct PlanEntry {
    pub text: String,
    pub priority: PlanPriority,
    pub status: PlanStatus,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItem {
    Message {
        id: u64,
        role: Role,
        text: String,
    },
    Tool {
        id: u64,
        #[serde(flatten)]
        call: Arc<ToolCall>,
    },
    Diff {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_id: Option<String>,
        path: String,
        before: Option<Arc<str>>,
        after: Arc<str>,
        /// True only when the host observed a successful write. A tool's
        /// proposed/reported diff is not evidence of a write to local disk.
        written: bool,
    },
    Permission {
        id: u64,
        request_key: u64,
        /// Refers to the tool row carrying the operation's name, args, etc.
        tool_id: String,
        options: Vec<PermissionOption>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<PermissionOutcome>,
    },
    Plan {
        id: u64,
        entries: Vec<PlanEntry>,
    },
}

impl ConversationItem {
    pub fn id(&self) -> u64 {
        match self {
            Self::Message { id, .. }
            | Self::Tool { id, .. }
            | Self::Diff { id, .. }
            | Self::Permission { id, .. }
            | Self::Plan { id, .. } => *id,
        }
    }
}

/// A put replaces the item in its original position, or appends it if new.
/// An append targets a previously published message and contains only new text.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationUpdate {
    Put { item: Arc<ConversationItem> },
    AppendText { id: u64, text: String },
}

#[derive(Debug, Default)]
pub struct Transcript {
    items: Vec<Arc<ConversationItem>>,
    positions: HashMap<u64, usize>,
}

impl Transcript {
    pub fn from_snapshot(items: Vec<Arc<ConversationItem>>) -> Result<Self> {
        let mut positions = HashMap::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            ensure!(item.id() != 0, "zero conversation item ID");
            ensure!(
                positions.insert(item.id(), i).is_none(),
                "duplicate conversation item ID {}",
                item.id()
            );
        }
        Ok(Self { items, positions })
    }

    pub fn snapshot(&self) -> Vec<Arc<ConversationItem>> {
        self.items.clone()
    }

    /// Apply the next ordered change. Consumers must start at its base
    /// snapshot and resubscribe if they miss a revision or receive an invalid delta.
    pub fn apply(&mut self, change: &ConversationUpdate) -> Result<()> {
        match change {
            ConversationUpdate::Put { item } => {
                ensure!(item.id() != 0, "zero conversation item ID");
                let pos = self.positions.entry(item.id()).or_insert(self.items.len());
                if *pos == self.items.len() {
                    self.items.push(Arc::clone(item));
                } else {
                    self.items[*pos] = Arc::clone(item);
                }
            }
            ConversationUpdate::AppendText { id, text } => {
                let &pos = self
                    .positions
                    .get(id)
                    .context("append_text on unknown item")?;
                let item = &mut self.items[pos];
                let ConversationItem::Message { text: body, .. } = Arc::make_mut(item) else {
                    bail!("append_text must target a message");
                };
                body.push_str(text);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_preserves_positions_and_prior_snapshot() {
        let message = |id, body: &str| {
            Arc::new(ConversationItem::Message {
                id,
                role: Role::Agent,
                text: body.to_owned(),
            })
        };
        let base = vec![message(12, "first"), message(3, "second")];
        let mut restored = Transcript::from_snapshot(base.clone()).unwrap();
        let changes = [
            ConversationUpdate::AppendText {
                id: 12,
                text: "!".into(),
            },
            ConversationUpdate::Put {
                item: message(3, "replacement"),
            },
        ];
        for change in changes {
            let wire = serde_json::to_vec(&change).unwrap();
            restored
                .apply(&serde_json::from_slice(&wire).unwrap())
                .unwrap();
        }
        assert_eq!(
            restored.snapshot(),
            [message(12, "first!"), message(3, "replacement")]
        );
        assert_eq!(base, [message(12, "first"), message(3, "second")]);
        assert!(Transcript::from_snapshot(vec![base[0].clone(), base[0].clone()]).is_err());
        assert!(
            restored
                .apply(&ConversationUpdate::AppendText {
                    id: 999,
                    text: "late".into()
                })
                .is_err()
        );
    }
}
