use super::*;
use crate::acp::fs::Root;
use crate::acp::rpc::Message;
use std::sync::Arc;
use tempfile::TempDir;

fn fixture() -> (TempDir, Codex, Output) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_owned();
    let root = Arc::new(Root::open(cwd.clone()).unwrap());
    let driver = Codex {
        cwd,
        thread: "ours".into(),
        turn: Some(Turn {
            prompt: 2,
            ..Turn::default()
        }),
        ..Codex::default()
    };
    (
        dir,
        driver,
        Output {
            root,
            writes: vec![],
            events: Default::default(),
        },
    )
}

fn event(method: &str, turn: &str, mut p: Value) -> Value {
    p["threadId"] = json!("ours");
    p["turnId"] = json!(turn);
    json!({"method":method,"params":p})
}

fn updates(out: &mut Output) -> Vec<Value> {
    out.events
        .drain(..)
        .map(|msg| match msg {
            Message::Call {
                method, mut params, ..
            } if method == "session/update" => params["update"].take(),
            _ => panic!("expected ACP update"),
        })
        .collect()
}

#[tokio::test]
async fn early_foreign_events_cannot_bind_prompt_and_full_text_only_backfills_suffix() {
    let (_dir, mut driver, mut out) = fixture();
    for (turn, text) in [("prior", "wrong turn"), ("active", "part")] {
        driver
            .native(
                event(
                    "item/agentMessage/delta",
                    turn,
                    json!({"itemId":"same","delta":text}),
                ),
                &mut out,
            )
            .await
            .unwrap();
    }
    driver
        .host(
            json!({"method":"session/cancel","params":{"sessionId":"ours"}}),
            &mut out,
        )
        .await
        .unwrap();
    assert!(out.writes.is_empty());
    driver
        .native(json!({"id":2,"result":{"turn":{"id":"active"}}}), &mut out)
        .await
        .unwrap();
    assert_eq!(
        out.writes[0]["params"],
        json!({"threadId":"ours","turnId":"active"})
    );
    driver
        .native(
            event(
                "item/completed",
                "active",
                json!({"item":{"type":"agentMessage","id":"same","text":"partial"}}),
            ),
            &mut out,
        )
        .await
        .unwrap();
    let texts: Vec<_> = updates(&mut out)
        .into_iter()
        .map(|u| (u["messageId"].clone(), u["content"]["text"].clone()))
        .collect();
    assert_eq!(
        texts,
        vec![
            (json!("same"), json!("part")),
            (json!("same"), json!("ial"))
        ]
    );
    for turn in ["prior", "active"] {
        driver.native(json!({"method":"turn/completed","params":{"threadId":"ours","turn":{"id":turn,"status":"interrupted"}}}), &mut out).await.unwrap();
    }
    let Some(Message::Response {
        id,
        outcome: Ok(result),
    }) = out.events.pop_front()
    else {
        panic!("missing interruption")
    };
    assert!(id.matches(2));
    assert_eq!(result["stopReason"], "cancelled");
    assert!(out.events.is_empty());
}

