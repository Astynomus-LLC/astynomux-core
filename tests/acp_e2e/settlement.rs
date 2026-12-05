use super::*;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::time::sleep;

const DAY: u64 = 86_400_000;
const NO_TIMERS: &str = "[settling]\ninactivity_days=0\n";
const PROMPT: &str = "Keep running until explicitly released";

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

pub(super) fn peer(mode: &str) -> Result<()> {
    let mut input = Peer {
        input: io::stdin().lock().lines(),
    };
    let initialize = input.expect("initialize")?;
    send(json!({"id": initialize["id"], "result": {"protocolVersion":1,"agentCapabilities":{}}}))?;
    let new = input.expect("session/new")?;
    send(json!({"id":new["id"],"result":{"sessionId":SID}}))?;
    if mode == "approval" {
        send(
            json!({"id":"unanswered","method":"session/request_permission","params":{
                "sessionId":SID,"toolCall":{"toolCallId":"approval","title":"Approve local action"},
                "options":[{"optionId":"yes","name":"Once","kind":"allow_once"}]
            }}),
        )?;
    }
    // Any permission reply, cancel or new session RPC before this prompt breaks
    // the handshake. Its response proves the same peer processed the prompt.
    let turn = input.prompt(PROMPT)?;
    update(
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"original peer accepted prompt"}}),
    )?;
    if matches!(mode, "approval" | "finished") {
        send(json!({"id":turn,"result":{"stopReason":"end_turn"}}))?;
        if mode == "finished" {
            return Ok(());
        }
    }
    for message in input.input {
        anyhow::bail!("unexpected post-prompt ACP traffic: {}", message?);
    }
    Ok(())
}

pub(super) fn print_and_wait() -> ! {
    println!("settlement-kept-output");
    io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}

async fn launch(base: &Path, rules: &str, path: Option<&std::ffi::OsStr>) -> Result<Daemon> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_astynomux-core"));
    cmd.env("HOME", base)
        .env("USERPROFILE", base)
        .env_remove("ENV")
        .env_remove("BASH_ENV");
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    Daemon::start_with_config(base, cmd, rules).await
}

async fn stop(daemon: &mut Daemon) -> Result<()> {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process};
        let pid = Pid::from_raw(daemon.process.id().context("daemon exited early")? as i32)
            .context("invalid daemon pid")?;
        kill_process(pid, Signal::TERM)?;
        ensure!(
            daemon.process.wait().await?.success(),
            "daemon shutdown failed"
        );
    }
    #[cfg(windows)]
    daemon.process.kill().await?;
    Ok(())
}

async fn make_terminal(
    d: &Daemon,
    name: &str,
    repo: Option<&Path>,
    args: Vec<PathBuf>,
) -> Result<(u64, u64)> {
    let reply = d
        .call(
            json!({"type":"create","name":name,"repo":repo,"command":args}),
            "created",
        )
        .await?;
    Ok((
        reply["session"]["id"].as_u64().unwrap(),
        reply["session"]["pane"].as_u64().unwrap(),
    ))
}

async fn make_acp(d: &Daemon, name: &str, path: &Path, managed: bool, mode: &str) -> Result<u64> {
    let mut req = json!({"type":"create_acp","name":name,"command":[std::env::current_exe()?, "--settlement-peer",mode]});
    req[if managed { "repo" } else { "cwd" }] = json!(path);
    Ok(d.call(req, "created").await?["session"]["id"]
        .as_u64()
        .unwrap())
}

async fn inspect(d: &Daemon, id: u64) -> Result<Value> {
    Ok(d.call(json!({"type":"inspect","session":id}), "session")
        .await?["session"]
        .take())
}

async fn settle(d: &Daemon, id: u64, settled: bool) -> Result<()> {
    d.call(
        json!({"type":"set_settled","session":id,"settled":settled}),
        "ok",
    )
    .await?;
    Ok(())
}

