//! Drive the public socket as a reconnecting UI would. Neither client nor
//! stdio peer uses the daemon's conversation, ACP, or protocol structs.

use std::fs::{self, File};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::socket::{self, Daemon, Records};
use super::{replay, start};

struct Lane<'a> {
    daemon: &'a Daemon,
    session: u64,
    pane: u64,
}

impl<'a> Lane<'a> {
    async fn create(daemon: &'a Daemon, cwd: &Path, name: &str, flag: &str) -> Result<Self> {
        let command = json!([std::env::current_exe()?, "--interactive-acp", flag]);
        let reply = daemon
            .call(
                json!({"type":"create_acp","name":name,"cwd":cwd,"command":command}),
                "created",
            )
            .await?;
        let info = &reply["session"];
        Ok(Self {
            daemon,
            session: info["id"].as_u64().context("session id")?,
            pane: info["pane"].as_u64().context("pane id")?,
        })
    }

    fn address(&self, mut request: Value) -> Value {
        request["session"] = json!(self.session);
        request["pane"] = json!(self.pane);
        request
    }

    async fn call(&self, request: Value, reply: &str) -> Result<Value> {
        self.daemon.call(self.address(request), reply).await
    }

    async fn open(&self, request: Value) -> Result<Records> {
        self.daemon.open(self.address(request)).await
    }

    async fn inspected_model(&self) -> Result<Value> {
        let details = self.call(json!({"type":"inspect"}), "session").await?;
        Ok(details["session"]["panes"][0]["model"].clone())
    }

    async fn global(&self, expected: &str) -> Result<()> {
        let r = self
            .daemon
            .call(json!({"type":"subscribe"}), "subscribed")
            .await?;
        let entry = r["states"]
            .as_array()
            .context("state list")?
            .iter()
            .find(|row| row["session"] == self.session && row["pane"] == self.pane)
            .context("missing global pane state")?;
        assert_eq!(entry["source"], "acp");
        assert_eq!(entry["state"], expected, "{entry}");
        Ok(())
    }
}

struct View {
    wire: Records,
    session: u64,
    pane: u64,
    revision: u64,
    items: Vec<Value>,
    controls: Value,
}

impl View {
    async fn open(lane: &Lane<'_>) -> Result<Self> {
        let mut wire = lane
            .open(json!({"type":"subscribe_conversation","controls":true}))
            .await?;
        let snap = wire.next().await?;
        assert_eq!(snap["type"], "conversation_snapshot");
        assert_eq!(snap["session"], lane.session);
        assert_eq!(snap["pane"], lane.pane);
        ensure!(
            snap["controls"]["turn"]["state"].is_string(),
            "missing controls: {snap}"
        );
        Ok(Self {
            wire,
            session: lane.session,
            pane: lane.pane,
            revision: snap["revision"].as_u64().context("missing revision")?,
            items: serde_json::from_value(snap["items"].clone())?,
            controls: snap["controls"].clone(),
        })
    }

    async fn next(&mut self) -> Result<Value> {
        let mut event = self.wire.next().await?;
        assert_eq!(event["session"], self.session);
        assert_eq!(event["pane"], self.pane);
        match event["type"].as_str() {
            Some("conversation_controls") => {
                self.controls = event["controls"].take();
                ensure!(
                    self.controls["turn"]["state"].is_string(),
                    "missing turn state"
                );
            }
            Some("conversation_update") => {
                self.revision += 1;
                assert_eq!(event["revision"], self.revision, "missed/replayed content");
                replay(&mut self.items, &event["change"])?;
            }
            _ => bail!("unexpected conversation event: {event}"),
        }
        Ok(event)
    }

    async fn until(&mut self, reached: impl Fn(&Self) -> bool) -> Result<()> {
        while !reached(self) {
            self.next().await?;
        }
        Ok(())
    }

    async fn turn(&mut self, state: &str) -> Result<()> {
        self.until(|v| v.controls["turn"]["state"] == state).await
    }