#[tokio::test]
async fn approvals_answer_the_rpc_id_and_only_the_individually_offered_decision() {
    let (_dir, mut driver, mut out) = fixture();
    driver.turn.as_mut().unwrap().native = Some("active".into());
    let amendment = json!({"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["pwd"]}});
    for (id, choices) in [
        (json!(0), json!([amendment, "cancel"])),
        (json!("0"), json!(["decline"])),
    ] {
        let mut req = event(
            COMMAND,
            "active",
            json!({"itemId":"cmd","command":"pwd","approvalId":"not-the-rpc-id","availableDecisions":choices}),
        );
        req["id"] = id;
        driver.native(req, &mut out).await.unwrap();
    }
    let Some(Message::Call { params, .. }) = out.events.pop_front() else {
        panic!("missing approval")
    };
    assert_eq!(params["options"][0]["kind"], "allow_always");
    assert_eq!(params["options"].as_array().unwrap().len(), 2);
    let picked = &params["options"][0]["optionId"];
    driver
        .host(
            json!({"id":0,"result":{"outcome":{"outcome":"selected","optionId":picked}}}),
            &mut out,
        )
        .await
        .unwrap();
    driver
        .host(
            json!({"id":"0","result":{"outcome":{"outcome":"selected","optionId":picked}}}),
            &mut out,
        )
        .await
        .unwrap();
    assert_eq!(
        out.writes[0],
        json!({"id":0,"result":{"decision":amendment}})
    );
    assert_eq!(out.writes[1]["id"], "0");
    assert!(out.writes[1]["error"].is_object());
    assert!(Approval::new(json!(0), COMMAND, &json!({"availableDecisions":[]})).is_err());
    let human = Approval::new(
        json!(0),
        COMMAND,
        &json!({"kind":"humanCommand","availableDecisions":["acceptForSession","accept","cancel"]}),
    )
    .unwrap();
    assert_eq!(
        human
            .options()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["optionId"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["accept", "cancel"]
    );
}

#[tokio::test]
async fn resolved_profile_cannot_receive_late_grant_and_an_unrelated_thread_cannot_withdraw_it() {
    let (_dir, mut driver, mut out) = fixture();
    driver.turn.as_mut().unwrap().native = Some("active".into());
    let profile = json!({"fileSystem":{"read":["/requested"]}});
    let mut req = event(
        PROFILE,
        "active",
        json!({"itemId":"access","permissions":profile}),
    );
    req["id"] = json!("profile");
    driver.native(req.clone(), &mut out).await.unwrap();
    let mut resolved = json!({"method":"serverRequest/resolved","params":{"threadId":"other","requestId":"profile"}});
    driver.native(resolved.clone(), &mut out).await.unwrap();
    let selected =
        json!({"id":"profile","result":{"outcome":{"outcome":"selected","optionId":"turn"}}});
    driver.host(selected.clone(), &mut out).await.unwrap();
    assert_eq!(
        out.writes.pop().unwrap(),
        json!({"id":"profile","result":{"permissions":profile,"scope":"turn"}})
    );
    driver.native(req, &mut out).await.unwrap();
    resolved["params"]["threadId"] = json!("ours");
    driver.native(resolved, &mut out).await.unwrap();
    driver.host(selected, &mut out).await.unwrap();
    assert!(out.writes.is_empty());
    assert!(matches!(out.events.back(), Some(Message::Withdraw(_))));
}

#[tokio::test]
async fn canonical_updates_use_preexecution_image_and_never_expose_preview_as_new_text() {
    let (dir, mut driver, mut out) = fixture();
    driver.turn.as_mut().unwrap().native = Some("active".into());
    let path = dir.path().join("file");
    let (old, new) = ("hello\r\ntail", "bye\r\ntail\r\n");
    std::fs::write(&path, old).unwrap();
    let mut change = json!({"path":"file","kind":{"type":"update","move_path":null},"diff":"@@\n-hello\n+bye\n"});
    driver
        .native(
            event(
                "item/fileChange/patchUpdated",
                "active",
                json!({"itemId":"edit","changes":[change]}),
            ),
            &mut out,
        )
        .await
        .unwrap();
    let preview = updates(&mut out);
    assert!(preview[0]["content"].as_array().unwrap().is_empty());
    change["path"] = json!(path);
    change["diff"] =
        json!("@@ -1,2 +1,2 @@\n-hello\r\n-tail\n\\ No newline at end of file\n+bye\r\n+tail\r\n");
    // The CLI writes independently of the bridge, possibly before the host
    // consumes even item/started. Absolute and relative records still agree.
    std::fs::write(&path, new).unwrap();
    driver.native(event("item/completed", "active", json!({"item":{"type":"fileChange","id":"edit","changes":[change],"status":"completed"}})), &mut out).await.unwrap();
    let final_item = updates(&mut out).pop().unwrap();
    assert_eq!(
        final_item["content"][0],
        json!({"type":"diff","path":path,"oldText":old,"newText":new})
    );
}

#[tokio::test]
async fn inaccessible_update_and_add_are_not_projected_as_missing_files() {
    let (_dir, mut driver, mut out) = fixture();
    driver.turn.as_mut().unwrap().native = Some("active".into());
    for (kind, diff) in [("add", "secret\n"), ("update", "@@ -0,0 +1 @@\n+secret\n")] {
        driver.native(event("item/started", "active", json!({"item":{"type":"fileChange","id":"tool","changes":[{"path":"../outside","kind":{"type":kind},"diff":diff}],"status":"inProgress"}})), &mut out).await.unwrap();
        assert!(
            updates(&mut out)[0]["content"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn a_late_start_does_not_insert_a_second_copy_into_the_postimage() {
    let (dir, mut driver, mut out) = fixture();
    driver.turn.as_mut().unwrap().native = Some("active".into());
    std::fs::write(dir.path().join("late"), "head\ntail\n").unwrap();
    let mut item = json!({"type":"fileChange","id":"edit","status":"inProgress","changes":[{
        "path":"late","kind":{"type":"update"},"diff":"@@ -0,0 +1 @@\n+head\n"
    }]});
    driver
        .native(
            event("item/started", "active", json!({"item":item})),
            &mut out,
        )
        .await
        .unwrap();
    assert!(
        updates(&mut out)[0]["content"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    item["status"] = json!("completed");
    driver
        .native(
            event("item/completed", "active", json!({"item":item})),
            &mut out,
        )
        .await
        .unwrap();
    assert_eq!(
        updates(&mut out)[0]["content"][0],
        json!({
            "type":"diff","path":"late","oldText":"tail\n","newText":"head\ntail\n"
        })
    );
}

#[tokio::test]
async fn an_interrupt_reply_cannot_settle_or_override_the_original_turn() {
    let (_dir, mut driver, mut out) = fixture();
    driver.turn.as_mut().unwrap().native = Some("active".into());
    driver
        .host(
            json!({"method":"session/cancel","params":{"sessionId":"ours"}}),
            &mut out,
        )
        .await
        .unwrap();
    let interrupt = out.writes.pop().unwrap();
    driver
        .native(
            json!({"id":interrupt["id"],"error":{"code":-32600,"message":"no active turn"}}),
            &mut out,
        )
        .await
        .unwrap();
    assert!(out.events.is_empty());
    driver.native(json!({"method":"turn/completed","params":{"threadId":"ours","turn":{"id":"active","status":"failed","error":{"message":"provider unavailable"}}}}), &mut out).await.unwrap();
    let Some(Message::Response {
        id,
        outcome: Err(error),
    }) = out.events.pop_front()
    else {
        panic!("lost turn failure")
    };
    assert!(id.matches(2));
    assert_eq!(error.message, "provider unavailable");
}