async fn until(d: &Daemon, id: u64, predicate: impl Fn(&Value) -> bool) -> Result<Value> {
    timeout(Duration::from_secs(12), async {
        loop {
            let state = inspect(d, id).await?;
            if predicate(&state) {
                return Ok(state);
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .with_context(|| format!("waiting for settlement state of {id}"))?
}

fn settled(state: &Value) -> bool {
    state["settlement"]["settled_at_ms"].is_u64()
}

async fn attach_text(d: &Daemon, id: u64, marker: &str) -> Result<()> {
    let mut cursor = d.open(json!({"type":"attach","session":id})).await?;
    timeout(Duration::from_secs(3), async {
        loop {
            let row = cursor.next().await?;
            ensure!(row["type"] == "frame", "unexpected frame: {row}");
            if row.to_string().contains(marker) {
                return Ok(());
            }
        }
    })
    .await
    .with_context(|| format!("terminal output lost: {marker}"))?
}

pub(super) async fn transitions() -> Result<()> {
    let dir = socket::private_dir("settle-")?;
    let base = dir.path();
    let mut d = launch(base, NO_TIMERS, None).await?;
    let cmd = vec![std::env::current_exe()?, "--settlement-action".into()];
    let (id, pane) = make_terminal(&d, "action", None, cmd).await?;
    attach_text(&d, id, "settlement-kept-output").await?;
    d.call(
        json!({"type":"set_stop_on_settle","session":id,"pane":pane,"enabled":true}),
        "ok",
    )
    .await?;
    d.call(
        json!({"type":"set_pinned","session":id,"pinned":true}),
        "ok",
    )
    .await?;
    settle(&d, id, true).await?;
    let state = inspect(&d, id).await?;
    assert!(settled(&state) && state["settlement"]["pinned"] == false && state["running"] == false);
    attach_text(&d, id, "settlement-kept-output").await?;
    let first = state["settlement"]["undo"]["token"].as_u64().unwrap();
    d.call(
        json!({"type":"undo_settlement","session":id,"token":first}),
        "ok",
    )
    .await?;
    let state = inspect(&d, id).await?;
    assert!(!settled(&state) && state["settlement"]["pinned"] == true && state["running"] == false);
    settle(&d, id, true).await?;
    d.call(
        json!({"type":"send_message","from":id,"to":id,"text":"Wake and check the output"}),
        "sent",
    )
    .await?;
    let wake = inspect(&d, id).await?;
    assert!(!settled(&wake) && wake["settlement"]["reactivated_at_ms"].is_u64());
    let undo = wake["settlement"]["undo"]["token"].as_u64().unwrap();
    d.call(
        json!({"type":"undo_settlement","session":id,"token":undo}),
        "ok",
    )
    .await?;
    assert!(settled(&inspect(&d, id).await?));

    #[cfg(unix)]
    {
        let (shell, _) = make_terminal(
            &d,
            "idle-shell",
            None,
            vec!["/bin/bash".into(), "--noprofile".into(), "--norc".into()],
        )
        .await?;
        d.call(json!({"type":"input","session":shell,"input":{"type":"text","text":"printf 'idle-%s\\n' retained\r"}}), "ok").await?;
        attach_text(&d, shell, "idle-retained").await?;
        timeout(Duration::from_secs(3), async {
            loop {
                settle(&d, shell, true).await?;
                if inspect(&d, shell).await?["running"] == false {
                    return Ok::<_, anyhow::Error>(());
                }
                // A frame with the printf output can arrive before the next prompt.
                settle(&d, shell, false).await?;
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("idle shell did not stop")??;
        attach_text(&d, shell, "idle-retained").await?;
    }
    stop(&mut d).await?;
    let d = launch(base, NO_TIMERS, None).await?;
    assert!(settled(&inspect(&d, id).await?));
    attach_text(&d, id, "settlement-kept-output").await?;
    println!(
        "settled, unpinned, stopped action, retained output, woke on mail, undid wake, and restored settled state"
    );
    Ok(())
}

#[cfg(unix)]
fn install_gh(base: &Path) -> Result<std::ffi::OsString> {
    use std::os::unix::fs::PermissionsExt;
    let cmd = base.join("gh");
    let quote = |p: &Path| format!("'{}'", p.to_str().unwrap().replace('\'', "'\\''"));
    fs::write(
        &cmd,
        format!(
            "#!/bin/sh\nexec {} --settlement-gh {} \"$@\"\n",
            quote(&std::env::current_exe()?),
            quote(base)
        ),
    )?;
    fs::set_permissions(&cmd, fs::Permissions::from_mode(0o700))?;
    let paths = std::env::var_os("PATH").unwrap_or_default();
    Ok(std::env::join_paths(
        std::iter::once(base.to_path_buf()).chain(std::env::split_paths(&paths)),
    )?)
}

#[cfg(unix)]
pub(super) fn gh(base: &Path, args: &[String]) -> Result<()> {
    let [api, hostname, host, method, get, endpoint] = args else {
        anyhow::bail!("unexpected gh arguments: {args:?}")
    };
    ensure!(
        api == "api"
            && hostname == "--hostname"
            && host == "github.com"
            && method == "--method"
            && get == "GET"
    );
    let number: u64 = endpoint
        .strip_prefix("repos/fixture/repo/pulls/")
        .context("unexpected PR endpoint")?
        .parse()?;
    let decision = fs::read_to_string(base.join(format!("pr-{number}")))?;
    let terminal = (decision != "open").then(|| {
        chrono::DateTime::from_timestamp_millis(epoch_ms() as i64)
            .unwrap()
            .to_rfc3339()
    });
    let merged = if decision == "merged" {
        terminal.as_ref()
    } else {
        None
    };
    println!(
        "{}",
        json!({
            "number":number, "base":{"repo":{"full_name":"fixture/repo"}},
            "state":if terminal.is_some() { "closed" } else { "open" },
            "closed_at":terminal,"merged_at":merged,
        })
    );
    fs::write(base.join(format!("observed-{number}")), decision)?;
    Ok(())
}

#[cfg(unix)]
async fn link(d: &Daemon, id: u64, number: u64) -> Result<()> {
    d.call(json!({"type":"link_pull_request","session":id,"link":{"repository":"fixture/repo","number":number}}), "ok").await?;
    Ok(())
}

#[cfg(unix)]
async fn wait_observed(base: &Path, number: u64, decision: &str) -> Result<()> {
    timeout(Duration::from_secs(6), async {
        while fs::read_to_string(base.join(format!("observed-{number}")))
            .as_deref()
            .ok()
            != Some(decision)
        {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("the daemon never queried that exact GitHub PR")
}

#[cfg(unix)]
async fn git(repo: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(unix)]
pub(super) async fn pr_and_permissions() -> Result<()> {
    let dir = socket::private_dir("settle-pr-")?;
    let base = dir.path();
    let repo = base.join("repo");
    seed_repo(&repo).await?;
    let path = install_gh(base)?;
    let d = launch(base, NO_TIMERS, Some(&path)).await?;
    let approval = make_acp(&d, "approval", &repo, true, "approval").await?;
    let working = make_acp(&d, "working", &repo, true, "running").await?;
    let optout = make_acp(&d, "optout", &repo, true, "running").await?;
    let (clean, _) = make_terminal(
        &d,
        "merged",
        Some(&repo),
        vec!["/bin/echo".into(), "settlement-kept-output".into()],
    )
    .await?;
    let (closed, _) =
        make_terminal(&d, "closed", Some(&repo), vec!["/usr/bin/true".into()]).await?;
    let mut conv = d
        .open(json!({"type":"subscribe_conversation","session":approval,"controls":true}))
        .await?;
    let mut record = conv.next().await?;
    while record["controls"]["turn"]["state"] != "awaiting_permission" {
        record = conv.next().await?;
    }
    let key = record["controls"]["permission_keys"][0].as_u64().unwrap();
    d.call(
        json!({"type":"prompt","session":working,"text":PROMPT}),
        "ok",
    )
    .await?;
    d.call(
        json!({"type":"set_auto_settle_disabled","session":optout,"disabled":true}),
        "ok",
    )
    .await?;
    for (id, pr) in [(approval, 1), (working, 2), (optout, 3), (clean, 4)] {
        fs::write(
            base.join(format!("pr-{pr}")),
            if pr == 4 { "open" } else { "merged" },
        )?;
        link(&d, id, pr).await?;
        wait_observed(base, pr, if pr == 4 { "open" } else { "merged" }).await?;
    }
    assert!(!settled(&inspect(&d, clean).await?));
    fs::write(base.join("pr-4"), "merged")?;
    fs::write(base.join("pr-5"), "closed")?;
    link(&d, closed, 5).await?; // new link wakes the existing PR watcher promptly
    wait_observed(base, 4, "merged").await?;
    let clean_state = until(&d, clean, settled).await?;
    let clean_tree = PathBuf::from(clean_state["worktree"].as_str().unwrap());
    assert!(clean_tree.is_dir(), "cleanup must allow the undo window");
    until(&d, closed, settled).await?;
    for blocked in [approval, working, optout] {
        assert!(!settled(&inspect(&d, blocked).await?));
    }
    settle(&d, approval, true).await?;
    let rejected = d.call(json!({"type":"answer_permission","session":approval,"request_key":key,"option_id":"yes"}), "error").await?;
    assert_eq!(rejected["code"], "conflict");
    let after = d
        .call(
            json!({"type":"subscribe_conversation","session":approval,"controls":true}),
            "conversation_snapshot",
        )
        .await?;
    assert_eq!(after["controls"]["permission_keys"], json!([]));
    assert!(
        after["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "permission" && item["outcome"].is_null())
    );
    d.call(
        json!({"type":"prompt","session":approval,"text":PROMPT}),
        "ok",
    )
    .await?;
    assert!(!settled(&inspect(&d, approval).await?));
    loop {
        let event = conv.next().await?;
        if event.to_string().contains("original peer accepted prompt") {
            break;
        }
    }
    let cleaned = until(&d, clean, |state| state["worktree"].is_null()).await?;
    assert_eq!(cleaned["branch"], "merged");
    assert!(!clean_tree.exists());
    git(&repo, &["show-ref", "--verify", "refs/heads/merged"]).await?;
    attach_text(&d, clean, "settlement-kept-output").await?;
    let expired = clean_state["settlement"]["undo"]["token"].as_u64().unwrap();
    let stale = d
        .call(
            json!({"type":"undo_settlement","session":clean,"token":expired}),
            "error",
        )
        .await?;
    assert_eq!(stale["code"], "conflict");
    assert!(inspect(&d, closed).await?["worktree"].as_str().is_some());
    assert!(inspect(&d, approval).await?["worktree"].as_str().is_some());
    println!(
        "observed PR open → merged: daemon settled session, kept checkout during Undo, then removed checkout; branch and output remained"
    );
    println!(
        "closed PR settled without cleanup; running, pending and opted-out sessions stayed active; stale approval rejected and original ACP peer accepted a new prompt"
    );
    Ok(())
}

pub(super) async fn clock_and_guards() -> Result<()> {
    let dir = socket::private_dir("settle-clock-")?;
    let base = dir.path();
    let repo = base.join("repo");
    seed_repo(&repo).await?;
    let mut d = launch(base, NO_TIMERS, None).await?;
    let retired = vec![std::env::current_exe()?, "--settlement-action".into()];
    let (inactive, _) = make_terminal(&d, "inactive", None, retired.clone()).await?;
    let (pinned, _) = make_terminal(&d, "pinned", Some(&repo), retired.clone()).await?;
    let (dirty, _) = make_terminal(&d, "dirty", Some(&repo), retired.clone()).await?;
    let (untracked, _) = make_terminal(&d, "untracked", Some(&repo), retired.clone()).await?;
    let (wrong, _) = make_terminal(&d, "wrong-head", Some(&repo), retired.clone()).await?;
    let (shared, _) = make_terminal(&d, "shared", Some(&repo), retired.clone()).await?;
    let cleanup = make_acp(&d, "old-settled", &repo, true, "finished").await?;
    d.call(
        json!({"type":"prompt","session":cleanup,"text":PROMPT}),
        "ok",
    )
    .await?;
    until(&d, cleanup, |state| state["running"] == false).await?;
    let (recent, _) = make_terminal(&d, "recent-settled", Some(&repo), retired.clone()).await?;
    let (active, _) = make_terminal(&d, "active", Some(&repo), retired.clone()).await?;
    let tree = |name| base.join("data/worktrees").join(name);
    d.call(
        json!({"type":"set_pinned","session":pinned,"pinned":true}),
        "ok",
    )
    .await?;
    for id in [dirty, untracked, wrong, shared, cleanup, recent, active] {
        settle(&d, id, true).await?;
    }
    fs::write(tree("untracked").join("untracked"), b"keep it")?;
    fs::write(
        tree("dirty").join("ledger.txt"),
        b"edited but not committed",
    )?;
    #[cfg(unix)]
    git(&tree("wrong-head"), &["checkout", "--detach"]).await?;
    // Age the real checkpoint while the daemon is stopped. The live code must
    // make the decisions at its normal one-second cadence after restart.
    stop(&mut d).await?;
    let state = base.join("data/state.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&state)?)?;
    let now = epoch_ms();
    for session in saved["sessions"].as_array_mut().unwrap() {
        let id = session["id"].as_u64().unwrap();
        if [inactive, pinned].contains(&id) {
            session["created_at_ms"] = json!(now - 2 * DAY);
        } else if [dirty, untracked, wrong, shared, cleanup].contains(&id) {
            session["settlement"]["settled_at_ms"] = json!(now - 3 * DAY);
        }
    }
    // Wrong-HEAD, active and provider-in-tree need protection to be established
    // before the cleanup policy is enabled on the restarted daemon.
    fs::write(&state, serde_json::to_vec(&saved)?)?;
    let d = launch(base, NO_TIMERS, None).await?;
    let _provider = make_acp(&d, "live-provider", &tree("shared"), false, "running").await?;
    d.call(json!({"type":"respawn","session":active}), "ok")
        .await?;
    settle(&d, active, true).await?;
    // Give the running worktree an immediately eligible policy as well: its new
    // timestamp cannot satisfy the two-day rule, so the zero-day pass below
    // runs after the aged rule proves it distinguishes recent from old.
    let rules = json!({"inactivity_days":1,"cleanup_after_days":2,"cleanup_merged_pr":false});
    d.call(json!({"type":"set_settling_rules","rules":rules}), "ok")
        .await?;
    until(&d, inactive, settled).await?;
    until(&d, cleanup, |state| state["worktree"].is_null()).await?;
    assert!(!tree("old-settled").exists());
    let saved_conversation = d
        .call(
            json!({"type":"subscribe_conversation","session":cleanup}),
            "conversation_snapshot",
        )
        .await?;
    assert!(
        saved_conversation["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item["role"] == "agent" && item["text"] == "original peer accepted prompt"
            })
    );
    assert!(tree("recent-settled").is_dir());
    assert!(tree("dirty").is_dir() && tree("shared").is_dir());
    assert_eq!(fs::read(tree("untracked").join("untracked"))?, b"keep it");
    assert_eq!(
        fs::read(tree("dirty").join("ledger.txt"))?,
        b"edited but not committed"
    );
    assert!(tree("pinned").is_dir() && !settled(&inspect(&d, pinned).await?));
    #[cfg(unix)]
    {
        assert!(tree("wrong-head").is_dir());
        git(&repo, &["show-ref", "--verify", "refs/heads/old-settled"]).await?;
    }
    d.call(json!({"type":"set_settling_rules","rules":{"inactivity_days":1,"cleanup_after_days":0,"cleanup_merged_pr":false}}), "ok").await?;
    until(&d, recent, |state| state["worktree"].is_null()).await?;
    let running = inspect(&d, active).await?;
    assert!(settled(&running) && running["running"] == true && tree("active").is_dir());
    assert!(
        tree("shared").is_dir(),
        "live provider's workspace was removed"
    );
    println!(
        "inactivity and settled age honored; dirty, live terminal, live provider, wrong HEAD and pinned active worktrees were kept"
    );
    Ok(())
}