    async fn begin(&mut self, lane: &Lane<'_>, text: &str) -> Result<u64> {
        lane.call(json!({"type":"prompt","text":text}), "ok")
            .await?;
        loop {
            let e = self.next().await?;
            if e["type"] == "conversation_update" {
                let item = &e["change"]["item"];
                assert_eq!(e["change"]["type"], "put", "unexpected first change: {e}");
                assert_eq!(
                    item["role"], "user",
                    "agent replied before the sent message"
                );
                assert_eq!(item["text"], text);
                break;
            }
        }
        self.turn("running").await?;
        json_handle(&self.controls["turn"]["turn_id"])
    }

    fn pending(&self) -> impl Iterator<Item = &Value> {
        self.items
            .iter()
            .filter(|i| i["type"] == "permission" && i["outcome"].is_null())
    }

    async fn pending_keys(&mut self, n: usize) -> Result<Vec<u64>> {
        self.until(|v| {
            v.pending().count() == n
                && v.controls["permission_keys"]
                    .as_array()
                    .is_some_and(|keys| {
                        keys.len() == n
                            && v.pending().all(|item| keys.contains(&item["request_key"]))
                    })
        })
        .await?;
        self.pending()
            .map(|i| json_handle(&i["request_key"]))
            .collect()
    }

    async fn outcome(&mut self, key: u64, expected: Value) -> Result<()> {
        let row = self
            .items
            .iter()
            .find(|i| i["request_key"] == key)
            .context("missing permission")?["id"]
            .clone();
        self.until(|v| {
            v.items
                .iter()
                .any(|i| i["id"] == row && i["outcome"] == expected)
                && v.controls["permission_keys"]
                    .as_array()
                    .is_some_and(|keys| keys.iter().all(|item| item.as_u64() != Some(key)))
        })
        .await?;
        assert_eq!(
            self.items
                .iter()
                .filter(|i| i["request_key"] == key)
                .count(),
            1,
            "duplicated permission row"
        );
        Ok(())
    }

    async fn reconnect(&mut self, lane: &Lane<'_>) -> Result<()> {
        let new = Self::open(lane).await?;
        assert_eq!(new.revision, self.revision);
        assert_eq!(new.items, self.items);
        assert_eq!(new.controls, self.controls);
        *self = new;
        Ok(())
    }
}

// Exercise the same number representation as a JSON.parse/JSON.stringify client.
fn json_handle(value: &Value) -> Result<u64> {
    let n = value.as_f64().context("missing numeric action handle")?;
    ensure!(
        n >= 1.0 && n < (1_u64 << 53) as f64,
        "not a safe JSON handle: {value}"
    );
    Ok(n as u64)
}

fn answer(key: u64, option: &str) -> Value {
    json!({"type":"answer_permission","request_key":key,"option_id":option})
}

fn selected(option: &str) -> Value {
    json!({"type":"selected","option_id":option})
}
fn set_model(id: &str) -> Value {
    json!({"type":"set_model","model_id":id})
}
fn interrupt(id: u64) -> Value {
    json!({"type":"cancel_turn","turn_id":id})
}

