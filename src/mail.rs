//! Addressed records on the inbox stream. A cursor is local to one recipient
//! and one daemon lifetime; it is not an agent timestamp or a pane revision.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::agent::AgentEvent;

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Mail {
    pub sequence: u64,
    pub from: u64,
    pub to: u64,
    #[serde(flatten)]
    pub body: MailBody,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MailBody {
    Text {
        text: String,
    },
    Report {
        event: Arc<AgentEvent>,
        report: String,
    },
}
