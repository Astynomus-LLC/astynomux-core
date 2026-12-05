//! Process boundary tests, not model demos. The peers below speak their native
//! protocols, not ACP. A file is created only on the exact native allow reply.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead, Write};

use super::{replay, restart, socket, start};

const FILE: &str = "decision.txt";
const CONTENT: &str = "approved\r\n";

fn send(msg: Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &msg)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

pub(super) fn peer(kind: &str) -> Result<()> {
    let mut input = io::stdin().lock().lines();
    let mut recv = || -> Result<Value> {
        serde_json::from_str(&input.next().context("host closed native stdin")??)
            .map_err(Into::into)
    };
    if kind == "claude" {
        let init = recv()?;
        assert_eq!(init["request"]["subtype"], "initialize");
        send(
            json!({"type":"control_response","session_id":"sdk-session","response":{
            "subtype":"success","request_id":init["request_id"],"response":{"models":[]}}}),
        )?;
        for (i, behavior) in ["deny", "allow"].into_iter().enumerate() {
            let input = recv()?;
            assert_eq!(input["type"], "user");
            let id = format!("tool-{i}");
            let request = format!("approval-{i}");
            let path = std::env::current_dir()?.join(FILE);
            let args = json!({"file_path":path,"content":CONTENT});
            let msg = |blocks: Value, label: &str| {
                json!({"type":"assistant","session_id":"sdk-session",
                "user_message_uuid":input["uuid"],"parent_tool_use_id":null,"message":{"id":format!("message-{i}-{label}"),"type":"message","role":"assistant","content":blocks}})
            };
            send(msg(
                json!([{"type":"tool_use","id":id,"name":"Write","input":args}]),
                "tool",
            ))?;
            send(
                json!({"type":"control_request","request_id":request,"request":{"subtype":"can_use_tool",
                "tool_name":"Write","tool_use_id":id,"input":args}}),
            )?;
            let answer = recv()?;
            assert_eq!(answer["type"], "control_response");
            let response = &answer["response"];
            assert_eq!(response["request_id"], request);
            assert_eq!(response["response"]["behavior"], behavior);
            let allow = behavior == "allow";
            let mut result = json!({"type":"user","session_id":"sdk-session","parent_tool_use_id":null,"message":{"role":"user","content":[{
                "type":"tool_result","tool_use_id":id,"content":if allow {"created"} else {"denied"},"is_error":!allow}]}});
            if allow {
                assert_eq!(response["response"]["updatedInput"], args);
                fs::write(&path, CONTENT)?;
                result["tool_use_result"] = json!({"type":"create","filePath":path,"originalFile":null,"content":CONTENT,"structuredPatch":[]});
            }
            send(result)?;
            send(msg(
                json!([{"type":"text","text":"Decision received."}]),
                "text",
            ))?;
            send(
                json!({"type":"result","subtype":"success","session_id":"sdk-session","user_message_uuid":input["uuid"],"is_error":false,"stop_reason":"end_turn","result":"Decision received."}),
            )?;
        }
    } else {
        let init = recv()?;
        assert_eq!(init["method"], "initialize");
        send(json!({"id":init["id"],"result":{"userAgent":"codex/0.173.0"}}))?;
        assert_eq!(recv()?["method"], "initialized");
        let thread = recv()?;
        assert_eq!(thread["method"], "thread/start");
        send(
            json!({"id":thread["id"],"result":{"thread":{"id":"native-thread"},"model":"local"}}),
        )?;
        for (i, decision) in ["decline", "accept"].into_iter().enumerate() {
            let turn = recv()?;
            assert_eq!(turn["method"], "turn/start");
            let tid = format!("turn-{i}");
            let base = json!({"id":tid,"status":"inProgress","items":[],"error":null});
            send(json!({"id":turn["id"],"result":{"turn":base}}))?;
            let notify = |method, item: Value| {
                send(
                    json!({"method":method,"params":{"threadId":"native-thread","turnId":tid,"item":item}}),
                )
            };
            let tool = |status| {
                json!({"id":"file-item","type":"fileChange","status":status,
                "changes":[{"path":FILE,"kind":{"type":"add"},"diff":CONTENT}]})
            };
            notify("item/started", tool("inProgress"))?;
            send(
                json!({"id":i,"method":"item/fileChange/requestApproval","params":{
                "threadId":"native-thread","turnId":tid,"itemId":"file-item","reason":"create the note","grantRoot":null,"startedAtMs":1}}),
            )?;
            let reply = recv()?;
            assert_eq!(reply["id"], i);
            assert_eq!(reply["result"]["decision"], decision);
            send(
                json!({"method":"serverRequest/resolved","params":{"threadId":"native-thread","requestId":i}}),
            )?;
            if decision == "accept" {
                fs::write(FILE, CONTENT)?;
            }
            notify(
                "item/completed",
                tool(if decision == "accept" {
                    "completed"
                } else {
                    "declined"
                }),
            )?;
            notify(
                "item/completed",
                json!({"type":"agentMessage","id":"m","text":"Decision received."}),
            )?;
            send(
                json!({"method":"turn/completed","params":{"threadId":"native-thread","turn":{
                "id":tid,"items":[],"status":"completed","error":null}}}),
            )?;
        }
    }
    // Keep the session live until shutdown. No subsequent request can grant a tool.
    while recv().is_ok() {}
    Ok(())
}