async fn permissions(lane: &Lane<'_>, view: &mut View, cwd: &Path, gate: &File) -> Result<u64> {
    const ALLOW: &str = "write:once/v1";
    const DENY: &str = "deny:once/v1";
    const SESSION: &str = "draft:yes/session";
    const NOTE: &str = "Field note: four trail markers recorded.\n";
    let field = cwd.join("field-note.txt");
    fs::write(&field, "original\n")?;
    view.begin(lane, "write note").await?;
    let first = view.pending_keys(1).await?[0];
    let permission = view.pending().next().unwrap();
    assert_eq!(
        permission["options"],
        json!([
            {"id":ALLOW,"label":"Allow once","intent":"allow_once"},
            {"id":DENY,"label":"Deny once","intent":"reject_once"}
        ])
    );
    lane.global("waiting_for_input").await?;
    view.reconnect(lane).await?;
    lane.call(answer(first, "allow_always"), "error").await?;
    lane.call(answer(first, DENY), "ok").await?;
    view.outcome(first, selected(DENY)).await?;
    view.turn("ready").await?;
    assert_eq!(fs::read_to_string(&field)?, "original\n");
    assert!(view.items.iter().any(|i| i["role"] == "agent"
        && i["text"] == "Permission denied. Left field-note.txt untouched."));
    lane.global("done").await?;
    view.reconnect(lane).await?;

    // Answer in reverse order. The agent independently checks number 71 vs
    // string "71", the exact option ids, and an affirmative result for each.
    gate.lock()?;
    view.begin(lane, "write two notes").await?;
    let keys = view.pending_keys(2).await?;
    assert_ne!(
        keys[0], first,
        "old request key was reused for a new request"
    );
    assert_ne!(keys[0], keys[1]);
    assert_eq!(
        view.pending().nth(1).unwrap()["options"],
        json!([
            {"id":SESSION,"label":"Allow draft notes for this session","intent":"allow_always"},
            {"id":"draft:no/session","label":"Deny draft notes for this session","intent":"reject_always"}
        ])
    );
    lane.call(answer(first, ALLOW), "error").await?;
    lane.call(answer(keys[1], ALLOW), "error").await?;
    lane.call(answer(keys[1], SESSION), "ok").await?;
    view.outcome(keys[1], selected(SESSION)).await?;
    lane.call(answer(keys[1], SESSION), "error").await?;
    assert_eq!(view.pending().count(), 1);
    lane.global("waiting_for_input").await?;
    lane.call(answer(keys[0], ALLOW), "ok").await?;
    view.outcome(keys[0], selected(ALLOW)).await?;
    lane.global("working").await?;
    gate.unlock()?;
    view.turn("ready").await?;
    lane.global("done").await?;
    assert_eq!(fs::read_to_string(&field)?, NOTE);
    assert_eq!(fs::read_to_string(cwd.join("draft-note.txt"))?, NOTE);
    Ok(keys[0])
}

async fn interruptions(
    lane: &Lane<'_>,
    view: &mut View,
    stale_key: u64,
    gate: &File,
) -> Result<()> {
    let mut previous_turn = None;
    for text in ["write note", "long turn"] {
        gate.lock()?;
        let id = view.begin(lane, text).await?;
        let key = if text == "write note" {
            let key = view.pending_keys(1).await?[0];
            lane.call(answer(stale_key, "write:once/v1"), "error")
                .await?;
            Some(key)
        } else {
            view.until(|v| {
                v.items
                    .iter()
                    .any(|i| i["text"] == "Survey in progress. Interrupt to stop the survey.")
            })
            .await?;
            lane.global("working").await?;
            assert_ne!(previous_turn, Some(id));
            lane.call(interrupt(previous_turn.unwrap()), "error")
                .await?;
            None
        };
        lane.call(set_model("atlas/v2"), "error").await?;
        lane.call(interrupt(id), "ok").await?;
        view.turn("cancelling").await?;
        assert_eq!(view.controls["turn"]["turn_id"], id);
        if let Some(key) = key {
            view.outcome(key, json!({"type":"cancelled"})).await?;
            lane.call(answer(key, "write:once/v1"), "error").await?;
        }
        // A cancel notification (even with all requests dismissed) is NOT a
        // prompt response. Hold the agent before its terminal JSON-RPC reply.
        lane.call(json!({"type":"prompt","text":"too early"}), "error")
            .await?;
        lane.global("working").await?;
        view.reconnect(lane).await?;
        gate.unlock()?;
        view.turn("interrupted").await?;
        lane.global("waiting_for_input").await?;
        previous_turn = Some(id);
    }
    Ok(())
}

async fn model_switch(lane: &Lane<'_>, view: &mut View, gate: &File) -> Result<()> {
    gate.lock()?;
    let before = view.revision;
    let mut switching = lane.open(set_model("atlas/v2")).await?;
    view.turn("switching_model").await?;
    assert_eq!(
        view.controls["model"]["current"], "survey/v1",
        "unconfirmed switch"
    );
    assert_eq!(lane.inspected_model().await?, "survey/v1");
    lane.call(
        json!({"type":"prompt","text":"not during a switch"}),
        "error",
    )
    .await?;
    gate.unlock()?;
    assert_eq!(switching.next().await?["type"], "ok");
    view.until(|v| {
        v.controls["model"]["current"] == "atlas/v2"
            && v.controls["turn"]["state"] != "switching_model"
    })
    .await?;
    assert_eq!(lane.inspected_model().await?, "atlas/v2");
    assert_eq!(
        view.revision, before,
        "a model switch changed content revision"
    );
    lane.call(set_model("not-offered"), "error").await?;
    lane.call(set_model("survey/v1"), "error").await?;
    view.turn("switching_model").await?;
    view.until(|v| v.controls["turn"]["state"] != "switching_model")
        .await?;
    assert_eq!(
        view.controls["model"]["current"], "atlas/v2",
        "rejected model became current"
    );
    assert_eq!(lane.inspected_model().await?, "atlas/v2");
    view.reconnect(lane).await?;
    Ok(())
}

