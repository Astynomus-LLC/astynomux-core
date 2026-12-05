//! POSIX PTY equipment; the decoder and document tests are platform-independent.
//! The peer reads the actual slave input stream, including every reply and key.
#![cfg(unix)]
#[path = "../examples/support/socket.rs"]
mod socket;

use std::io::{self, BufRead, Read, Write};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use socket::{Daemon, Records};
use tokio::{process::Command, time::timeout};

fn send(verb: char, msg: Value) -> Result<()> {
    write!(io::stdout(), "\x1b_tsp;{verb};{msg}\x1b\\")?;
    Ok(io::stdout().flush()?)
}
fn exact(input: &mut impl Read, bytes: &[u8]) -> Result<()> {
    let mut got = vec![0; bytes.len()];
    input.read_exact(&mut got)?;
    ensure!(got == bytes, "expected {bytes:?}, read {got:?}");
    Ok(())
}
fn packet(input: &mut impl BufRead, verb: char) -> Result<Value> {
    exact(input, format!("\x1b_tsp;{verb};").as_bytes())?;
    let mut body = Vec::new();
    input.read_until(27, &mut body)?;
    ensure!(body.pop() == Some(27), "truncated TSP input");
    exact(input, b"\\")?;
    Ok(serde_json::from_slice(&body)?)
}
fn frame(input: &mut impl BufRead, surface: &str, seq: u64, ops: Value) -> Result<()> {
    send('f', json!({"sf":surface,"s":seq,"ops":ops}))?;
    assert_eq!(
        packet(input, 'e')?,
        json!({"ev":"ack","sf":surface,"s":seq})
    );
    Ok(())
}
fn inline(input: &mut impl BufRead) -> Result<()> {
    send(
        'o',
        json!({"id":"s:1","mode":"inline","role":"omp.session"}),
    )?;
    frame(
        input,
        "s:1",
        1,
        json!([
            ["add","dock","s:1",null,{"id":"dock","k":"col","c":[
                {"id":"composer","k":"col","p":{"role":"omp.editor"},"c":[
                    {"id":"draft","k":"editor","p":{"text":"held draft","sendable":true}},
                    {"id":"chip","k":"row","p":{"role":"omp.composer.model","actions":{"click":"status.model"}},"c":[
                        {"id":"model-name","k":"text","p":{"text":"Surveyor"}}]}
                ]}
            ]}], ["focus","draft"]
        ]),
    )
}

#[test]
#[ignore = "slave-side peer for the daemon socket test"]
fn tsp_peer() -> Result<()> {
    ensure!(
        std::process::Command::new("stty")
            .args(["raw", "-echo"])
            .status()?
            .success(),
        "stty raw"
    );
    let mut input = io::stdin().lock();
    print!("\x1b[2J\x1b[HROW BEFORE HELLO");
    io::stdout().flush()?;
    exact(&mut input, b"!")?;
    // One PTY write with a trailing DA1 fence, as in pi-tui's real startup.
    write!(
        io::stdout(),
        "\x1b_tsp;q;{}\x1b\\\x1b[c",
        json!({"q":"hello","app":"omp","v":[1],"features":["edit","undo","send"]})
    )?;
    io::stdout().flush()?;
    let hello = packet(&mut input, 'r')?;
    ensure!(
        hello["r"] == "hello" && hello["v"] == 1 && hello["cols"] == 80,
        "{hello}"
    );
    exact(&mut input, b"\x1b[?")?;
    input.read_until(b'c', &mut Vec::new())?;
    inline(&mut input)?;
    for event in [
        json!({"ev":"focus","sf":"s:1","id":"draft"}),
        json!({"ev":"undo","sf":"s:1","id":"draft"}),
        json!({"ev":"send","sf":"s:1","id":"draft","text":"held draft"}),
    ] {
        assert_eq!(packet(&mut input, 'e')?, event);
    }
    assert_eq!(
        packet(&mut input, 'e')?,
        json!({"ev":"action","sf":"s:1","id":"chip","act":"status.model"})
    );
    exact(&mut input, b"\x1b[B")?; // No extra return, fallback click, or TSP key event.
    frame(
        &mut input,
        "s:1",
        2,
        json!([
            ["set","draft",{"sendable":false}], ["focus",null],
            ["add","busy","dock",null,{"id":"busy","k":"row","p":{"role":"omp.working"}}]
        ]),
    )?;
    assert_eq!(packet(&mut input, 'e')?, json!({"ev":"resize","cols":90}));
    // Abrupt handback without a surface close. A subsequent frame only patches
    // two existing props: replacing the document would lose the model and draft.
    print!("\r\nPLAIN CONTROL RESTORED");
    io::stdout().flush()?;
    exact(&mut input, b"R")?;
    frame(
        &mut input,
        "s:1",
        3,
        json!([["del","busy"],["set","draft",{"sendable":true}],["focus","draft"]]),
    )?;
    exact(&mut input, b"P")?;
    send('o', json!({"id":"page","mode":"screen"}))?;
    frame(
        &mut input,
        "page",
        1,
        json!([["add","dock","page",null,{"id":"dock","k":"text","p":{"text":"cover page"}}]]),
    )?;
    exact(&mut input, b"x")?;
    send('x', json!({"id":"page","keep":false}))?;
    exact(&mut input, b"x")?;
    send('x', json!({"id":"s:1","keep":false}))?;
    exact(&mut input, b"N")?;
    inline(&mut input)?;
    exact(&mut input, b"Q")?;
    std::process::exit(0); // No x and no libtest footer: loss on child exit alone.
}

