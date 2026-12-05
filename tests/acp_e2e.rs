//! Run: cargo test -p astynomux-core --test acp_e2e
//! harness=false: the same executable can be a real stdio peer without a
//! libtest banner corrupting its JSON-RPC output. No extra toolchain or shell.
#[path = "acp_e2e/adapters.rs"]
mod adapters;
#[path = "acp_e2e/controls.rs"]
mod controls;
#[path = "acp_e2e/interactive.rs"]
mod interactive;
#[cfg(unix)]
#[path = "acp_e2e/interception.rs"]
mod interception;
#[path = "acp_e2e/settlement.rs"]
mod settlement;
#[path = "../examples/support/socket.rs"]
mod socket;

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use socket::Daemon;
use tokio::process::Command;
use tokio::time::timeout;

const SID: &str = "opaque-agent-session-not-a-daemon-id";
const FIRST: &str = "Count and record the inventory";
const SECOND: &str = "Request the next operation";
const BEFORE: &str = "item=count\ncrates=4";
const AFTER: &str = "recorded=4\n";
const BARRIER: &str = "Permission is still pending";
const CRASH: &str = "Exit before replying to this turn";

struct Peer<R> {
    input: io::Lines<R>,
}

impl<R: BufRead> Peer<R> {
    fn recv(&mut self) -> Result<Value> {
        let line = self
            .input
            .next()
            .context("unexpected EOF from ACP host")??;
        let msg: Value = serde_json::from_str(&line)?;
        ensure!(msg["jsonrpc"] == "2.0", "bad RPC envelope: {msg}");
        Ok(msg)
    }

    fn expect(&mut self, method: &str) -> Result<Value> {
        let msg = self.recv()?;
        ensure!(msg["method"] == method && !msg["id"].is_null(), "{msg}");
        Ok(msg)
    }

    fn prompt(&mut self, text: &str) -> Result<Value> {
        let msg = self.expect("session/prompt")?;
        assert_eq!(msg["params"]["sessionId"], SID);
        if msg["params"]["prompt"][0]["text"] == CRASH {
            std::process::exit(17);
        }
        assert_eq!(
            msg["params"]["prompt"],
            json!([{"type":"text","text":text}])
        );
        Ok(msg["id"].clone())
    }

    fn result(&mut self, id: Value) -> Result<Value> {
        let msg = self.recv()?;
        ensure!(msg["id"] == id && msg.get("result").is_some(), "{msg}");
        Ok(msg["result"].clone())
    }
}

fn send(mut msg: Value) -> Result<()> {
    msg["jsonrpc"] = json!("2.0");
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &msg)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn update(body: Value) -> Result<()> {
    send(json!({"method":"session/update","params":{"sessionId":SID,"update":body}}))
}

