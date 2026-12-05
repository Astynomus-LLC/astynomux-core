use super::*;
use crate::acp::{
    fs::Root,
    rpc::{Id, Message},
};
use std::sync::Arc;

fn session() -> (tempfile::TempDir, Claude, Output) {
    let dir = tempfile::tempdir().unwrap();
    let out = Output {
        root: Arc::new(Root::open(dir.path().to_owned()).unwrap()),
        writes: Vec::new(),
        events: Default::default(),
    };
    (
        dir,
        Claude {
            open: true,
            ..Default::default()
        },
        out,
    )
}

async fn start(adapter: &mut Claude, out: &mut Output, id: u64) -> String {
    adapter
        .host(
            json!({"method":"session/prompt","id":id,"params":{"sessionId":SESSION,
        "prompt":[{"type":"text","text":"please review"}]}}),
            out,
        )
        .await
        .unwrap();
    out.writes.pop().unwrap()["uuid"].as_str().unwrap().into()
}

fn event(event: Value) -> Value {
    json!({"type":"stream_event", "event":event})
}

fn assistant(content: Value) -> Value {
    json!({"type":"assistant", "message":{"id":"msg","content":content}})
}

fn result(uuid: &str) -> Value {
    json!({"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
        "terminal_reason":"completed","user_message_uuid":uuid})
}

#[tokio::test]
async fn identical_blocks_and_partial_finals_are_not_replayed_or_lost() {
    let (_dir, mut claude, mut out) = session();
    let uuid = start(&mut claude, &mut out, 2).await;
    let mut first = event(json!({"type":"message_start","message":{"id":"msg"}}));
    first["user_message_uuid"] = json!(uuid);
    claude.native(first, &mut out).await.unwrap();
    for i in 0..2 {
        for record in [
            event(
                json!({"type":"content_block_start","index":i,"content_block":{"type":"text","text":""}}),
            ),
            event(
                json!({"type":"content_block_delta","index":i,"delta":{"type":"text_delta","text":"é"}}),
            ),
            // 2.1.325 emits a full assistant *before* content_block_stop.
            assistant(json!([{"type":"text","text":"é!"}])),
            event(json!({"type":"content_block_stop","index":i})),
        ] {
            claude.native(record, &mut out).await.unwrap();
        }
    }
    let mut final_result = result(&uuid);
    final_result["result"] = json!("é!");
    claude.native(final_result, &mut out).await.unwrap();
    let mut text = String::new();
    while let Some(Message::Call { params, .. }) = out.events.pop_front() {
        let update = &params["update"];
        assert_eq!(update["messageId"], "msg");
        text.push_str(update["content"]["text"].as_str().unwrap());
    }
    assert_eq!(text, "é!é!");
}

fn permission(request: &str, tool: &str, input: Value) -> Value {
    json!({"type":"control_request", "request_id":request, "request":{
        "subtype":"can_use_tool","tool_use_id":tool,"tool_name":"Edit", "input":input,
        "permission_suggestions":[{"type":"setMode","mode":"acceptEdits","destination":"session"}]}})
}

fn select(request: &str, option: &str) -> Value {
    json!({"id":request,"result":{"outcome":{"outcome":"selected","optionId":option}}})
}

