//! Claude Code's bidirectional stream-json SDK protocol (2.1.325). Hooks are
//! observations, not this interface's permission or result channel.
use std::collections::{HashMap, VecDeque};

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use tokio::process::Command;

use super::Output;

// This is ACP's process-local session handle, not a Claude resume handle. The
// SDK handshake doesn't return a native session_id; the CLI assigns its own.
const SESSION: &str = "claude";
const INIT: &str = "astynomux:initialize";

#[derive(Default)]
pub(super) struct Claude {
    initializing: Option<Value>,
    open: bool,
    session_id: Option<String>,
    turn: Option<Turn>,
    tools: HashMap<String, ActiveTool>,
    permissions: HashMap<String, Value>, // native request ID -> exact original input
    startup_requests: Vec<Value>,
}

struct Turn {
    id: Value,
    uuid: String,
    bound: bool,
    spoke: bool,
    stream: Option<Stream>,
    terminal: Option<Value>,
}

struct ActiveTool {
    file: FileTool,
    independent: bool,
    missing_before_approval: Option<String>,
}

struct Stream {
    message: String,
    // One API message may produce several SDK assistant records, even two
    // consecutive text blocks with identical text. Retire blocks in order,
    // not by comparing the final message or result to the last text emitted.
    blocks: VecDeque<TextBlock>,
}

struct TextBlock {
    index: u64,
    thought: bool,
    emitted: String,
}

#[derive(Clone, Copy)]
enum FileTool {
    Write,
    Edit,
    Other,
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .with_context(|| format!("missing Claude {key}"))
}

fn uuid() -> Result<String> {
    let word = || getrandom::u64().map_err(|e| anyhow!("Claude prompt UUID: {e}"));
    let (a, b) = (word()?, word()?);
    Ok(format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0xfff,
        0x8000 | ((b >> 48) & 0x3fff),
        b & 0xffffffffffff
    ))
}

fn native_reply(out: &mut Output, id: &str, result: Value) {
    out.send(json!({"type":"control_response", "response":{
        "subtype":"success", "request_id":id, "response":result}}));
}

fn native_error(out: &mut Output, id: &str, message: &str) {
    out.send(json!({"type":"control_response", "response":{
        "subtype":"error", "request_id":id, "error":message}}));
}

impl Claude {
    pub(super) fn configure(cmd: &mut Command) {
        cmd.args([
            "--print",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
        ])
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL", "1")
        .env("CLAUDE_CODE_ENABLE_TELEMETRY", "0")
        .env("OTEL_SDK_DISABLED", "true");
    }

    pub(super) async fn host(&mut self, mut msg: Value, out: &mut Output) -> Result<()> {
        let id = msg["id"].take();
        match msg["method"].as_str() {
            Some("initialize") => {
                self.initializing = Some(id);
                out.send(json!({"type":"control_request", "request_id":INIT, "request":{"subtype":"initialize"}}));
            }
            Some("session/new") => {
                self.open = true;
                out.reply(id, json!({"sessionId":SESSION}))?;
                for request in std::mem::take(&mut self.startup_requests) {
                    self.request(request, out).await?;
                }
            }
            Some("session/prompt") => {
                ensure!(self.turn.is_none(), "Claude prompt already active");
                let uuid = uuid()?;
                let text = field(&msg["params"]["prompt"][0], "text")?;
                out.send(
                    json!({"type":"user", "uuid":uuid, "origin":{"kind":"human"},
                    "parent_tool_use_id":null, "message":{"role":"user", "content":text}}),
                );
                self.turn = Some(Turn {
                    id,
                    uuid,
                    bound: false,
                    spoke: false,
                    stream: None,
                    terminal: None,
                });
            }
            Some("session/cancel") => {
                if let Some(turn) = &self.turn
                    && turn.terminal.is_none()
                {
                    out.send(json!({"type":"control_request", "request_id":turn.uuid,
                        "request":{"subtype":"interrupt", "cancel_queued":true}}));
                }
            }
            Some(_) if !id.is_null() => out.fail(id, -32601, "Unsupported Claude SDK operation")?,
            Some(_) => {}
            None => {
                let Some((id, input)) =
                    id.as_str().and_then(|id| self.permissions.remove_entry(id))
                else {
                    // CLI withdrew the request while a local answer was in flight.
                    return Ok(());
                };
                let choice = &msg["result"]["outcome"];
                let result = match (choice["outcome"].as_str(), choice["optionId"].as_str()) {
                    (Some("selected"), Some("allow")) => {
                        json!({"behavior":"allow", "updatedInput":input})
                    }
                    (Some("selected"), Some("deny")) => {
                        json!({"behavior":"deny", "message":"User denied this tool call"})
                    }
                    _ => json!({"behavior":"deny", "message":"Permission request cancelled"}),
                };
                native_reply(out, &id, result);
                self.settle(out)?;
            }
        }
        Ok(())
    }