fn fixture(version: u64) -> Result<()> {
    let mut peer = Peer {
        input: io::stdin().lock().lines(),
    };
    let init = peer.expect("initialize")?;
    let capabilities = &init["params"]["clientCapabilities"];
    assert_eq!(init["params"]["protocolVersion"], 1);
    assert_eq!(capabilities["fs"]["readTextFile"], true);
    assert_eq!(capabilities["fs"]["writeTextFile"], true);
    send(
        json!({"id":init["id"],"result":{"protocolVersion":version,"agentCapabilities":{},"authMethods":[]}}),
    )?;
    if version != 1 {
        return Ok(());
    }
    let new = peer.expect("session/new")?;
    let cwd = Path::new(new["params"]["cwd"].as_str().context("session cwd")?);
    assert!(cwd.is_absolute());
    assert_eq!(
        cwd.canonicalize()?,
        std::env::current_dir()?.canonicalize()?
    );
    assert_eq!(new["params"]["mcpServers"], json!([]));
    send(json!({"id":new["id"],"result":{"sessionId":SID}}))?;

    let id = peer.prompt(FIRST)?;
    let path = cwd.join("ledger.txt");
    send(
        json!({"method":"fs/read_text_file","id":"range","params":{"sessionId":SID,"path":path,"line":2,"limit":1}}),
    )?;
    assert_eq!(peer.result(json!("range"))?["content"], "crates=4");
    for text in ["Count: ", "four."] {
        update(
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}),
        )?;
    }
    update(
        json!({"sessionUpdate":"tool_call","toolCallId":"write-A","name":"write","title":"Record inventory","kind":"edit","status":"in_progress","rawInput":{"path":"ledger.txt"}}),
    )?;
    send(
        json!({"method":"fs/write_text_file","id":33,"params":{"sessionId":SID,"path":path,"content":AFTER}}),
    )?;
    assert_eq!(peer.result(json!(33))?, json!({}));
    update(
        json!({"sessionUpdate":"tool_call_update","toolCallId":"write-A","status":"completed","rawOutput":{"recorded":4}}),
    )?;
    send(json!({"id":id,"result":{"stopReason":"end_turn"}}))?;

    peer.prompt(SECOND)?;
    send(
        json!({"method":"session/request_permission","id":"approval","params":{"sessionId":SID,"toolCall":{"toolCallId":"shell-B","kind":"execute","title":"Verify inventory","rawInput":{"command":"verify"}},"options":[{"optionId":"yes","name":"Once","kind":"allow_once"},{"optionId":"no","name":"Not now","kind":"reject_once"}]}}),
    )?;
    // The response to this *different* request is a causal barrier, not a guessed
    // quiet period: the host is alive, but must not have answered the permission.
    send(
        json!({"method":"fs/read_text_file","id":"barrier","params":{"sessionId":SID,"path":path}}),
    )?;
    assert_eq!(peer.result(json!("barrier"))?["content"], AFTER);
    update(
        json!({"sessionUpdate":"plan","entries":[{"content":BARRIER,"priority":"medium","status":"pending"}]}),
    )?;
    for line in peer.input {
        let line = line?;
        if serde_json::from_str::<Value>(&line)?["method"] == "session/cancel" {
            continue;
        }
        fs::write(cwd.join("unexpected-input"), &line)?;
        anyhow::bail!("unexpected input while approval pending: {line}");
    }
    Ok(())
}

fn replay(items: &mut Vec<Value>, change: &Value) -> Result<()> {
    match change["type"].as_str() {
        Some("put") => {
            let item = &change["item"];
            ensure!(item["id"].is_u64(), "missing row id: {item}");
            if let Some(old) = items.iter_mut().find(|i| i["id"] == item["id"]) {
                old.clone_from(item);
            } else {
                items.push(item.clone());
            }
        }
        Some("append_text") => {
            let item = items
                .iter_mut()
                .find(|i| i["id"] == change["id"])
                .context("text delta on unknown row")?;
            let Value::String(text) = &mut item["text"] else {
                anyhow::bail!("text delta on non-text row")
            };
            text.push_str(change["text"].as_str().context("missing chunk")?);
        }
        _ => anyhow::bail!("unknown normalized change: {change}"),
    }
    Ok(())
}

async fn start(base: &Path) -> Result<Daemon> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_astynomux-core"));
    cmd.env("HOME", base).env("USERPROFILE", base);
    Daemon::start(base, cmd).await
}

async fn mode_isolation(daemon: &Daemon, session: u64, pane: u64) -> Result<()> {
    for request in [
        json!({"type":"attach","session":session}),
        json!({"type":"input","session":session,"input":{"type":"text","text":"not a prompt"}}),
        json!({"type":"subscribe_tree","session":session}),
        json!({"type":"tree_input","session":session,"pane":pane,"tree_id":1,"node":1,"input":{"type":"click"}}),
        json!({"type":"split","session":session,"axis":"horizontal"}),
    ] {
        daemon.call(request, "error").await?;
    }
    let created = daemon.call(json!({"type":"create","name":"real-pty","command":[std::env::current_exe()?,"--pty-fixture"]}), "created").await?;
    let terminal = &created["session"]["id"];
    let mut view = daemon
        .open(json!({"type":"attach","session":terminal}))
        .await?;
    assert_eq!(view.next().await?["type"], "frame");
    daemon
        .call(
            json!({"type":"subscribe_conversation","session":terminal}),
            "error",
        )
        .await?;
    daemon
        .call(
            json!({"type":"prompt","session":terminal,"text":"not terminal input"}),
            "error",
        )
        .await?;
    // This acknowledged structural mutation commits the simultaneous ACP
    // snapshot even on platforms where the restart below is a hard kill.
    daemon
        .call(
            json!({"type":"resize","session":terminal,"cols":48,"rows":10}),
            "ok",
        )
        .await?;
    daemon
        .call(json!({"type":"kill","session":terminal}), "ok")
        .await?;
    Ok(())
}