#[tokio::test]
async fn parallel_decisions_only_answer_the_matching_live_tool_and_keep_its_input() {
    let (_dir, mut claude, mut out) = session();
    let input = json!({"file_path":"b","new_string":"\n💡","extra":{"unchanged":null}});
    claude
        .native(
            permission("req1", "toolA", json!({"file_path":"a"})),
            &mut out,
        )
        .await
        .unwrap();
    claude
        .native(permission("req2", "toolB", input.clone()), &mut out)
        .await
        .unwrap();
    for (expected, tool) in [("req1", "toolA"), ("req2", "toolB")] {
        let Message::Call {
            method,
            params,
            id: Some(Id::Text(id)),
        } = out.events.pop_front().unwrap()
        else {
            panic!()
        };
        assert_eq!(
            (method.as_str(), id.as_str()),
            ("session/request_permission", expected)
        );
        assert_eq!(params["toolCall"]["toolCallId"], tool);
        assert!(
            params["options"]
                .as_array()
                .unwrap()
                .iter()
                .all(|o| o["kind"] != "allow_always")
        );
    }
    assert!(out.writes.is_empty());
    claude
        .native(
            json!({"type":"control_cancel_request","request_id":"req1"}),
            &mut out,
        )
        .await
        .unwrap();
    assert!(matches!(out.events.pop_front(), Some(Message::Withdraw(Id::Text(s))) if s == "req1"));
    claude
        .host(select("req1", "allow"), &mut out)
        .await
        .unwrap();
    assert!(out.writes.is_empty());
    claude
        .host(select("req2", "allow"), &mut out)
        .await
        .unwrap();
    let reply = out.writes.pop().unwrap();
    assert_eq!(reply["response"]["request_id"], "req2");
    assert_eq!(
        reply["response"]["response"],
        json!({"behavior":"allow","updatedInput":input})
    );
}

#[tokio::test]
async fn only_correlated_results_finish_a_turn_and_an_interrupt_ack_is_not_one() {
    let (_dir, mut claude, mut out) = session();
    let uuid = start(&mut claude, &mut out, 2).await;
    claude.native(result("prior-turn"), &mut out).await.unwrap();
    claude
        .host(json!({"method":"session/cancel"}), &mut out)
        .await
        .unwrap();
    let request = out.writes.pop().unwrap();
    claude
        .native(
            json!({"type":"control_response", "response":{"subtype":"success",
        "request_id":request["request_id"], "response":{"still_queued":[],"cancelled":[]}}}),
            &mut out,
        )
        .await
        .unwrap();
    assert!(out.events.is_empty());
    let mut aborted = result(&uuid);
    aborted["terminal_reason"] = json!("aborted_tools");
    aborted["is_error"] = json!(true);
    aborted["subtype"] = json!("error_during_execution");
    claude.native(aborted, &mut out).await.unwrap();
    assert!(
        matches!(out.events.pop_front(), Some(Message::Response { id, outcome:Ok(r) })
        if id.matches(2) && r["stopReason"] == "cancelled")
    );
    let next = start(&mut claude, &mut out, 3).await;
    claude.native(result(&uuid), &mut out).await.unwrap();
    let mut api_error = result(&next);
    // A real SDK API failure can still carry subtype "success".
    api_error["is_error"] = json!(true);
    api_error["api_error_status"] = json!(401);
    claude.native(api_error, &mut out).await.unwrap();
    assert!(
        matches!(out.events.pop_front(), Some(Message::Response { id, outcome:Err(e) })
        if id.matches(3) && e.code == -32000)
    );
}

#[tokio::test]
async fn failed_parallel_write_never_inherits_the_successful_edits_diff() {
    let (_dir, mut claude, mut out) = session();
    let uuid = start(&mut claude, &mut out, 2).await;
    let mut calls = assistant(json!([
        {"type":"tool_use","id":"a","name":"Edit","input":{"file_path":"a"}},
        {"type":"tool_use","id":"b","name":"Write","input":{"file_path":"b"}}
    ]));
    calls["user_message_uuid"] = json!(uuid);
    claude.native(calls, &mut out).await.unwrap();
    out.events.clear();
    let edit = json!({"filePath":"a","oldString":"rm","newString":"","originalFile":"a\nrm\nz",
        "structuredPatch":[{"oldStart":1,"oldLines":3,"newStart":1,"newLines":2,
            "lines":[" a","-rm"," z","\\ No newline at end of file"]}]});
    for (id, is_error) in [("b", true), ("a", false)] {
        claude.native(json!({"type":"user", "message":{"content":[{"type":"tool_result",
            "tool_use_id":id,"content":"tool response","is_error":is_error}]},"tool_use_result":edit}), &mut out).await.unwrap();
    }
    let Message::Call { params, .. } = out.events.pop_front().unwrap() else {
        panic!()
    };
    assert_eq!(params["update"]["status"], "failed");
    assert_eq!(params["update"]["toolCallId"], "b");
    assert!(params["update"]["content"].is_null());
    let Message::Call { params, .. } = out.events.pop_front().unwrap() else {
        panic!()
    };
    assert_eq!(params["update"]["toolCallId"], "a");
    assert_eq!(
        params["update"]["content"][0],
        json!({"type":"diff","path":"a","oldText":"a\nrm\nz","newText":"a\nz"})
    );
}

