//! Codex app-server v2 over its own persistent stdio connection (0.173.0).
//! A turn/start response accepts work; only its matching turn/completed ends
//! the host prompt. The reverse RPC namespace is independent of client IDs.
mod approval;
mod files;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::process::Command;

use super::Output;
use approval::{Approval, COMMAND, EDIT, PROFILE};
use files::Files;

#[derive(Default)]
pub(super) struct Codex {
    startup: Option<u64>,
    thread: String,
    cwd: PathBuf,
    turn: Option<Turn>,
}

#[derive(Default)]
struct Turn {
    prompt: u64,
    native: Option<String>,
    cancelling: bool,
    // Some events can arrive before the server assigns the turn ID in its
    // reply. Never bind to the first notification on this multiplexed stream.
    early: Vec<Value>,
    approvals: Vec<Approval>,
    messages: HashMap<String, String>,
    output: HashMap<String, String>,
    files: HashMap<String, Files>,
    error: Option<String>,
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .with_context(|| format!("missing Codex {key}"))
}

fn reject(out: &mut Output, id: &Value, code: i64, reason: &str) {
    out.send(json!({"id":id,"error":{"code":code,"message":reason}}));
}

impl Codex {
    pub(super) fn configure(cmd: &mut Command) {
        // Do not replace the user's sandbox, approval routing, provider or
        // shell environment policy. Only configure transport and privacy.
        cmd.args([
            "app-server",
            "--stdio",
            "-c",
            "analytics.enabled=false",
            "-c",
            "feedback.enabled=false",
            "-c",
            "otel.exporter=\"none\"",
            "-c",
            "otel.trace_exporter=\"none\"",
            "-c",
            "otel.metrics_exporter=\"none\"",
            "-c",
            "check_for_update_on_startup=false",
        ]);
    }