async fn restart(mut old: Daemon, base: &Path) -> Result<Daemon> {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process};
        let pid = Pid::from_raw(old.process.id().context("daemon exited early")? as i32)
            .context("invalid daemon pid")?;
        kill_process(pid, Signal::TERM)?;
        ensure!(old.process.wait().await?.success(), "graceful stop failed");
    }
    #[cfg(windows)]
    old.process.kill().await?;
    start(base).await
}

async fn seed_repo(dir: &Path) -> Result<()> {
    fs::create_dir(dir)?;
    fs::write(dir.join("ledger.txt"), BEFORE)?;
    for args in [
        &["init", "-q", "--template="][..],
        &["add", "ledger.txt"],
        &["commit", "-qm", "initial ledger"],
    ] {
        let mut git = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key
                .as_encoded_bytes()
                .get(..4)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"GIT_"))
            {
                git.env_remove(key);
            }
        }
        let output = git
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@invalid",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .output()
            .await?;
        ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

async fn exercise() -> Result<()> {
    let dir = socket::private_dir("mux-acp-")?;
    let source = dir.path().join("source");
    seed_repo(&source).await?;
    let daemon = start(dir.path()).await?;
    daemon.call(json!({"type":"create_acp","name":"unsupported","cwd":source,"command":[std::env::current_exe()?,"--incompatible-fixture"]}), "error").await?;
    assert_eq!(
        daemon.call(json!({"type":"list"}), "sessions").await?["sessions"],
        json!([])
    );
    let mut states = daemon.open(json!({"type":"subscribe"})).await?;
    assert_eq!(states.next().await?["states"], json!([]));
    let created = daemon.call(json!({"type":"create_acp","name":"inventory","repo":source,"command":[std::env::current_exe()?,"--acp-fixture"]}), "created").await?;
    let work = Path::new(
        created["session"]["worktree"]
            .as_str()
            .context("missing private worktree")?,
    );
    assert_ne!(work.canonicalize()?, source.canonicalize()?);
    let session = created["session"]["id"]
        .as_u64()
        .context("missing session id")?;
    let pane = created["session"]["pane"]
        .as_u64()
        .context("missing pane id")?;
    let inspected = daemon
        .call(json!({"type":"inspect","session":session}), "session")
        .await?;
    assert_eq!(inspected["session"]["panes"][0]["mode"], "acp");
    let sub = json!({"type":"subscribe_conversation","session":session,"pane":pane});
    let mut live = daemon.open(sub.clone()).await?;
    let initial = live.next().await?;
    assert_eq!(initial["type"], "conversation_snapshot");
    assert_eq!(initial["items"], json!([]));
    let mut rev = initial["revision"].as_u64().context("snapshot revision")?;
    daemon
        .call(
            json!({"type":"prompt","session":session,"text":FIRST}),
            "ok",
        )
        .await?;
    let mut worked = false;
    loop {
        let msg = states.next().await?;
        assert_eq!(msg["type"], "agent_event");
        let e = &msg["event"];
        assert_eq!(e["source"], "acp");
        assert_eq!(e["session"], session);
        assert_eq!(e["pane"], pane);
        match e["state"].as_str() {
            Some("working") => worked = true,
            Some("done") => break,
            Some("waiting_for_input") => (),
            _ => anyhow::bail!("unexpected state: {e}"),
        }
    }
    assert!(worked);
    daemon
        .call(
            json!({"type":"prompt","session":session,"pane":pane,"text":SECOND}),
            "ok",
        )
        .await?;
    let mut items = Vec::new();
    let mut streamed = false;
    loop {
        let msg = live.next().await?;
        assert_eq!(msg["type"], "conversation_update");
        assert_eq!(msg["session"], session);
        assert_eq!(msg["pane"], pane);
        rev += 1;
        assert_eq!(msg["revision"], rev);
        let change = &msg["change"];
        streamed |= change["type"] == "append_text" && change["text"] == "four.";
        replay(&mut items, change)?;
        if items
            .iter()
            .any(|i| i["type"] == "plan" && i["entries"][0]["text"] == BARRIER)
        {
            break;
        }
    }
    assert!(streamed);
    assert!(
        items
            .iter()
            .any(|i| i["role"] == "agent" && i["text"] == "Count: four.")
    );
    assert!(
        items
            .iter()
            .any(|i| i["role"] == "user" && i["text"] == FIRST)
    );
    let tool = items
        .iter()
        .find(|i| i["type"] == "tool" && i["tool_id"] == "write-A")
        .context("missing write tool")?;
    assert_eq!(tool["name"], "write");
    assert_eq!(tool["arguments"], json!({"path":"ledger.txt"}));
    assert_eq!(tool["status"], "completed");
    assert_eq!(tool["result"], json!({"recorded":4}));
    let diff = items
        .iter()
        .find(|i| i["type"] == "diff" && i["written"] == true)
        .context("missing committed diff")?;
    assert_eq!(diff["before"], BEFORE);
    assert_eq!(diff["after"], AFTER);
    assert_eq!(
        Path::new(diff["path"].as_str().context("diff path")?).canonicalize()?,
        work.join("ledger.txt").canonicalize()?
    );
    assert_eq!(fs::read_to_string(work.join("ledger.txt"))?, AFTER);
    assert_eq!(fs::read_to_string(source.join("ledger.txt"))?, BEFORE);
    let approval = items
        .iter()
        .find(|i| i["type"] == "permission")
        .context("missing permission")?;
    assert!(approval["request_key"].is_u64());
    assert_eq!(approval["tool_id"], "shell-B");
    assert_eq!(
        approval["options"],
        json!([{"id":"yes","label":"Once","intent":"allow_once"},{"id":"no","label":"Not now","intent":"reject_once"}])
    );
    assert!(items.iter().any(|i| i["type"] == "tool"
        && i["tool_id"] == approval["tool_id"]
        && i["arguments"]["command"] == "verify"));

    drop(live);
    let mut resumed = daemon.open(sub.clone()).await?;
    let snapshot = resumed.next().await?;
    assert_eq!(snapshot["type"], "conversation_snapshot");
    assert_eq!(snapshot["revision"], rev);
    assert_eq!(snapshot["items"], Value::Array(items));
    assert!(!snapshot.to_string().contains(SID));
    let states = daemon
        .call(json!({"type":"subscribe"}), "subscribed")
        .await?;
    assert_eq!(states["states"][0]["state"], "waiting_for_input");
    let busy = daemon
        .call(
            json!({"type":"prompt","session":session,"text":"interrupt"}),
            "error",
        )
        .await?;
    assert_eq!(busy["code"], "conflict");
    mode_isolation(&daemon, session, pane).await?;
    drop(resumed);
    let mut daemon = restart(daemon, dir.path()).await?;
    let inspect = json!({"type":"inspect","session":session});
    let restored = daemon.call(inspect.clone(), "session").await?;
    assert_eq!(restored["session"]["running"], false);
    assert_eq!(restored["session"]["panes"][0]["id"], pane);
    assert_eq!(restored["session"]["panes"][0]["mode"], "acp");
    assert!(restored["session"]["panes"][0]["agent"].is_null());
    assert_eq!(
        daemon
            .call(json!({"type":"subscribe"}), "subscribed")
            .await?["states"],
        json!([])
    );
    let mut controlled = sub;
    controlled["controls"] = json!(true);
    let mut saved_view = daemon.open(controlled.clone()).await?;
    let saved = saved_view.next().await?;
    assert_eq!(saved["type"], "conversation_snapshot");
    assert_eq!(saved["items"], snapshot["items"]);
    assert_eq!(saved["controls"]["turn"]["state"], "stopped");
    let old_key = saved["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "permission")
        .unwrap()["request_key"]
        .as_u64()
        .unwrap();
    daemon
        .call(
            json!({"type":"answer_permission","session":session,"pane":pane,"request_key":old_key,"option_id":"yes"}),
            "error",
        )
        .await?;
    assert!(!work.join("unexpected-input").try_exists()?);
    daemon
        .call(
            json!({"type":"respawn","session":session,"pane":pane}),
            "ok",
        )
        .await?;
    assert_eq!(saved_view.next().await?["type"], "ended");
    let fresh = daemon.call(controlled, "conversation_snapshot").await?;
    assert_eq!(fresh["session"], session);
    assert_eq!(fresh["pane"], pane);
    assert_eq!(fresh["items"], json!([]));
    assert_eq!(fresh["controls"]["turn"]["state"], "ready");
    assert!(
        fresh["controls"]["model"].is_null(),
        "unreported model invented"
    );
    let details = daemon.call(inspect.clone(), "session").await?;
    assert_eq!(details["session"]["running"], true);
    assert!(details["session"]["panes"][0].get("model").is_none());

    let mut states = daemon.open(json!({"type":"subscribe"})).await?;
    assert_eq!(states.next().await?["type"], "subscribed");
    daemon
        .call(
            json!({"type":"prompt","session":session,"text":CRASH}),
            "ok",
        )
        .await?;
    loop {
        let msg = states.next().await?;
        ensure!(
            msg["type"] == "agent_event",
            "unexpected state record: {msg}"
        );
        assert_eq!(msg["event"]["pane"], pane);
        if msg["event"]["state"] == "error" {
            break;
        }
    }
    while daemon.call(inspect.clone(), "session").await?["session"]["running"] != false {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    daemon
        .call(
            json!({"type":"prompt","session":session,"text":"not delivered"}),
            "error",
        )
        .await?;
    daemon
        .call(json!({"type":"kill","session":session}), "ok")
        .await?;
    daemon.process.kill().await?;
    Ok(())
}

fn main() -> Result<()> {
    const TESTS: &[&str] = &[
        "stdio_agent_over_daemon_socket",
        "interactive_controls_over_daemon_socket",
        "native_adapters_over_daemon_socket",
        #[cfg(unix)]
        "interactive_shell_launch_interception",
        "settling_transitions_over_daemon_socket",
        "settling_clock_and_worktree_guards",
        #[cfg(unix)]
        "settling_pull_requests_and_permissions",
    ];
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        #[cfg(unix)]
        Some("--launch-peer") => {
            return interception::peer(args.get(1).context("missing harness")?, &args[2..]);
        }
        Some("--native-peer") => return adapters::peer(args.get(1).context("missing adapter")?),
        Some("--acp-fixture") => return fixture(1),
        Some("--incompatible-fixture") => return fixture(99),
        Some("--interactive-acp") => {
            return interactive::run(
                args.iter().any(|a| a == "--fixed-model"),
                args.iter().any(|a| a == "--test-gates"),
            );
        }
        Some("--settlement-peer") => {
            return settlement::peer(args.get(1).context("missing settlement mode")?);
        }
        Some("--settlement-action") => settlement::print_and_wait(),
        #[cfg(unix)]
        Some("--settlement-gh") => return settlement::gh(Path::new(&args[1]), &args[2..]),
        Some("--pty-fixture") => loop {
            std::thread::park();
        },
        _ => (),
    }
    if args.iter().any(|a| a == "--list") {
        for name in TESTS {
            println!("{name}: test");
        }
        return Ok(());
    }
    if args.iter().any(|a| a == "--ignored") {
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for name in TESTS {
        if args
            .first()
            .is_some_and(|a| !a.starts_with('-') && !name.contains(a.as_str()))
        {
            continue;
        }
        rt.block_on(async {
            timeout(Duration::from_secs(20), async {
                match *name {
                    "stdio_agent_over_daemon_socket" => exercise().await,
                    "interactive_controls_over_daemon_socket" => controls::exercise().await,
                    "native_adapters_over_daemon_socket" => adapters::exercise().await,
                    #[cfg(unix)]
                    "interactive_shell_launch_interception" => interception::exercise().await,
                    "settling_transitions_over_daemon_socket" => settlement::transitions().await,
                    "settling_clock_and_worktree_guards" => settlement::clock_and_guards().await,
                    #[cfg(unix)]
                    "settling_pull_requests_and_permissions" => {
                        settlement::pr_and_permissions().await
                    }
                    _ => unreachable!(),
                }
            })
            .await
            .with_context(|| format!("{name} exceeded its deadline"))?
        })?;
        println!("test {name} ... ok");
    }
    Ok(())
}