    pub(super) async fn native(&mut self, mut msg: Value, out: &mut Output) -> Result<()> {
        if let Some(session) = msg["session_id"].as_str() {
            match &self.session_id {
                Some(ours) if ours != session => return Ok(()),
                None if (msg["type"] == "system" && msg["subtype"] == "init")
                    || self.turn.as_ref().is_some_and(|t| {
                        msg["user_message_uuid"].as_str() == Some(t.uuid.as_str())
                    }) =>
                {
                    self.session_id = Some(session.to_owned());
                }
                _ => {}
            }
        }
        match field(&msg, "type")? {
            "control_response" => {
                let response = &mut msg["response"];
                let id = field(response, "request_id")?;
                if id == INIT {
                    let host = self
                        .initializing
                        .take()
                        .context("unexpected Claude initialize response")?;
                    if response["subtype"] == "success" && response["response"].is_object() {
                        if let Value::Array(requests) =
                            response["pending_permission_requests"].take()
                        {
                            self.startup_requests = requests;
                        }
                        out.reply(host, json!({"protocolVersion":1,"agentCapabilities":{}}))?;
                    } else {
                        out.fail(
                            host,
                            -32603,
                            response["error"]
                                .as_str()
                                .unwrap_or("Claude initialization failed"),
                        )?;
                    }
                } else if let Some(turn) = &self.turn
                    && id == turn.uuid
                    && response["subtype"] == "success"
                    && response["response"]["cancelled"]
                        .as_array()
                        .is_some_and(|ids| ids.iter().any(|v| v == id))
                {
                    // A queued message that the receipt actually removed never
                    // runs. Otherwise even a successful ACK is *not* a result.
                    let turn = self.turn.take().unwrap();
                    out.reply(turn.id, json!({"stopReason":"cancelled"}))?;
                }
            }
            "control_request" => self.request(msg, out).await?,
            "control_cancel_request" => {
                let id = field(&msg, "request_id")?;
                if self.permissions.remove(id).is_some() {
                    out.withdraw(json!(id))?;
                    self.settle(out)?;
                }
            }
            "result" if self.initializing.is_some() => {
                let id = self.initializing.take().unwrap();
                out.fail(id, -32603, result_error(&msg))?;
            }
            "assistant" | "stream_event" | "user" | "result" => self.content(msg, out)?,
            _ => {} // UI invalidation, usage, progress, system init, user replay, etc.
        }
        Ok(())
    }

    async fn request(&mut self, mut msg: Value, out: &mut Output) -> Result<()> {
        let id = field(&msg, "request_id")?.to_owned();
        let req = &mut msg["request"];
        if !self.open || req["subtype"] != "can_use_tool" {
            native_error(out, &id, "Unsupported Claude SDK request");
            return Ok(());
        }
        let tool_id = scoped_id(req, field(req, "tool_use_id")?);
        let name = field(req, "tool_name")?;
        if name == "AskUserQuestion" && !req["input"]["answers"].is_object() {
            // ACP permission buttons cannot collect structured answers. An
            // affirmative permission decision must never impersonate one.
            native_reply(
                out,
                &id,
                json!({"behavior":"deny", "message":"This host cannot collect structured answers"}),
            );
            return Ok(());
        }
        ensure!(req["input"].is_object(), "invalid Claude permission input");
        ensure!(
            !self.permissions.contains_key(&id),
            "duplicate live Claude permission request id"
        );
        let independent = self.turn.is_none() || !req["agent_id"].is_null();
        let mut tool = Self::tool(&mut self.tools, &tool_id, name, &req["input"], independent);
        // Unlike Write, Edit reports originalFile:"" for BOTH a new file and
        // an existing empty one. A real permission barrier is the one moment
        // we know this call hasn't executed. Never treat a denied/oversize/
        // non-UTF-8 snapshot as a missing file, or read after tool execution.
        if name == "Edit"
            && req["input"]["old_string"] == ""
            && let Some(path) = req["input"]["file_path"].as_str()
            && matches!(out.snapshot(path).await, Ok(None))
        {
            self.tools
                .get_mut(&tool_id)
                .unwrap()
                .missing_before_approval = Some(path.to_owned());
        }
        if let Some(title) = req["title"].as_str().or(req["description"].as_str()) {
            tool["title"] = json!(title);
        }
        self.permissions.insert(id.clone(), req["input"].take());
        // Suggestions are *policy changes*, not additional once-only choices.
        // Never install one or bypass the CLI's own allow/ask/deny evaluation.
        out.permission(
            SESSION,
            json!(id),
            tool,
            json!([
                {"optionId":"deny", "name":"Deny once", "kind":"reject_once"},
                {"optionId":"allow", "name":"Allow once", "kind":"allow_once"}
            ]),
        )
    }

