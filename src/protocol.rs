//! Local, versioned NDJSON protocol. See `PROTOCOL.md` for the wire contract.

mod frame;
mod graphics;
pub(crate) use frame::FrameCursor;
pub use frame::{Frame, Link, Marks, Paint, Row, Run, Style};
pub use graphics::{
    GRAPHIC_CELL_HEIGHT, GRAPHIC_CELL_WIDTH, GraphicImage, MAX_GRAPHICS_BYTES, MAX_IMAGE_BYTES,
    MAX_IMAGE_DIMENSION, MAX_PLACEMENTS, Placement,
};

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use crate::{Axis, Layout, TermMode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::agent::{AgentEvent, Observation};
use crate::config::SettlingRules;
use crate::conversation::{ConversationControls, ConversationItem, ConversationUpdate};
use crate::handoff::{HandoffInput, HandoffPayload};
use crate::mail::Mail;
use crate::schedule::Schedule;
use crate::surface::{TreeInput, TreePatch, UiTree};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
}

pub const VERSION: Version = Version {
    major: 1,
    minor: 12,
};
// Old-format frames and terminal stream endings retain their original envelope.
const STREAM_VERSION: Version = Version { major: 1, minor: 0 };
const GRAPHICS_VERSION: Version = Version { major: 1, minor: 4 };
const TREE_VERSION: Version = Version { major: 1, minor: 8 };
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