pub(super) async fn exercise() -> Result<()> {
    let tmp = socket::private_dir("mux-input-")?;
    let cwd = tmp.path().join("workspace");
    fs::create_dir(&cwd)?;
    let gate = File::create(cwd.join("peer-gate"))?;
    let mut daemon = start(tmp.path()).await?;
    let lane = Lane::create(&daemon, &cwd, "field-guide", "--test-gates").await?;
    let mut view = View::open(&lane).await?;
    assert_eq!(view.controls["turn"]["state"], "ready");
    assert_eq!(
        view.controls["model"],
        json!({"current":"survey/v1","choices":[
        {"id":"survey/v1","name":"Surveyor"},{"id":"atlas/v2","name":"Atlas"}]})
    );
    assert!(view.items.is_empty());
    let mut legacy = lane.open(json!({"type":"subscribe_conversation"})).await?;
    let first = legacy.next().await?;
    assert_eq!(first["type"], "conversation_snapshot");
    assert!(
        first.get("controls").is_none(),
        "legacy subscriber unexpectedly opted in"
    );
    let legacy_revision = first["revision"].as_u64().context("snapshot revision")?;

    gate.lock()?;
    view.begin(&lane, "stream").await?; // The agent cannot send *any* chunk yet.
    lane.global("working").await?;
    gate.unlock()?;
    let mut pieces = Vec::new();
    while view.controls["turn"]["state"] != "ready" {
        let event = view.next().await?;
        let change = &event["change"];
        if change["item"]["role"] == "agent" {
            pieces.push(change["item"]["text"].clone());
        }
        if change["type"] == "append_text" {
            pieces.push(change["text"].clone());
        }
    }
    assert_eq!(
        pieces,
        [
            "Opening the field journal. ",
            "Four trail markers are visible. ",
            "The route is clear."
        ]
    );
    lane.global("done").await?;
    view.begin(&lane, "reach token limit").await?;
    view.turn("ready").await?;
    lane.global("blocked").await?;

    let stale_key = permissions(&lane, &mut view, &cwd, &gate).await?;
    interruptions(&lane, &mut view, stale_key, &gate).await?;
    model_switch(&lane, &mut view, &gate).await?;
    view.begin(&lane, "follow up").await?;
    view.turn("ready").await?;
    assert_eq!(
        view.items.last().unwrap()["text"],
        "Received ‘follow up’. Current model: atlas/v2."
    );
    lane.global("done").await?;
    // This post-switch content is a barrier for the legacy connection: no
    // pending timers or short read timeouts to infer the absence of controls.
    let mut legacy_items = Vec::new();
    for revision in legacy_revision + 1..=view.revision {
        let e = legacy.next().await?;
        assert_eq!(e["type"], "conversation_update");
        assert_eq!(e["revision"], revision);
        replay(&mut legacy_items, &e["change"])?;
    }
    assert_eq!(view.items, legacy_items);

    let fixed = Lane::create(&daemon, &cwd, "fixed-guide", "--fixed-model").await?;
    let mut only = View::open(&fixed).await?;
    let model = &only.controls["model"];
    assert_eq!(model["current"], "survey/v1");
    assert_eq!(
        model["choices"],
        json!([{"id":"survey/v1","name":"Surveyor"}])
    );
    fixed.call(set_model("atlas/v2"), "error").await?;
    only.begin(&fixed, "follow up").await?;
    only.turn("ready").await?;
    assert_eq!(
        only.items.last().unwrap()["text"],
        "Received ‘follow up’. Current model: survey/v1."
    );
    for session in [fixed.session, lane.session] {
        daemon
            .call(json!({"type":"kill","session":session}), "ok")
            .await?;
    }
    daemon.process.kill().await?;
    Ok(())
}