    fn tool(
        tools: &mut HashMap<String, ActiveTool>,
        id: &str,
        name: &str,
        input: &Value,
        independent: bool,
    ) -> Value {
        let file = match name {
            "Edit" => FileTool::Edit,
            "Write" => FileTool::Write,
            _ => FileTool::Other,
        };
        tools.entry(id.to_owned()).or_insert(ActiveTool {
            file,
            independent,
            missing_before_approval: None,
        });
        let kind = match name {
            "Read" => "read",
            "Write" | "Edit" | "NotebookEdit" => "edit",
            "Glob" | "Grep" | "WebSearch" => "search",
            "WebFetch" => "fetch",
            "Bash" | "PowerShell" => "execute",
            _ => "other",
        };
        let mut tool =
            json!({"toolCallId":id,"name":name,"title":name,"kind":kind,"rawInput":input});
        if let Some(path) = input["file_path"].as_str() {
            tool["locations"] = json!([{"path":path}]);
        }
        tool
    }

    // A live background tool can ask independently of the foreground result.
    // Don't manufacture a denial. Actor requires settled permissions before
    // releasing a normal prompt; flush on the last answer or SDK withdrawal.
    // On abort Actor itself cancels every outstanding decision.
    fn settle(&mut self, out: &mut Output) -> Result<()> {
        let Some(result) = self.turn.as_ref().and_then(|t| t.terminal.as_ref()) else {
            return Ok(());
        };
        if !self.permissions.is_empty() && !aborted(result) {
            return Ok(());
        }
        let mut turn = self.turn.take().unwrap();
        let result = turn.terminal.take().unwrap();
        self.tools.retain(|_, t| t.independent);
        turn.finish(&result, out)
    }