fn default_cols() -> u16 {
    80
}
fn default_rows() -> u16 {
    24
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    CoreInfo {
        #[serde(default)]
        challenge: Option<[u8; 32]>,
    },
    List,
    SetSettled {
        session: u64,
        settled: bool,
    },
    UndoSettlement {
        session: u64,
        token: u64,
    },
    SetPinned {
        session: u64,
        pinned: bool,
    },
    SetAutoSettleDisabled {
        session: u64,
        disabled: bool,
    },
    SetStopOnSettle {
        session: u64,
        pane: Option<u64>,
        enabled: bool,
    },
    GetSettlingRules,
    SetSettlingRules {
        rules: SettlingRules,
    },
    LinkPullRequest {
        session: u64,
        link: PullRequestLink,
    },
    SetNativeUi {
        enabled: bool,
    },
    /// Private foreground-shell lease, not a viewer subscription. `env` is
    /// transient launch context; never include it in inspect or a checkpoint.
    LaunchHarness {
        token: String,
        harness: String,
        executable: PathBuf,
        cwd: PathBuf,
        env: BTreeMap<String, String>,
    },
    CloseForeground {
        session: u64,
        pane: u64,
        launch: u64,
    },
    ForegroundInput {
        session: u64,
        pane: u64,
        launch: u64,
        input: Input,
    },
    Create {
        name: String,
        repo: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        adapter: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tsp: bool,
        #[serde(default)]
        command: Vec<String>,
        #[serde(default = "default_cols")]
        cols: u16,
        #[serde(default = "default_rows")]
        rows: u16,
    },
    CreateAcp {
        name: String,
        cwd: Option<PathBuf>,
        repo: Option<PathBuf>,
        #[serde(default)]
        command: Vec<String>,
    },
    /// Separate opt-in: an older daemon must not ignore the translator and
    /// silently start its default omp session or a raw CLI in ACP mode.
    CreateAcpAdapter {
        name: String,
        cwd: Option<PathBuf>,
        repo: Option<PathBuf>,
        adapter: AcpAdapter,
        #[serde(default)]
        command: Vec<String>,
    },
    Prompt {
        session: u64,
        pane: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch: Option<u64>,
        text: String,
    },
    AnswerPermission {
        session: u64,
        pane: Option<u64>,
        request_key: u64,
        option_id: String,
    },
    CancelTurn {
        session: u64,
        pane: Option<u64>,
        turn_id: u64,
    },
    SetModel {
        session: u64,
        pane: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch: Option<u64>,
        model_id: String,
    },
    SubscribeConversation {
        session: u64,
        pane: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        controls: bool,
    },
    SubscribeTree {
        session: u64,
        pane: Option<u64>,
    },
    TreeInput {
        session: u64,
        pane: u64,
        tree_id: u64,
        node: u64,
        input: TreeInput,
    },
    Kill {
        session: u64,
    },
    Inspect {
        session: u64,
    },
    Split {
        session: u64,
        pane: Option<u64>,
        axis: Axis,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        adapter: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tsp: bool,
        #[serde(default)]
        command: Vec<String>,
    },
    ClosePane {
        session: u64,
        pane: Option<u64>,
    },
    CloseSplitPane {
        session: u64,
        pane: u64,
        launch: Option<u64>,
    },
    Respawn {
        session: u64,
        pane: Option<u64>,
    },
    Attach {
        session: u64,
        pane: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        graphics: bool,
    },
    Subscribe,
    Handoff {
        source: u64,
        name: String,
        harness: String,
        #[serde(flatten)]
        input: HandoffInput,
    },
    SendMessage {
        from: u64,
        to: u64,
        text: String,
    },
    Inbox {
        session: u64,
        #[serde(default)]
        after: u64,
    },
    SpawnHelper {
        coordinator: u64,
        name: String,
        harness: String,
        task: String,
        repo: Option<PathBuf>,
    },
    HelperStart {
        run: String,
    },
    HelperReport {
        run: String,
        report: String,
    },
    ListSchedules,
    Observe {
        run: String,
        observation: Observation,
    },
    FollowLog {
        run: String,
        path: PathBuf,
    },
    Detach,
    Input {
        session: u64,
        pane: Option<u64>,
        input: Input,
    },
    Resize {
        session: u64,
        pane: Option<u64>,
        cols: u16,
        rows: u16,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Input {
    Text { text: String },
    Key { key: Key },
    Bytes { bytes: Vec<u8> },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Key {
    Up,
    Down,
    Right,
    Left,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    Enter,
    Tab,
    BackTab,
    Backspace,
    Escape,
    Interrupt,
}

impl Input {
    pub fn into_bytes(self, modes: impl FnOnce() -> TermMode) -> Vec<u8> {
        match self {
            Self::Text { text } => text.into_bytes(),
            Self::Bytes { bytes } => bytes,
            Self::Key { key } => {
                let app = modes().contains(TermMode::APP_CURSOR);
                let bytes: &[u8] = match key {
                    Key::Up if app => b"\x1bOA",
                    Key::Down if app => b"\x1bOB",
                    Key::Right if app => b"\x1bOC",
                    Key::Left if app => b"\x1bOD",
                    Key::Home if app => b"\x1bOH",
                    Key::End if app => b"\x1bOF",
                    Key::Up => b"\x1b[A",
                    Key::Down => b"\x1b[B",
                    Key::Right => b"\x1b[C",
                    Key::Left => b"\x1b[D",
                    Key::Home => b"\x1b[H",
                    Key::End => b"\x1b[F",
                    Key::Insert => b"\x1b[2~",
                    Key::Delete => b"\x1b[3~",
                    Key::PageUp => b"\x1b[5~",
                    Key::PageDown => b"\x1b[6~",
                    Key::Enter => b"\r",
                    Key::Tab => b"\t",
                    Key::BackTab => b"\x1b[Z",
                    Key::Backspace => b"\x7f",
                    Key::Escape => b"\x1b",
                    Key::Interrupt => b"\x03",
                };
                bytes.to_vec()
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: u64,
    pub name: String,
    pub pane: u64,
    pub worktree: Option<PathBuf>,
    /// Any running primary. Absent from a 1.0 peer; absence is not "stopped".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    #[serde(default)]
    pub settlement: Settlement,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settlement {
    pub settled_at_ms: Option<u64>,
    pub reactivated_at_ms: Option<u64>,
    pub pinned: bool,
    pub auto_settle_disabled: bool,
    /// Present only while undo is available; tokens are scoped to this session.
    pub undo: Option<SettlementUndo>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettlementUndo {
    pub token: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestLink {
    /// Canonical GitHub owner/repository.
    pub repository: String,
    pub number: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneMode {
    #[default]
    Terminal,
    Acp,
}

impl PaneMode {
    fn is_terminal(&self) -> bool {
        *self == Self::Terminal
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpAdapter {
    Claude,
    Codex,
}

impl AcpAdapter {
    pub fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

/// Durable identity and launch recipe; never the process environment or PID.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaneMetadata {
    pub id: u64,
    #[serde(default, skip_serializing_if = "PaneMode::is_terminal")]
    pub mode: PaneMode,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tsp: bool,
    pub command: Vec<String>,
    pub default_shell: bool,
    pub cwd: PathBuf,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// Stdio translator selection, never a Phase 1 observation binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_adapter: Option<AcpAdapter>,
}

/// An ephemeral child over a terminal, not its primary or respawn recipe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundInfo {
    pub id: u64,
    pub harness: String,
    pub cwd: PathBuf,
    pub mode: PaneMode,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PaneInfo {
    #[serde(flatten)]
    pub metadata: PaneMetadata,
    pub running: bool,
    /// Positive evidence of a current native TSP surface, not the launch offer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tsp_visible: bool,
    /// Current reported model of the displayed process; not part of the launch recipe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<ForegroundInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<Arc<AgentEvent>>,
}

/// Only this helper's original pane can report to its spawning session.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct HelperLink {
    pub coordinator: u64,
    pub pane: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionDetails {
    #[serde(flatten)]
    pub info: SessionInfo,
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper: Option<HelperLink>,
    pub created_at_ms: u64,
    pub cols: u16,
    pub rows: u16,
    pub layout: Layout,
    pub panes: Vec<PaneInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_pull_request: Option<PullRequestLink>,
}

/// One atomic change to what a native pane viewer should present. A patch
/// never crosses trees; rows means use the independent terminal attachment.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TreeChange {
    Rows,
    Show { tree: UiTree },
    Patch { patch: TreePatch },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    CoreInfo {
        release: String,
        activity: crate::managed::Activity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<[u8; 32]>,
    },
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    Created {
        session: SessionInfo,
    },
    Session {
        session: SessionDetails,
    },
    Ok,
    SettlingRules {
        rules: SettlingRules,
    },
    LaunchRaw,
    Frame {
        frame: Frame,
    },
    Subscribed {
        states: Vec<Arc<AgentEvent>>,
    },
    ConversationSnapshot {
        session: u64,
        pane: u64,
        revision: u64,
        items: Vec<Arc<ConversationItem>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        controls: Option<Arc<ConversationControls>>,
    },
    ConversationControls {
        session: u64,
        pane: u64,
        controls: Arc<ConversationControls>,
    },
    ConversationUpdate {
        session: u64,
        pane: u64,
        revision: u64,
        change: Arc<ConversationUpdate>,
    },
    TreeSnapshot {
        session: u64,
        pane: u64,
        revision: u64,
        tree: Option<UiTree>,
    },
    TreeUpdate {
        session: u64,
        pane: u64,
        revision: u64,
        change: Arc<TreeChange>,
    },
    AgentEvent {
        event: Arc<AgentEvent>,
    },
    AgentCleared {
        session: u64,
        pane: u64,
    },
    HandedOff {
        session: SessionInfo,
        payload: HandoffPayload,
    },
    Sent {
        sequence: u64,
    },
    InboxReady {
        session: u64,
        after: u64,
    },
    Delivery {
        message: Arc<Mail>,
    },
    InboxClosed {
        session: u64,
    },
    Schedules {
        schedules: Arc<[Schedule]>,
    },
    Detached,
    Ended,
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug)]
pub struct ProtocolError {
    pub code: &'static str,
    message: String,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProtocolError {}

impl From<io::Error> for ProtocolError {
    fn from(err: io::Error) -> Self {
        Self {
            code: "io_error",
            message: err.to_string(),
        }
    }
}

impl From<serde_json::Error> for ProtocolError {
    fn from(err: serde_json::Error) -> Self {
        Self {
            code: "invalid_message",
            message: err.to_string(),
        }
    }
}

#[derive(Deserialize)]
struct Header {
    version: Version,
}

fn decode<T: DeserializeOwned>(line: &[u8]) -> Result<(Version, T), ProtocolError> {
    // Inspect only the version before invoking this major's payload schema.
    // Unknown header fields (including large frame payloads) are skipped in place.
    let line = std::str::from_utf8(line).map_err(|e| ProtocolError {
        code: "invalid_message",
        message: e.to_string(),
    })?;
    let Header { version } = serde_json::from_str(line)?;
    if version.major != VERSION.major {
        return Err(ProtocolError {
            code: "unsupported_version",
            message: format!(
                "unsupported protocol major {} (peer {}.{}; expected {}.{})",
                version.major, version.major, version.minor, VERSION.major, VERSION.minor
            ),
        });
    }
    Ok((version, serde_json::from_str(line)?))
}

async fn read_message<T: DeserializeOwned>(
    reader: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
) -> Result<Option<(Version, T)>, ProtocolError> {
    let mut partial = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return if partial.is_empty() {
                Ok(None)
            } else {
                Err(ProtocolError {
                    code: "invalid_message",
                    message: "EOF before NDJSON line terminator".into(),
                })
            };
        }
        let newline = chunk.iter().position(|&b| b == b'\n');
        let len = newline.unwrap_or(chunk.len());
        if len > limit - partial.len() {
            return Err(ProtocolError {
                code: "message_too_large",
                message: format!("NDJSON message exceeds {limit} bytes"),
            });
        }
        if newline.is_some() {
            let message = if partial.is_empty() {
                decode(&chunk[..len])
            } else {
                partial.extend_from_slice(&chunk[..len]);
                decode(&partial)
            };
            reader.consume(len + 1);
            return message.map(Some);
        }
        partial.extend_from_slice(chunk);
        reader.consume(len);
    }
}

/// Read one complete request. EOF between records is `Ok(None)`. Close on error;
/// do not cancel a partially consumed read and start another on this reader.
pub async fn read_request(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<Request>, ProtocolError> {
    Ok(read_message(reader, MAX_REQUEST_BYTES)
        .await?
        .map(|(_, request)| request))
}

/// As `read_request`, but snapshots may exceed the one-MiB request limit.
pub async fn read_reply(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<Reply>, ProtocolError> {
    Ok(read_versioned_reply(reader).await?.map(|(_, reply)| reply))
}

/// Read one reply together with the protocol version declared by that record.
pub async fn read_versioned_reply(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<(Version, Reply)>, ProtocolError> {
    read_message(reader, usize::MAX).await
}

#[derive(Serialize)]
struct Envelope<'a, T> {
    version: Version,
    #[serde(flatten)]
    message: &'a T,
}

struct LineBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for LineBuffer {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        if chunk.len() > self.limit - self.bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "NDJSON message exceeds size limit",
            ));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn write_message<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &T,
    limit: usize,
    version: Version,
) -> io::Result<()> {
    let mut line = LineBuffer {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut line, &Envelope { version, message })?;
    line.bytes.push(b'\n');
    writer.write_all(&line.bytes).await?;
    writer.flush().await
}

pub async fn write_request(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &Request,
) -> io::Result<()> {
    write_message(writer, message, MAX_REQUEST_BYTES, VERSION).await
}

pub async fn write_reply(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &Reply,
) -> io::Result<()> {
    let version = match message {
        Reply::Frame { frame }
            if frame.keyboard_flags == 0
                && frame.placements.is_empty()
                && frame.images.is_empty() =>
        {
            STREAM_VERSION
        }
        Reply::Frame { .. } => GRAPHICS_VERSION,
        Reply::TreeSnapshot { .. } | Reply::TreeUpdate { .. } => TREE_VERSION,
        Reply::Detached | Reply::Ended => STREAM_VERSION,
        _ => VERSION,
    };
    write_message(writer, message, usize::MAX, version).await
}

#[cfg(test)]
mod tests;