// Exercise the shared client's real tagged NDJSON decoder as well as an
// independent JSON consumer (node tables use decimal-string object keys).
async fn typed(record: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    astynomux_core::protocol::read_reply(&mut line.as_slice())
        .await?
        .context("missing reply")?;
    Ok(())
}

async fn change(stream: &mut Records, revision: &mut u64, kind: &str) -> Result<Value> {
    let r = stream.next().await?;
    typed(&r).await?;
    *revision += 1;
    ensure!(
        r["type"] == "tree_update" && r["revision"] == *revision && r["change"]["type"] == kind,
        "expected {kind} at revision {revision}, got {r}"
    );
    Ok(r["change"].clone())
}
async fn state(stream: &mut Records, pane: u64, want: &str) -> Result<()> {
    loop {
        let r = stream.next().await?;
        if r["type"] == "agent_cleared" {
            continue;
        }
        ensure!(r["type"] == "agent_event", "expected agent event: {r}");
        let e = &r["event"];
        ensure!(
            e["pane"] == pane
                && e["state"] == want
                && e["source"] == "tsp"
                && e["confidence"] == "high",
            "expected {want}, got {e}"
        );
        return Ok(());
    }
}
async fn showing(rows: &mut Records, text: &str) -> Result<()> {
    loop {
        let r = rows.next().await?;
        ensure!(r["type"] == "frame", "{r}");
        if r["frame"]["screen"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["chars"].as_str().is_some_and(|s| s.contains(text)))
        {
            return Ok(());
        }
    }
}