    fn content(&mut self, mut msg: Value, out: &mut Output) -> Result<()> {
        let kind = field(&msg, "type")?;
        let main = msg["parent_tool_use_id"].is_null() && msg["agent_id"].is_null();
        if kind == "user" {
            // Replayed user text has already been recorded by Actor. Structured
            // output is on the *envelope*, not on each tool_result block.
            let mut structured = msg["tool_use_result"].take();
            if let Some(blocks) = msg["message"]["content"].as_array() {
                let mut results = blocks
                    .iter()
                    .filter(|b| b["type"] == "tool_result")
                    .peekable();
                if let Some(first) = results.next() {
                    let single = results.peek().is_none();
                    for b in std::iter::once(first).chain(results) {
                        let id = scoped_id(&msg, field(b, "tool_use_id")?);
                        let Some(tool) = self.tools.remove(&id) else {
                            continue;
                        };
                        let failed = b["is_error"] == true;
                        let status = if failed {
                            "failed"
                        } else if single && structured["detachedToolCall"] == true {
                            "in_progress"
                        } else {
                            "completed"
                        };
                        let mut patch = json!({"sessionUpdate":"tool_call_update", "toolCallId":id, "status":status});
                        if single
                            && !failed
                            && let Some(mut diff) = tool.file.diff(&structured)
                        {
                            if diff["oldText"] == ""
                                && let Some(path) = tool.missing_before_approval
                                && diff["path"] == path
                            {
                                diff["oldText"] = Value::Null;
                            }
                            patch["content"] = json!([diff]);
                        }
                        patch["rawOutput"] = if single && !structured.is_null() {
                            structured.take()
                        } else {
                            b["content"].clone()
                        };
                        out.update(SESSION, patch);
                    }
                }
            }
            return Ok(());
        }
        let Some(turn) = self.turn.as_mut() else {
            return Ok(());
        };
        if !main {
            return Ok(());
        }
        if kind == "result" {
            // Background completions and stale/crossed results are valid SDK
            // records. Only the UUID of the submitted message releases it.
            if msg["user_message_uuid"].as_str() != Some(turn.uuid.as_str()) {
                return Ok(());
            }
            turn.terminal = Some(msg);
            return self.settle(out);
        }
        if turn.terminal.is_some() {
            return Ok(());
        }
        if let Some(uuid) = msg["user_message_uuid"].as_str() {
            turn.bound = uuid == turn.uuid;
        }
        if !turn.bound {
            return Ok(());
        }
        if kind == "stream_event" {
            return turn.event(&msg["event"], out);
        }
        let message = &msg["message"];
        let id = field(message, "id")?;
        for block in message["content"]
            .as_array()
            .context("missing Claude assistant content")?
        {
            match field(block, "type")? {
                "text" | "thinking" => {
                    turn.complete(id, block, out)?;
                }
                "tool_use" => {
                    let tool_id = field(block, "id")?;
                    let name = field(block, "name")?;
                    // The CLI has finished parsing/validating streamed input.
                    // Partial input_json_delta fragments aren't tool arguments.
                    let mut tool =
                        Self::tool(&mut self.tools, tool_id, name, &block["input"], false);
                    tool["status"] = json!("in_progress");
                    tool["sessionUpdate"] = json!("tool_call");
                    out.update(SESSION, tool);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn scoped_id(record: &Value, id: &str) -> String {
    match record["agent_id"]
        .as_str()
        .or(record["parent_tool_use_id"].as_str())
    {
        Some(agent) => format!("{agent}/{id}"),
        None => id.to_owned(),
    }
}

fn chunk(out: &mut Output, id: &str, thought: bool, text: &str) {
    if !text.is_empty() {
        out.update(
            SESSION,
            json!({"sessionUpdate":if thought {"agent_thought_chunk"} else {"agent_message_chunk"},
            "messageId":id, "content":{"type":"text","text":text}}),
        );
    }
}

impl Turn {
    fn event(&mut self, event: &Value, out: &mut Output) -> Result<()> {
        if event["type"] == "message_start" {
            self.stream = Some(Stream {
                message: field(&event["message"], "id")?.into(),
                blocks: VecDeque::new(),
            });
            return Ok(());
        }
        let Some(stream) = self.stream.as_mut() else {
            return Ok(());
        };
        let Some(index) = event["index"].as_u64() else {
            return Ok(());
        };
        if event["type"] == "content_block_start" {
            let b = &event["content_block"];
            let (thought, text) = match b["type"].as_str() {
                Some("text") => (false, field(b, "text")?),
                Some("thinking") => (true, field(b, "thinking")?),
                _ => return Ok(()),
            };
            stream.blocks.push_back(TextBlock {
                index,
                thought,
                emitted: text.to_owned(),
            });
            chunk(out, &stream.message, thought, text);
            self.spoke |= !thought && !text.is_empty();
        } else if event["type"] == "content_block_delta" {
            let delta = &event["delta"];
            let (thought, text) = match delta["type"].as_str() {
                Some("text_delta") => (false, field(delta, "text")?),
                Some("thinking_delta") => (true, field(delta, "thinking")?),
                _ => return Ok(()),
            };
            let block = stream
                .blocks
                .iter_mut()
                .find(|b| b.index == index && b.thought == thought)
                .context("unmatched Claude text delta")?;
            block.emitted.push_str(text);
            chunk(out, &stream.message, thought, text);
            self.spoke |= !thought && !text.is_empty();
        }
        Ok(())
    }

    fn complete(&mut self, id: &str, block: &Value, out: &mut Output) -> Result<()> {
        let thought = block["type"] == "thinking";
        let mut text = field(block, if thought { "thinking" } else { "text" })?;
        if let Some(stream) = &mut self.stream
            && stream.message == id
            && let Some(i) = stream.blocks.iter().position(|b| b.thought == thought)
        {
            let prefix = stream.blocks.remove(i).unwrap();
            // ACP chunks are append-only; don't replay a block Claude revised.
            text = text.strip_prefix(&prefix.emitted).unwrap_or("");
        }
        self.spoke |= !thought && !text.is_empty();
        chunk(out, id, thought, text);
        Ok(())
    }

    fn finish(self, msg: &Value, out: &mut Output) -> Result<()> {
        if !self.spoke
            && let Some(text) = msg["result"].as_str()
        {
            chunk(out, &self.uuid, false, text);
        }
        if aborted(msg) {
            return out.reply(self.id, json!({"stopReason":"cancelled"}));
        }
        let reason = match (
            msg["subtype"].as_str(),
            msg["terminal_reason"].as_str(),
            msg["stop_reason"].as_str(),
        ) {
            (Some("error_max_turns"), _, _) => "max_turn_requests",
            (Some("success"), terminal, stop) if msg["is_error"] == false => match (terminal, stop)
            {
                (_, Some("max_tokens" | "model_context_window_exceeded")) => "max_tokens",
                (Some("hook_stopped" | "stop_hook_prevented" | "tool_deferred"), _)
                | (_, Some("refusal" | "tool_deferred")) => "refusal",
                (Some("completed") | None, _) => "end_turn",
                _ => return out.fail(self.id, -32603, "Claude did not complete the turn"),
            },
            _ => {
                let code = if msg["api_error_status"] == 401 {
                    -32000
                } else {
                    -32603
                };
                return out.fail(self.id, code, result_error(msg));
            }
        };
        out.reply(self.id, json!({"stopReason":reason}))
    }
}

fn aborted(msg: &Value) -> bool {
    matches!(
        msg["terminal_reason"].as_str(),
        Some("aborted_tools" | "aborted_streaming")
    ) || msg["stop_reason"] == "cancelled"
}

fn result_error(msg: &Value) -> &str {
    msg["errors"]
        .as_array()
        .and_then(|e| e.first())
        .and_then(Value::as_str)
        .or(msg["result"].as_str())
        .unwrap_or("Claude failed the turn")
}

impl FileTool {
    fn diff(self, result: &Value) -> Option<Value> {
        let path = result["filePath"].as_str()?;
        match self {
            Self::Write => {
                // null originalFile on an *update* means omitted/oversize,
                // not a new file. Do not turn missing evidence into a create.
                let old = match result["type"].as_str()? {
                    "create" => None,
                    "update" => Some(result["originalFile"].as_str()?),
                    _ => return None,
                };
                Some(
                    json!({"type":"diff", "path":path, "oldText":old, "newText":result["content"].as_str()?}),
                )
            }
            Self::Edit => {
                let old = result["originalFile"].as_str()?;
                let after = apply_patch(old, result["structuredPatch"].as_array()?)?;
                Some(json!({"type":"diff", "path":path,"oldText":old,"newText":after}))
            }
            Self::Other => None,
        }
    }
}

/// The actual SDK edit can differ from string replacement (e.g. deleting a
/// whole line also deletes its terminator). Apply the *reported* jsdiff hunks
/// to their reported preimage, never a racy read of the now-modified file.
fn apply_patch(old: &str, hunks: &[Value]) -> Option<String> {
    if hunks.is_empty() {
        return None;
    }
    let mut input = old.split_inclusive('\n');
    let mut after = String::with_capacity(old.len());
    let (mut old_line, mut new_line) = (1u64, 1u64);
    for h in hunks {
        let start = h["oldStart"].as_u64()?;
        for _ in 0..start.checked_sub(old_line)? {
            after.push_str(input.next()?);
            old_line += 1;
            new_line += 1;
        }
        let new_start = new_line;
        if h["newStart"].as_u64()? != new_start {
            return None;
        }
        let mut lines = h["lines"].as_array()?.iter().peekable();
        while let Some(line) = lines.next() {
            let (op, text) = line.as_str()?.split_at_checked(1)?;
            let eof = lines
                .next_if(|v| v.as_str() == Some("\\ No newline at end of file"))
                .is_some();
            if op == " " || op == "-" {
                let actual = input.next()?;
                if if eof {
                    actual
                } else {
                    actual.strip_suffix('\n')?
                } != text
                {
                    return None;
                }
                old_line += 1;
            }
            if op == " " || op == "+" {
                after.push_str(text);
                if !eof {
                    after.push('\n');
                }
                new_line += 1;
            } else if op != "-" {
                return None;
            }
        }
        if h["oldLines"].as_u64()? != old_line - start
            || h["newLines"].as_u64()? != new_line - new_start
        {
            return None;
        }
    }
    for line in input {
        after.push_str(line);
    }
    Some(after)
}

#[cfg(test)]
mod tests;
