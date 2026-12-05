//! Translation boundary: agent message IDs, patch semantics and content block
//! wrappers stop here. The daemon and its clients consume conversation changes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::conversation::{
    ConversationItem, ConversationUpdate, PermissionIntent, PermissionOption, PlanEntry,
    PlanPriority, PlanStatus, Role, ToolCall, ToolLocation, ToolStatus,
};

#[derive(Default)]
pub(super) struct Normalizer {
    cwd: PathBuf,
    last_id: u64,
    turn: u64,
    messages: HashMap<(Role, String), u64>,
    anonymous: Option<(Role, u64)>,
    tools: HashMap<String, ToolRow>,
    edits: HashMap<PathBuf, Vec<EditRow>>,
    plan: Option<u64>,
}

struct ToolRow {
    id: u64,
    call: Arc<ToolCall>,
    has_raw_result: bool,
}

struct EditRow {
    turn: u64,
    item: Arc<ConversationItem>,
}

// Only supported ACP fields are projected. In particular, optional null tool
// fields are sparse, *not* instructions to clear previously received data.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolPatch {
    tool_call_id: String,
    name: Option<String>,
    title: Option<String>,
    kind: Option<String>,
    raw_input: Option<Value>,
    status: Option<ToolStatus>,
    raw_output: Option<Value>,
    locations: Option<Vec<ToolLocation>>,
    content: Option<Vec<ToolContent>>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolContent {
    Content {
        content: Content,
    },
    #[serde(rename_all = "camelCase")]
    Diff {
        path: String,
        old_text: Option<String>,
        new_text: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Content {
    Text {
        text: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chunk {
    message_id: Option<String>,
    content: Content,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Permission {
    tool_call: ToolPatch,
    options: Vec<Choice>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Choice {
    option_id: String,
    name: String,
    kind: PermissionIntent,
}

#[derive(Deserialize)]
struct Plan {
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    content: String,
    priority: PlanPriority,
    status: PlanStatus,
}

fn put(item: ConversationItem) -> ConversationUpdate {
    ConversationUpdate::Put {
        item: Arc::new(item),
    }
}

impl Normalizer {
    pub(super) fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            ..Self::default()
        }
    }

    fn id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    pub(super) fn start_turn(&mut self, text: String) -> Vec<ConversationUpdate> {
        self.turn += 1;
        self.messages.clear();
        self.anonymous = None;
        vec![put(ConversationItem::Message {
            id: self.id(),
            role: Role::User,
            text,
        })]
    }

    pub(super) fn update(&mut self, update: Value) -> Result<Vec<ConversationUpdate>> {
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .context("missing sessionUpdate")?;
        let role = match kind {
            "agent_message_chunk" => Some(Role::Agent),
            "agent_thought_chunk" => Some(Role::Thought),
            "user_message_chunk" => Some(Role::User),
            _ => None,
        };
        if let Some(role) = role {
            return Ok(self.chunk(role, serde_json::from_value(update)?));
        }
        match kind {
            "tool_call" | "tool_call_update" => {
                let initial = kind == "tool_call";
                Ok(self.tool(serde_json::from_value(update)?, initial))
            }
            "plan" => {
                let plan: Plan = serde_json::from_value(update)?;
                let id = match self.plan {
                    Some(id) => id,
                    None => {
                        let id = self.id();
                        self.plan = Some(id);
                        id
                    }
                };
                self.anonymous = None;
                let entries = plan
                    .entries
                    .into_iter()
                    .map(|e| PlanEntry {
                        text: e.content,
                        priority: e.priority,
                        status: e.status,
                    })
                    .collect();
                Ok(vec![put(ConversationItem::Plan { id, entries })])
            }
            // E.g. omp's available_commands_update and current_mode_update
            // describe capabilities/configuration, not conversation items.
            _ => Ok(Vec::new()),
        }
    }

    fn chunk(&mut self, role: Role, chunk: Chunk) -> Vec<ConversationUpdate> {
        let Content::Text { text } = chunk.content else {
            return Vec::new();
        };
        if text.is_empty() {
            return Vec::new();
        }
        let id = if let Some(message_id) = chunk.message_id {
            self.anonymous = None;
            let key = (role, message_id);
            if let Some(&id) = self.messages.get(&key) {
                return vec![ConversationUpdate::AppendText { id, text }];
            }
            let id = self.id();
            self.messages.insert(key, id);
            id
        } else {
            if let Some((previous, id)) = self.anonymous
                && previous == role
            {
                return vec![ConversationUpdate::AppendText { id, text }];
            }
            let id = self.id();
            self.anonymous = Some((role, id));
            id
        };
        vec![put(ConversationItem::Message { id, role, text })]
    }

    pub(super) fn permission(
        &mut self,
        request_key: u64,
        params: Value,
    ) -> Result<(Vec<ConversationUpdate>, ConversationItem)> {
        let request: Permission = serde_json::from_value(params)?;
        // Distinct user-visible options must identify distinct wire outcomes.
        let mut ids = std::collections::HashSet::with_capacity(request.options.len());
        anyhow::ensure!(
            request.options.iter().all(|c| ids.insert(&c.option_id)),
            "duplicate permission option id"
        );
        let tool_id = request.tool_call.tool_call_id.clone();
        // A permission can precede tool_call or carry a sparse patch for a
        // tool already known. Publish its actual context before referring to it.
        let changes = self.tool(request.tool_call, false);
        let options = request
            .options
            .into_iter()
            .map(|c| PermissionOption {
                id: c.option_id,
                label: c.name,
                intent: c.kind,
            })
            .collect();
        let row = ConversationItem::Permission {
            id: self.id(),
            request_key,
            tool_id,
            options,
            outcome: None,
        };
        Ok((changes, row))
    }

    fn tool(&mut self, patch: ToolPatch, initial: bool) -> Vec<ConversationUpdate> {
        self.anonymous = None;
        let tool_id = patch.tool_call_id;
        let mut changes = Vec::new();
        let mut text: Option<String> = None;
        let mut diffs = Vec::new();
        let has_content = patch.content.is_some();
        for block in patch.content.unwrap_or_default() {
            match block {
                ToolContent::Content {
                    content: Content::Text { text: block },
                } if patch.raw_output.is_none() => {
                    if let Some(text) = &mut text {
                        text.push('\n');
                        text.push_str(&block);
                    } else {
                        text = Some(block);
                    }
                }
                ToolContent::Diff {
                    path,
                    old_text,
                    new_text,
                } => diffs.push((path, old_text, new_text)),
                _ => {}
            }
        }
        let fresh = !self.tools.contains_key(&tool_id);
        if fresh {
            let row = ToolRow {
                id: self.id(),
                call: Arc::new(ToolCall {
                    tool_id: tool_id.clone(),
                    name: None,
                    title: None,
                    kind: None,
                    arguments: None,
                    status: None,
                    result: None,
                    locations: Vec::new(),
                }),
                has_raw_result: false,
            };
            self.tools.insert(tool_id.clone(), row);
        }
        let row = self.tools.get_mut(&tool_id).unwrap();
        let call = Arc::make_mut(&mut row.call);
        let status = patch
            .status
            .or_else(|| (initial && call.status.is_none()).then_some(ToolStatus::Pending));
        // A raw result is authoritative; otherwise the current content array
        // supplies the text result. A replacement empty array clears that
        // fallback, whereas an omitted content field preserves it.
        let result = if let Some(value) = patch.raw_output {
            row.has_raw_result = true;
            Some(Some(Arc::new(value)))
        } else if !row.has_raw_result && has_content {
            Some(text.map(|s| Arc::new(Value::String(s))))
        } else {
            None
        };
        // | (not ||) applies every supplied field, including on a repeated
        // tool_call. A late update may arrive with only the tool ID and status.
        let changed = replace(&mut call.name, patch.name)
            | replace(&mut call.title, patch.title)
            | replace(&mut call.kind, patch.kind)
            | replace(&mut call.arguments, patch.raw_input.map(Arc::new))
            | replace(&mut call.status, status);
        let result_changed = if let Some(next) = result
            && call.result != next
        {
            call.result = next;
            true
        } else {
            false
        };
        let locations_changed = if let Some(locations) = patch.locations
            && locations != call.locations
        {
            call.locations = locations;
            true
        } else {
            false
        };
        if fresh || changed || result_changed || locations_changed {
            changes.push(put(ConversationItem::Tool {
                id: row.id,
                call: Arc::clone(&row.call),
            }));
        }
        for (path, before, after) in diffs {
            changes.extend(self.edit(Some(&tool_id), path, before, after));
        }
        changes
    }

    /// Called only *after* the local filesystem write succeeds.
    pub(super) fn wrote_file(
        &mut self,
        path: String,
        before: Option<String>,
        after: String,
    ) -> Vec<ConversationUpdate> {
        self.anonymous = None;
        self.edit(None, path, before, after).into_iter().collect()
    }

    fn edit(
        &mut self,
        report: Option<&str>,
        path: String,
        before: Option<String>,
        after: String,
    ) -> Option<ConversationUpdate> {
        // omp can send the tool argument's cwd-relative spelling in diff
        // content even though the corresponding fs request is absolute.
        let path = self.cwd.join(path);
        let rows = self.edits.entry(path.clone()).or_default();
        let mut counterpart = None;
        let mut ambiguous = false;
        for (index, row) in rows.iter().enumerate().rev() {
            let ConversationItem::Diff {
                tool_id,
                before: old,
                after: new,
                written,
                ..
            } = row.item.as_ref()
            else {
                unreachable!()
            };
            if before.as_deref() != old.as_deref() || after != new.as_ref() {
                continue;
            }
            // A tool may repeat its complete content in successive updates.
            if report.is_some() && tool_id.as_deref() == report {
                return None;
            }
            // Without a call ID on fs requests, associate only matching
            // before/after images, one report per write in the same turn.
            if row.turn == self.turn
                && ((report.is_none() && !written) || (report.is_some() && tool_id.is_none()))
            {
                ambiguous |= counterpart.is_some();
                counterpart = Some(index);
            }
        }
        // Two tools may propose the same edit. An unlabelled host write
        // does not tell us which one (if either) was allowed to execute.
        if let Some(index) = counterpart
            && !ambiguous
        {
            let row = &mut rows[index];
            let ConversationItem::Diff {
                tool_id, written, ..
            } = Arc::make_mut(&mut row.item)
            else {
                unreachable!()
            };
            if let Some(call) = report {
                *tool_id = Some(call.to_owned());
            } else {
                *written = true;
            }
            return Some(ConversationUpdate::Put {
                item: Arc::clone(&row.item),
            });
        }
        self.last_id += 1;
        let item = Arc::new(ConversationItem::Diff {
            id: self.last_id,
            tool_id: report.map(str::to_owned),
            path: path.to_string_lossy().into_owned(),
            before: before.map(Into::into),
            after: after.into(),
            written: report.is_none(),
        });
        rows.push(EditRow {
            turn: self.turn,
            item: Arc::clone(&item),
        });
        Some(ConversationUpdate::Put { item })
    }
}

fn replace<T: PartialEq>(field: &mut Option<T>, next: Option<T>) -> bool {
    if next.is_some() && *field != next {
        *field = next;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests;