#[tokio::test]
async fn late_tree_deltas_input_handback_exit_and_generation() -> Result<()> {
    timeout(Duration::from_secs(12), async {
        let dir = socket::private_dir("mux-tsp-")?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_astynomux-core"));
        cmd.env("HOME", dir.path()).env("SHELL", "/bin/sh");
        let mut d = Daemon::start(dir.path(), cmd).await?;
        let mut states = d.open(json!({"type":"subscribe"})).await?;
        assert_eq!(states.next().await?["states"], json!([]));
        let reply = d.call(json!({"type":"create","name":"late","tsp":true,"command":[std::env::current_exe()?,"--exact","tsp_peer","--ignored","--nocapture"]}), "created").await?;
        let session = reply["session"]["id"].as_u64().unwrap();
        let pane = reply["session"]["pane"].as_u64().unwrap();
        let subscribe = json!({"type":"subscribe_tree","session":session,"pane":pane});
        let mut trees = d.open(subscribe.clone()).await?;
        let cut = trees.next().await?;
        assert_eq!((cut["version"]["minor"].as_u64(),cut["revision"].as_u64(),cut.get("tree")), (Some(8),Some(0),Some(&Value::Null)));
        let mut rows = d.open(json!({"type":"attach","session":session,"pane":pane})).await?;
        showing(&mut rows, "ROW BEFORE HELLO").await?;
        let inspect = json!({"type":"inspect","session":session});
        let offered = d.call(inspect.clone(),"session").await?;
        assert_eq!(offered["session"]["panes"][0]["tsp"], true);
        assert!(offered["session"]["panes"][0].get("tsp_visible").is_none());
        let key = |text: &str| json!({"type":"input","session":session,"pane":pane,"input":{"type":"text","text":text}});
        d.call(key("!"),"ok").await?;
        let mut rev = 0;
        let tree = change(&mut trees,&mut rev,"show").await?["tree"].clone();
        let nodes = tree["nodes"].as_object().unwrap();
        let editor = tree["focus"].as_u64().context("focused editor")?.to_string();
        assert_eq!(nodes[&editor]["text"], "held draft");
        let chip = nodes.values().find(|n| n["role"] == "omp.composer.model").context("model chip")?;
        let visible = d.call(inspect.clone(),"session").await?;
        assert_eq!(visible["session"]["panes"][0]["tsp_visible"], true);
        assert_eq!(visible["session"]["panes"][0]["model"], "Surveyor");
        let click = json!({"type":"tree_input","session":session,"pane":pane,"tree_id":tree["id"],"node":chip["id"],"input":{"type":"click"}});
        state(&mut states,pane,"waiting_for_input").await?;
        for gesture in [json!({"type":"focus"}),json!({"type":"undo"}),json!({"type":"send","text":"held draft"})] {
            d.call(json!({"type":"tree_input","session":session,"pane":pane,"tree_id":tree["id"],"node":tree["focus"],"input":gesture}),"ok").await?;
        }
        d.call(click.clone(),"ok").await?;
        d.call(json!({"type":"input","session":session,"pane":pane,"input":{"type":"key","key":"down"}}),"ok").await?;
        let patch = change(&mut trees,&mut rev,"patch").await?;
        assert!(patch["patch"]["upsert"].get(chip["id"].to_string()).is_none(), "unchanged chip must not be transferred");
        state(&mut states,pane,"working").await?;
        d.call(json!({"type":"resize","session":session,"pane":pane,"cols":90,"rows":24}),"ok").await?;
        change(&mut trees,&mut rev,"rows").await?;
        showing(&mut rows,"PLAIN CONTROL RESTORED").await?;
        let handback = d.call(inspect,"session").await?;
        assert!(handback["session"]["panes"][0].get("tsp_visible").is_none());
        assert!(handback["session"]["panes"][0].get("model").is_none());
        let cleared = states.next().await?;
        assert_eq!((&cleared["type"], &cleared["pane"]), (&json!("agent_cleared"), &json!(pane)));
        assert_eq!(d.call(click.clone(),"error").await?["code"], "invalid_request");
        d.call(key("R"),"ok").await?;
        let resumed = change(&mut trees,&mut rev,"show").await?;
        assert_eq!(resumed["tree"], tree, "handback must retain unchanged nodes and focus");
        let snapshot = d.call(subscribe.clone(),"tree_snapshot").await?;
        typed(&snapshot).await?;
        assert_eq!(snapshot["tree"], tree);
        state(&mut states,pane,"waiting_for_input").await?;
        d.call(key("P"),"ok").await?;
        let page = change(&mut trees,&mut rev,"show").await?;
        assert_ne!(page["tree"]["id"], tree["id"]);
        d.call(click.clone(),"error").await?;
        d.call(key("x"),"ok").await?;
        assert_eq!(change(&mut trees,&mut rev,"show").await?["tree"], tree);
        d.call(key("x"),"ok").await?;
        change(&mut trees,&mut rev,"rows").await?;
        d.call(key("N"),"ok").await?;
        assert_ne!(change(&mut trees,&mut rev,"show").await?["tree"]["id"], tree["id"]);
        d.call(click.clone(),"error").await?;
        d.call(key("Q"),"ok").await?;
        change(&mut trees,&mut rev,"rows").await?;
        loop {
            if d.call(json!({"type":"inspect","session":session}),"session").await?["session"]["running"] == false { break; }
            tokio::task::yield_now().await;
        }
        d.call(json!({"type":"respawn","session":session,"pane":pane}),"ok").await?;
        assert_eq!(trees.next().await?["type"], "ended");
        assert_eq!(d.call(subscribe.clone(),"tree_snapshot").await?["revision"], 0);
        d.call(click.clone(),"error").await?;
        // Checkpoint a live tree, then restore only the launch setting and rows.
        d.call(json!({"type":"resize","session":session,"pane":pane,"cols":80,"rows":24}),"ok").await?;
        let mut restored_rows = d.open(json!({"type":"attach","session":session,"pane":pane})).await?;
        showing(&mut restored_rows,"ROW BEFORE HELLO").await?;
        let mut again = d.open(subscribe.clone()).await?;
        assert_eq!(again.next().await?["tree"],Value::Null);
        d.call(key("!"),"ok").await?;
        assert_ne!(change(&mut again,&mut 0,"show").await?["tree"]["id"],tree["id"]);
        use rustix::process::{kill_process,Pid,Signal};
        kill_process(Pid::from_raw(d.process.id().context("live daemon")? as i32).context("daemon pid")?, Signal::TERM)?;
        ensure!(d.process.wait().await?.success(),"graceful checkpoint");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_astynomux-core"));
        cmd.env("HOME",dir.path()).env("SHELL","/bin/sh");
        let mut d = Daemon::start(dir.path(),cmd).await?;
        let info = d.call(json!({"type":"inspect","session":session}),"session").await?;
        assert_eq!(info["session"]["panes"][0]["tsp"],true);
        assert_eq!(info["session"]["running"],false);
        assert_eq!(d.call(subscribe,"tree_snapshot").await?["tree"],Value::Null);
        d.call(click,"error").await?;
        d.call(json!({"type":"kill","session":session}),"ok").await?;
        d.process.kill().await?;
        Ok::<_,anyhow::Error>(())
    }).await.context("TSP PTY / local socket deadline")?
}
