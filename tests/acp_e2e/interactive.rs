//! Deterministic ACP v1 agent; all host interactions are JSON-RPC over stdio.
//! `--interactive-acp [--fixed-model]` also runs this peer for a native demo.

use std::fs::File;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::{Peer, SID, send, update};

const SURVEY: &str = "survey/v1";
const ATLAS: &str = "atlas/v2";
const CONFIG: &str = "field-guide.engine";
const ALLOW: &str = "write:once/v1";
const DENY: &str = "deny:once/v1";
const ALWAYS: &str = "draft:yes/session";
const NEVER: &str = "draft:no/session";
const NOTE: &str = "Field note: four trail markers recorded.\n";

fn config(current: &str, fixed: bool) -> Value {
    let mut engines = vec![json!({"value":SURVEY,"name":"Surveyor"})];
    if !fixed {
        engines.push(json!({"value":ATLAS,"name":"Atlas"}));
    }
    json!([{"id":CONFIG,"category":"model","name":"Field guide model","type":"select",
        "currentValue":current,"options":[{"group":"local","name":"On this device","options":engines}]}])
}

fn chunk(text: &str) -> Result<()> {
    update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}))
}

fn stop(id: &Value, reason: &str) -> Result<()> {
    send(json!({"id":id,"result":{"stopReason":reason}}))
}

fn cancel(msg: &Value) -> Result<()> {
    ensure!(
        msg["method"] == "session/cancel"
            && msg["params"]["sessionId"] == SID
            && msg.get("id").is_none(),
        "expected cancel notification: {msg}"
    );
    Ok(())
}

struct Agent {
    inbox: Receiver<Result<Value>>,
    cwd: PathBuf,
    model: &'static str,
    fixed: bool,
    gates: bool,
    turn: u64,
    draft_allowed: Option<bool>,
}

impl Agent {
    fn recv(&self) -> Result<Value> {
        self.inbox.recv().context("host reader disconnected")?
    }

    // The automated driver can withhold a reply indefinitely and release it
    // after observing the UI-facing stream. The native demo has no gate file.
    fn gate(&self) -> Result<()> {
        if self.gates {
            File::open(self.cwd.join("peer-gate"))?.lock_shared()?;
        }
        Ok(())
    }

    fn set_model(&mut self, msg: &Value) -> Result<()> {
        ensure!(!self.fixed, "host attempted a switch on a fixed model");
        let params = &msg["params"];
        ensure!(params["configId"] == CONFIG, "wrong config selector: {msg}");
        let requested = match params["value"].as_str() {
            Some(SURVEY) => SURVEY,
            Some(ATLAS) => ATLAS,
            _ => bail!("host sent an unadvertised model: {msg}"),
        };
        self.gate()?;
        if self.gates && requested == SURVEY {
            return send(
                json!({"id":msg["id"],"error":{"code":-32602,"message":"Surveyor is unavailable"}}),
            );
        }
        self.model = requested;
        send(json!({"id":msg["id"],"result":{"configOptions":config(self.model, self.fixed)}}))
    }

    fn stream(&self, id: &Value) -> Result<()> {
        self.gate()?;
        let parts = [
            "Opening the field journal. ",
            "Four trail markers are visible. ",
            "The route is clear.",
        ];
        for part in parts {
            // Human-visible pacing, interruptible even between chunks. Tests
            // use the causal gate above and do not depend on elapsed time.
            if !self.gates {
                match self.inbox.recv_timeout(Duration::from_millis(1600)) {
                    Ok(msg) => {
                        cancel(&msg?)?;
                        return stop(id, "cancelled");
                    }
                    Err(RecvTimeoutError::Timeout) => (),
                    Err(RecvTimeoutError::Disconnected) => {
                        bail!("host disconnected while streaming")
                    }
                }
            }
            chunk(part)?;
        }
        stop(id, "end_turn")
    }

    fn permission(&self, draft: bool) -> Result<()> {
        // Deliberate string/numeric JSON-RPC id collision. Keys are reusable
        // on the wire once answered, unlike the daemon's UI request handles.
        let (id, title, file, options) = if draft {
            (
                json!("71"),
                "Save a draft note",
                "draft-note.txt",
                json!([
                {"optionId":ALWAYS,"name":"Allow draft notes for this session","kind":"allow_always"},
                {"optionId":NEVER,"name":"Deny draft notes for this session","kind":"reject_always"}]),
            )
        } else {
            (
                json!(71),
                "Write the field note",
                "field-note.txt",
                json!([
                {"optionId":ALLOW,"name":"Allow once","kind":"allow_once"},
                {"optionId":DENY,"name":"Deny once","kind":"reject_once"}]),
            )
        };
        send(
            json!({"id":id,"method":"session/request_permission","params":{"sessionId":SID,
            "toolCall":{"toolCallId":format!("{file}:{}", self.turn),"kind":"edit","name":"write_note",
            "title":title,"status":"pending","rawInput":{"path":file}},"options":options}}),
        )
    }