    pub(super) async fn host(&mut self, msg: Value, out: &mut Output) -> Result<()> {
        let p = &msg["params"];
        let id = &msg["id"];
        match msg["method"].as_str() {
            Some("initialize") => {
                self.startup = Some(0);
                out.send(json!({"method":"initialize","id":id,"params":{"clientInfo":p["clientInfo"],"capabilities":{"experimentalApi":true,"requiredHumanApproval":true}}}));
            }
            Some("session/new") => {
                self.startup = Some(1);
                self.cwd = field(p, "cwd")?.into();
                out.send(json!({"method":"thread/start","id":id,"params":{"cwd":p["cwd"],"ephemeral":true}}));
            }
            Some("session/prompt") => {
                ensure!(
                    p["sessionId"] == self.thread && self.turn.is_none(),
                    "unexpected Codex prompt"
                );
                let text = field(&p["prompt"][0], "text")?;
                self.turn = Some(Turn {
                    prompt: id.as_u64().context("invalid prompt id")?,
                    ..Turn::default()
                });
                out.send(json!({"method":"turn/start","id":id,"params":{"threadId":self.thread,"input":[{"type":"text","text":text}]}}));
            }
            Some("session/cancel") => {
                ensure!(p["sessionId"] == self.thread, "unexpected Codex cancel");
                if let Some(turn) = &mut self.turn
                    && !turn.cancelling
                {
                    turn.cancelling = true;
                    turn.interrupt(&self.thread, out);
                }
            }
            Some(_) if !id.is_null() => {
                out.fail(id.clone(), -32601, "Unsupported Codex session method")?
            }
            None => {
                // The native server may resolve an approval before a host
                // response crosses the pipe. Never answer it a second time.
                if let Some(turn) = &mut self.turn
                    && let Some(i) = turn.approvals.iter().position(|r| r.id == *id)
                {
                    match turn
                        .approvals
                        .swap_remove(i)
                        .answer(&msg["result"]["outcome"])
                    {
                        Ok(result) => out.send(json!({"id":id,"result":result})),
                        Err(_) => reject(out, id, -32800, "Approval not granted"),
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) async fn native(&mut self, msg: Value, out: &mut Output) -> Result<()> {
        if msg.get("method").is_none() {
            let id = &msg["id"];
            let number = id.as_u64();
            if let Some(expected) = self.startup
                && number == Some(expected)
            {
                self.startup = None;
                if let Some(err) = msg.get("error") {
                    return out.fail(id.clone(), -32603, field(err, "message")?);
                }
                let r = &msg["result"];
                ensure!(r.is_object(), "invalid Codex startup response");
                if expected == 0 {
                    out.send(json!({"method":"initialized"}));
                    return out.reply(
                        id.clone(),
                        json!({"protocolVersion":1,"agentCapabilities":{}}),
                    );
                }
                self.thread = field(&r["thread"], "id")?.into();
                ensure!(!self.thread.is_empty(), "empty Codex thread id");
                let mut result = json!({"sessionId":self.thread});
                if let Some(model) = r["model"].as_str() {
                    result["models"] = json!({"currentModelId":model,"availableModels":[]});
                }
                return out.reply(id.clone(), result);
            }
            if let Some(turn) = &mut self.turn {
                if number == Some(turn.prompt) && turn.native.is_none() {
                    if let Some(err) = msg.get("error") {
                        for event in &turn.early {
                            if let Some(inbound) = event.get("id") {
                                reject(out, inbound, -32601, "Turn did not start");
                            }
                        }
                        self.turn = None;
                        return out.fail(id.clone(), -32603, field(err, "message")?);
                    }
                    turn.native = Some(field(&msg["result"]["turn"], "id")?.to_owned());
                    if turn.cancelling {
                        turn.interrupt(&self.thread, out);
                    }
                    for buffered in std::mem::take(&mut turn.early) {
                        self.event(buffered, out).await?;
                    }
                }
                // An interrupt reply (including "no active turn" racing an
                // already finished turn) does not settle session/prompt.
                // Keep the turn occupied until its correlated completion.
            }
            return Ok(());
        }
        if self.thread.is_empty() || msg["params"]["threadId"] != self.thread {
            if let Some(id) = msg.get("id") {
                reject(out, id, -32601, "Request outside active Codex thread");
            }
            return Ok(());
        }
        ensure!(
            msg["method"] != "thread/closed",
            "Codex closed the active thread"
        );
        if let Some(turn) = &mut self.turn
            && turn.native.is_none()
        {
            ensure!(
                turn.early.len() < 128,
                "Codex turn/start response not received"
            );
            turn.early.push(msg);
            return Ok(());
        }
        self.event(msg, out).await
    }

    async fn event(&mut self, mut msg: Value, out: &mut Output) -> Result<()> {
        let p = msg["params"].take();
        let method = field(&msg, "method")?;
        let id = &msg["id"];
        let Some(turn) = &mut self.turn else {
            if !id.is_null() {
                reject(out, id, -32601, "No active Codex turn");
            }
            return Ok(());
        };
        if method == "serverRequest/resolved" {
            if let Some(index) = turn.approvals.iter().position(|r| r.id == p["requestId"]) {
                out.withdraw(turn.approvals.swap_remove(index).id)?;
            }
            return Ok(());
        }
        let native = turn
            .native
            .as_deref()
            .context("missing active Codex turn")?;
        let actual = p["turnId"].as_str().or_else(|| p["turn"]["id"].as_str());
        if actual != Some(native) {
            if !id.is_null() {
                reject(out, id, -32601, "Request outside active Codex turn");
            }
            return Ok(());
        }
        if !id.is_null() {
            if !matches!(method, COMMAND | EDIT | PROFILE) {
                reject(out, id, -32601, "Unsupported Codex request");
            } else {
                turn.approve(&self.thread, id, method, &p, out)?;
            }
            return Ok(());
        }
        match method {
            "turn/completed" => {
                let turn = self.turn.take().unwrap();
                for approval in turn.approvals {
                    out.withdraw(approval.id)?;
                }
                let status = field(&p["turn"], "status")?;
                let error = p["turn"]["error"]["message"]
                    .as_str()
                    .or(turn.error.as_deref());
                let id = json!(turn.prompt);
                match (status, error) {
                    ("interrupted", None) => out.reply(id, json!({"stopReason":"cancelled"})),
                    ("completed", None) => out.reply(id, json!({"stopReason":"end_turn"})),
                    (_, error) => {
                        out.fail(id, -32603, error.unwrap_or("Codex turn did not complete"))
                    }
                }?;
            }
            "error" if p["willRetry"] == false => {
                turn.error = Some(field(&p["error"], "message")?.into())
            }
            "item/started" | "item/completed" => {
                turn.item(
                    &self.thread,
                    &self.cwd,
                    &p["item"],
                    method == "item/completed",
                    out,
                )
                .await?
            }
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta" => {
                let item = field(&p, "itemId")?;
                let (key, thought) = match method {
                    "item/agentMessage/delta" => (item.into(), false),
                    "item/reasoning/summaryTextDelta" => {
                        (format!("{item}:summary:{}", p["summaryIndex"]), true)
                    }
                    _ => (format!("{item}:content:{}", p["contentIndex"]), true),
                };
                turn.text(&self.thread, key, thought, field(&p, "delta")?, false, out);
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                let item = field(&p, "itemId")?;
                let result = turn.output.entry(item.into()).or_default();
                result.push_str(field(&p, "delta")?);
                out.update(&self.thread, json!({"sessionUpdate":"tool_call_update","toolCallId":format!("{native}/{item}"),"rawOutput":result}));
            }
            "item/fileChange/patchUpdated" => {
                turn.file(
                    &self.thread,
                    &self.cwd,
                    field(&p, "itemId")?,
                    &p["changes"],
                    "inProgress",
                    true,
                    out,
                )
                .await
            }
            "turn/plan/updated" => {
                let mut entries = Vec::new();
                for step in p["plan"].as_array().context("missing Codex plan")? {
                    let status = match field(step, "status")? {
                        "inProgress" => "in_progress",
                        "pending" => "pending",
                        "completed" => "completed",
                        _ => continue,
                    };
                    entries.push(
                        json!({"content":field(step,"step")?,"priority":"medium","status":status}),
                    );
                }
                out.update(
                    &self.thread,
                    json!({"sessionUpdate":"plan","entries":entries}),
                );
            }
            _ => {}
        }
        Ok(())
    }
}

impl Turn {
    fn interrupt_id(&self) -> String {
        format!("interrupt:{}", self.prompt)
    }

    fn interrupt(&self, thread: &str, out: &mut Output) {
        if let Some(id) = &self.native {
            out.send(json!({"method":"turn/interrupt","id":self.interrupt_id(),"params":{"threadId":thread,"turnId":id}}));
        }
    }

    fn tool_id(&self, item: &str) -> String {
        format!("{}/{item}", self.native.as_deref().unwrap())
    }

    fn approve(
        &mut self,
        thread: &str,
        id: &Value,
        method: &str,
        p: &Value,
        out: &mut Output,
    ) -> Result<()> {
        ensure!(
            !self.approvals.iter().any(|a| a.id == *id),
            "duplicate live Codex request id"
        );
        let Ok(offer) = Approval::new(id.clone(), method, p) else {
            reject(out, id, -32602, "No supported approval choices");
            return Ok(());
        };
        let item = field(p, "itemId")?;
        let (name, kind) = match method {
            COMMAND => ("commandExecution", "execute"),
            EDIT => ("fileChange", "edit"),
            _ => ("requestPermissions", "other"),
        };
        let mut input = p.clone();
        if let Some(files) = self.files.get(item) {
            input["changes"] = files.changes.clone();
        }
        let mut tool =
            json!({"toolCallId":self.tool_id(item),"name":name,"kind":kind,"rawInput":input});
        // A subcommand/terminal callback or managed human checkpoint may
        // share the parent item with *different* simultaneously live commands.
        if let Some(callback) = p["approvalId"].as_str() {
            tool["toolCallId"] = json!(format!("approval:{}/{callback}", self.tool_id(item)));
        }
        tool["title"] = json!(
            p["command"]
                .as_str()
                .or(p["reason"].as_str())
                .unwrap_or(name)
        );
        out.permission(thread, id.clone(), tool, offer.options())?;
        self.approvals.push(offer);
        Ok(())
    }

    fn text(
        &mut self,
        thread: &str,
        key: String,
        thought: bool,
        text: &str,
        snapshot: bool,
        out: &mut Output,
    ) {
        if text.is_empty() {
            return;
        }
        let sent = self.messages.entry(key.clone()).or_default();
        // item/completed contains the full message again. Backfill any final
        // suffix (or a complete non-streamed message), never echo it twice.
        let text = if snapshot {
            text.strip_prefix(sent.as_str()).unwrap_or("")
        } else {
            text
        };
        if !text.is_empty() {
            sent.push_str(text);
            out.update(thread, json!({"sessionUpdate":if thought {"agent_thought_chunk"} else {"agent_message_chunk"},"messageId":key,"content":{"type":"text","text":text}}));
        }
    }

    async fn file(
        &mut self,
        thread: &str,
        cwd: &Path,
        id: &str,
        changes: &Value,
        native_status: &str,
        preview: bool,
        out: &mut Output,
    ) {
        let tool_id = self.tool_id(id);
        let files = self.files.entry(id.into()).or_default();
        let (locations, content) = files
            .project(cwd, changes.clone(), preview, native_status, out)
            .await;
        out.update(thread, json!({"sessionUpdate":"tool_call_update","toolCallId":tool_id,"name":"fileChange","title":"File changes","kind":"edit","status":status(native_status),"rawInput":{"changes":files.changes},"locations":locations,"content":content}));
        if native_status != "inProgress" {
            self.files.remove(id);
        }
    }

    async fn item(
        &mut self,
        thread: &str,
        cwd: &Path,
        item: &Value,
        done: bool,
        out: &mut Output,
    ) -> Result<()> {
        let id = field(item, "id")?;
        let name = field(item, "type")?;
        let mut tool = json!({"sessionUpdate":if done {"tool_call_update"} else {"tool_call"},"toolCallId":self.tool_id(id),"name":name});
        match name {
            "userMessage" => return Ok(()), // already published by the ACP actor
            "agentMessage" => {
                self.text(thread, id.into(), false, field(item, "text")?, true, out);
                return Ok(());
            }
            "reasoning" => {
                for part in ["summary", "content"] {
                    for (i, text) in item[part].as_array().into_iter().flatten().enumerate() {
                        if let Some(text) = text.as_str() {
                            self.text(thread, format!("{id}:{part}:{i}"), true, text, true, out);
                        }
                    }
                }
                return Ok(());
            }
            "fileChange" => {
                self.file(
                    thread,
                    cwd,
                    id,
                    &item["changes"],
                    field(item, "status")?,
                    false,
                    out,
                )
                .await;
                if done {
                    self.output.remove(id);
                }
                return Ok(());
            }
            "commandExecution" => {
                tool["kind"] = json!("execute");
                tool["title"] = item["command"].clone();
                tool["rawInput"] = json!({"command":item["command"],"cwd":item["cwd"],"commandActions":item["commandActions"]});
                if done {
                    let streamed = self.output.remove(id);
                    tool["rawOutput"] = json!({"output":item["aggregatedOutput"].as_str().or(streamed.as_deref()),"exitCode":item["exitCode"],"durationMs":item["durationMs"]});
                }
            }
            "mcpToolCall" | "dynamicToolCall" => {
                tool["title"] = item["tool"].clone();
                tool["rawInput"] = item["arguments"].clone();
                if done {
                    tool["rawOutput"] = [&item["error"], &item["result"], &item["contentItems"]]
                        .into_iter()
                        .find(|v| !v.is_null())
                        .cloned()
                        .unwrap_or_default();
                }
            }
            "webSearch" | "imageView" | "collabAgentToolCall" => {
                tool["title"] = json!(name);
                tool["rawInput"] = item.clone();
                if done {
                    tool["rawOutput"] = item.clone();
                }
            }
            _ => return Ok(()),
        }
        tool["status"] = match item["status"].as_str() {
            Some(s) => json!(status(s)),
            None => json!(if done { "completed" } else { "in_progress" }),
        };
        out.update(thread, tool);
        Ok(())
    }
}

fn status(native: &str) -> Option<&'static str> {
    match native {
        "inProgress" => Some("in_progress"),
        "completed" => Some("completed"),
        "declined" | "failed" | "interrupted" => Some("failed"),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