#[test]
fn omitted_write_preimage_is_not_evidence_of_file_creation() {
    let mut result =
        json!({"filePath":"file","type":"update","originalFile":null,"content":"new\r\n"});
    assert!(FileTool::Write.diff(&result).is_none());
    result["originalFile"] = json!("");
    let diff = FileTool::Write.diff(&result).unwrap();
    assert_eq!(diff["oldText"], "");
    assert_eq!(diff["newText"], "new\r\n");
    result["originalFile"] = Value::Null;
    result["type"] = json!("create");
    assert!(FileTool::Write.diff(&result).unwrap()["oldText"].is_null());
}

#[tokio::test]
async fn sdk_startup_failure_does_not_publish_a_ready_host() {
    let (_dir, _, mut out) = session();
    let mut claude = Claude::default();
    claude
        .host(json!({"method":"initialize","id":0}), &mut out)
        .await
        .unwrap();
    let request = out.writes.pop().unwrap();
    claude
        .native(json!({"type":"system","subtype":"ui_invalidate"}), &mut out)
        .await
        .unwrap();
    assert!(out.events.is_empty());
    claude
        .native(
            json!({"type":"control_response","response":{"request_id":request["request_id"],
        "subtype":"error","error":"settings rejected"}}),
            &mut out,
        )
        .await
        .unwrap();
    assert!(
        matches!(out.events.pop_front(), Some(Message::Response { id, outcome:Err(e) })
        if id.matches(0) && e.message == "settings rejected")
    );
}

#[tokio::test]
async fn foreground_result_never_decides_a_background_permission() {
    let (_dir, mut claude, mut out) = session();
    let uuid = start(&mut claude, &mut out, 2).await;
    let mut request = permission("sub-request", "edit", json!({"file_path":"child"}));
    request["request"]["agent_id"] = json!("subagent");
    claude.native(request, &mut out).await.unwrap();
    out.events.clear();
    claude.native(result(&uuid), &mut out).await.unwrap();
    assert!(out.events.is_empty() && out.writes.is_empty());
    claude
        .native(
            json!({"type":"control_cancel_request","request_id":"sub-request"}),
            &mut out,
        )
        .await
        .unwrap();
    assert!(
        matches!(out.events.pop_front(), Some(Message::Withdraw(Id::Text(s))) if s == "sub-request")
    );
    assert!(
        matches!(out.events.pop_front(), Some(Message::Response { id, outcome:Ok(r) })
        if id.matches(2) && r["stopReason"] == "end_turn")
    );
}

#[tokio::test]
async fn ambiguous_edit_preimages_use_only_a_scoped_pre_approval_snapshot() {
    let (dir, mut claude, mut out) = session();
    std::fs::write(dir.path().join("empty"), "").unwrap();
    for (path, expected) in [
        ("new", Value::Null),
        ("empty", json!("")),
        ("../unavailable", json!("")),
    ] {
        let args = json!({"file_path":path,"old_string":"","new_string":"text\n"});
        claude
            .native(permission("req", "edit", args), &mut out)
            .await
            .unwrap();
        claude.host(select("req", "allow"), &mut out).await.unwrap();
        out.events.clear();
        let native = json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"edit","content":"ok"}]},
            "tool_use_result":{"filePath":path,"originalFile":"","structuredPatch":[{"oldStart":1,"oldLines":0,
            "newStart":1,"newLines":1,"lines":["+text"]}]}});
        claude.native(native, &mut out).await.unwrap();
        let Message::Call { params, .. } = out.events.pop_front().unwrap() else {
            panic!()
        };
        let diff = &params["update"]["content"][0];
        assert_eq!(diff["oldText"], expected);
        assert_eq!(diff["newText"], "text\n");
    }
    assert!(!dir.path().join("new").exists());
}
