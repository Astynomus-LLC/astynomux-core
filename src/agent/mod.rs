//! Harness boundaries. An adapter describes what it saw, never which pane to
//! mutate. The daemon binds an observation to a terminal generation, timestamps
//! the transition and publishes the same `AgentEvent` for every consumer.

mod claude;
mod codex;
pub mod lines;
mod opencode;
mod pi;
mod screen;
pub use screen::Screen;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const ADAPTER_ENV: &str = "ASTYNOMUX_ADAPTER";
pub const RUN_ENV: &str = "ASTYNOMUX_RUN";
pub const SOCKET_ENV: &str = "ASTYNOMUX_SOCKET";

/// Agent activity, not PTY process status. Done ends a turn, not the pane.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Working,
    WaitingForInput,
    Done,
    Blocked,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Low,
}

/// A normalized sample. No prompt, tool arguments, transcript, or grid text.
/// Phase 3 ACP maps session activity, permission requests and turn results to
/// this input at the host boundary, not to a parallel client-facing protocol.
#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    pub state: AgentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Observation {
    pub fn new(state: AgentState) -> Self {
        Self {
            state,
            detail: None,
        }
    }

    pub fn reason(state: AgentState, detail: impl Into<String>) -> Self {
        Self {
            state,
            detail: Some(detail.into()),
        }
    }
}

/// One last transition per classified pane; also the exact live event payload.
#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentEvent {
    pub session: u64,
    pub pane: u64,
    pub previous: Option<AgentState>,
    pub state: AgentState,
    pub timestamp_ms: u64,
    /// Open identifier: consumers need not know every producer.
    pub source: String,
    pub confidence: Confidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// No sample is preferable to guessing. Grid and native adapters have exactly
/// the same output and no capability to launch a child, send input or own a PTY.
pub trait Adapter: Sync {
    type Input: ?Sized;
    fn observe(&self, input: &Self::Input) -> Option<Observation>;
}

/// Registration is local to the adapter package. There is no harness dispatch
/// in the session manager, event bus, watcher, or terminal emulator.
pub fn native(name: &str) -> Option<&'static dyn Adapter<Input = Value>> {
    match name {
        "claude" => Some(&claude::Claude),
        "codex" => Some(&codex::Codex),
        "pi" => Some(&pi::Pi),
        "opencode" => Some(&opencode::OpenCode),
        _ => None,
    }
}