pub(super) async fn approvals(
    daemon: &socket::Daemon,
    kind: &str,
    work: &std::path::Path,
    s: u64,
    pane: u64,
) -> Result<Vec<Value>> {
    let sub = json!({"type":"subscribe_conversation","session":s,"pane":pane,"controls":true});
    let mut live = daemon.open(sub).await?;
    let snapshot = live.next().await?;
    assert_eq!(snapshot["pane"], pane);
    assert_eq!(snapshot["items"], json!([]));
    let mut items = Vec::new();
    let mut previous = None;
    for intent in ["reject_once", "allow_once"] {
        daemon
            .call(
                json!({"type":"prompt","session":s,"pane":pane,"text":"Create a note."}),
                "ok",
            )
            .await?;
        let request = loop {
            let m = live.next().await?;
            if m["type"] == "conversation_update" {
                replay(&mut items, &m["change"])?;
                if m["change"]["item"]["type"] == "permission" {
                    break m["change"]["item"].clone();
                }
            } else {
                ensure!(
                    m["controls"]["turn"]["state"] != "stopped",
                    "{kind} stopped before approval"
                );
            }
        };
        assert!(!work.join(FILE).exists(), "{kind} wrote before selection");
        let key = &request["request_key"];
        let option = request["options"]
            .as_array()
            .context("permission options")?
            .iter()
            .find(|o| o["intent"] == intent)
            .with_context(|| format!("{kind}: {intent} not offered: {request}"))?;
        let answer = |key: &Value| json!({"type":"answer_permission","session":s,"pane":pane,"request_key":key,"option_id":option["id"]});
        if let Some(old) = &previous {
            assert_eq!(daemon.call(answer(old), "error").await?["code"], "conflict");
        }
        daemon.call(answer(key), "ok").await?;
        previous = Some(key.clone());
        loop {
            let m = live.next().await?;
            if m["type"] == "conversation_update" {
                replay(&mut items, &m["change"])?;
            }
            if m["controls"]["turn"]["state"] == "ready" {
                break;
            }
            ensure!(
                m["controls"]["turn"]["state"] != "stopped",
                "{kind} stopped after approval"
            );
        }
        let allow = intent == "allow_once";
        assert_eq!(work.join(FILE).exists(), allow);
        assert!(
            items
                .iter()
                .any(|i| i["request_key"] == *key && i["outcome"]["option_id"] == option["id"])
        );
        assert!(items.iter().any(|i| i["type"] == "tool"
            && i["tool_id"] == request["tool_id"]
            && i["status"] == if allow { "completed" } else { "failed" }));
    }
    assert_eq!(fs::read(work.join(FILE))?, CONTENT.as_bytes());
    assert!(items.iter().any(|i| i["type"] == "diff"
        && i["before"].is_null()
        && i["after"] == CONTENT
        && i["written"] == false));
    assert_eq!(
        items
            .iter()
            .filter(|i| i["role"] == "agent" && i["text"] == "Decision received.")
            .count(),
        2
    );
    Ok(items)
}

pub(super) async fn exercise() -> Result<()> {
    let dir = socket::private_dir("mux-adapt-")?;
    let mut daemon = start(dir.path()).await?;
    for kind in ["claude", "codex"] {
        let work = dir.path().join(kind);
        fs::create_dir(&work)?;
        let created = daemon
            .call(
                json!({"type":"create_acp_adapter","adapter":kind,"name":kind,"cwd":work,
            "command":[std::env::current_exe()?,"--native-peer",kind]}),
                "created",
            )
            .await?;
        let s = &created["session"]["id"];
        let sub = json!({"type":"subscribe_conversation","session":s,"controls":true});
        let items = approvals(
            &daemon,
            kind,
            &work,
            s.as_u64().context("session id")?,
            created["session"]["pane"].as_u64().context("pane id")?,
        )
        .await?;
        // Never respawn a raw CLI as though it spoke ACP. Mutation forces a durable cut.
        daemon
            .call(
                json!({"type":"resize","session":s,"cols":90,"rows":30}),
                "ok",
            )
            .await?;
        daemon = restart(daemon, dir.path()).await?;
        let saved = daemon.call(sub.clone(), "conversation_snapshot").await?;
        assert_eq!(saved["items"], json!(items));
        assert_eq!(saved["controls"]["turn"]["state"], "stopped");
        daemon
            .call(json!({"type":"respawn","session":s}), "ok")
            .await?;
        let fresh = daemon.call(sub, "conversation_snapshot").await?;
        assert_eq!(fresh["items"], json!([]));
        assert_eq!(fresh["controls"]["turn"]["state"], "ready");
        daemon
            .call(json!({"type":"kill","session":s}), "ok")
            .await?;
    }
    daemon.process.kill().await?;
    Ok(())
}