    /// Returns true if interrupted while an already dispatched write finished.
    fn apply(&self, file: &str, allowed: bool) -> Result<bool> {
        let tool = format!("{file}:{}", self.turn);
        let mut interrupted = false;
        if allowed {
            update(
                json!({"sessionUpdate":"tool_call_update","toolCallId":tool,"status":"in_progress"}),
            )?;
            send(
                json!({"id":"write","method":"fs/write_text_file","params":{"sessionId":SID,
                "path":self.cwd.join(file),"content":NOTE}}),
            )?;
            loop {
                let ack = self.recv()?;
                if ack["method"] == "session/cancel" {
                    cancel(&ack)?;
                    interrupted = true;
                    continue;
                }
                ensure!(
                    ack["id"] == "write" && ack["result"] == json!({}),
                    "write was not acknowledged: {ack}"
                );
                break;
            }
        }
        let (status, text) = if allowed {
            ("completed", format!("Saved {file} to the workspace."))
        } else {
            (
                "failed",
                format!("Permission denied. Left {file} untouched."),
            )
        };
        update(
            json!({"sessionUpdate":"tool_call_update","toolCallId":tool,"status":status,"rawOutput":text}),
        )?;
        chunk(&text)?;
        Ok(interrupted)
    }

    fn notes(&mut self, id: &Value, two: bool) -> Result<()> {
        let mut field = None;
        let mut draft = self.draft_allowed;
        self.permission(false)?;
        if two && draft.is_none() {
            self.permission(true)?;
        }
        let mut cancelling = false;
        let mut got_cancel = false;
        while field.is_none() || (two && draft.is_none()) || (cancelling && !got_cancel) {
            let msg = self.recv()?;
            if msg.get("method").is_some() {
                cancel(&msg)?;
                ensure!(!got_cancel, "duplicate cancel");
                cancelling = true;
                got_cancel = true;
                continue;
            }
            let field_reply = msg["id"] == 71;
            let slot = if field_reply { &mut field } else { &mut draft };
            ensure!(
                slot.is_none() && (field_reply || (two && msg["id"] == "71")),
                "duplicate or unknown response id: {msg}"
            );
            let outcome = &msg["result"]["outcome"];
            if outcome == &json!({"outcome":"cancelled"}) {
                cancelling = true;
                *slot = Some(false);
            } else {
                let option = outcome["optionId"].as_str().context("missing optionId")?;
                ensure!(outcome["outcome"] == "selected", "bad outcome: {msg}");
                *slot = Some(match (field_reply, option) {
                    (true, ALLOW) | (false, ALWAYS) => true,
                    (true, DENY) | (false, NEVER) => false,
                    _ => bail!("wrong option for request: {msg}"),
                });
            }
        }
        self.gate()?;
        if cancelling {
            return stop(id, "cancelled");
        }
        if self.apply("field-note.txt", field.unwrap())? {
            return stop(id, "cancelled");
        }
        if two {
            self.draft_allowed = draft;
            if self.apply("draft-note.txt", draft.unwrap())? {
                return stop(id, "cancelled");
            }
        }
        stop(id, "end_turn")
    }

    fn serve(&mut self) -> Result<()> {
        loop {
            let msg = self.recv()?;
            // A notification can cross our just-written terminal response.
            if msg["method"] == "session/cancel" {
                cancel(&msg)?;
                continue;
            }
            ensure!(
                msg["params"]["sessionId"] == SID && !msg["id"].is_null(),
                "invalid host request: {msg}"
            );
            if msg["method"] == "session/set_config_option" {
                self.set_model(&msg)?;
                continue;
            }
            ensure!(
                msg["method"] == "session/prompt",
                "unexpected ACP method: {msg}"
            );
            let blocks = msg["params"]["prompt"]
                .as_array()
                .context("prompt blocks")?;
            ensure!(
                blocks.len() == 1 && blocks[0]["type"] == "text",
                "bad content: {msg}"
            );
            let text = blocks[0]["text"].as_str().context("prompt text")?;
            let id = &msg["id"];
            self.turn += 1;
            match text {
                "write note" => self.notes(id, false)?,
                "write two notes" => self.notes(id, true)?,
                "stream" => self.stream(id)?,
                "reach token limit" => stop(id, "max_tokens")?,
                "long turn" => {
                    chunk("Survey in progress. Interrupt to stop the survey.")?;
                    cancel(&self.recv()?)?;
                    self.gate()?;
                    stop(id, "cancelled")?;
                }
                _ => {
                    chunk(&format!(
                        "Received ‘{text}’. Current model: {}.",
                        self.model
                    ))?;
                    stop(id, "end_turn")?;
                }
            }
        }
    }
}

pub(super) fn run(fixed: bool, gates: bool) -> Result<()> {
    // A reader thread lets a cancellation wake the paced demo reply. stdin
    // and stdout are exclusively the ACP channel (no prompts or log banners).
    let (tx, inbox) = sync_channel(8);
    std::thread::spawn(move || {
        let mut peer = Peer {
            input: io::stdin().lock().lines(),
        };
        loop {
            let result = peer.recv();
            let last = result.is_err();
            if tx.send(result).is_err() || last {
                break;
            }
        }
    });
    let mut agent = Agent {
        inbox,
        cwd: PathBuf::new(),
        model: SURVEY,
        fixed,
        gates,
        turn: 0,
        draft_allowed: None,
    };
    let init = agent.recv()?;
    ensure!(
        init["method"] == "initialize" && init["params"]["protocolVersion"] == 1,
        "bad initialization"
    );
    ensure!(
        init["params"]["clientCapabilities"]["fs"]["writeTextFile"] == true,
        "no file writer"
    );
    send(
        json!({"id":init["id"],"result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}),
    )?;
    let new = agent.recv()?;
    ensure!(new["method"] == "session/new", "expected new session");
    agent.cwd = Path::new(new["params"]["cwd"].as_str().context("missing workspace")?).to_owned();
    send(json!({"id":new["id"],"result":{"sessionId":SID,"configOptions":config(SURVEY, fixed)}}))?;
    agent.serve()
}
