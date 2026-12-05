//! Manual macOS acceptance, using installed equipment, not a Cargo test.
//! cargo build -p astynomux-core --bin astynomux-core
//! cargo run -p astynomux-core --example omp_acp -- "$LLAMA_SERVER" "$MODEL_GGUF" "$(command -v omp)"
//! Reference equipment: omp 19.4.1, llama.cpp b12931 and Qwen2.5-3B-Instruct Q4_K_M.
//! No downloads, user provider configuration, credentials, or synthetic inference.
//! The driver observes only daemon socket records and the resulting workspace file.

#[path = "support/socket.rs"]
mod socket;

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use socket::{Daemon, Records};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const BEFORE: &str = "count=0\n";
const WRITE: &str = "Call write exactly once to replace receipt.txt with one line: count=9. Wait for the result. Then tell me in two short sentences what changed, without calling any other tools.";
const EXECUTE: &str = "Use the bash tool now to run this exact command: /bin/cp receipt.txt approved-copy.txt. Do not use the write tool or just describe the command.";

fn sandbox(base: &Path, profile: &str, exe: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p")
        .arg(profile)
        .arg(exe)
        .env_clear()
        .env("HOME", base.join("home"))
        .env("TMPDIR", base.join("tmp"))
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("SHELL", "/bin/bash")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(base)
        .stdin(Stdio::null());
    cmd
}

async fn clone_binary(from: &Path, to: &Path) -> Result<()> {
    // The reference equipment is on APFS. Clone, rather than read through the
    // operator's home inside the sandbox (omp alone is hundreds of megabytes).
    let status = Command::new("/bin/cp")
        .arg("-c")
        .arg(from.canonicalize()?)
        .arg(to)
        .status()
        .await?;
    ensure!(
        status.success(),
        "copy {from:?} to private proof directory: {status}"
    );
    Ok(())
}

async fn ready(port: u16) -> Result<()> {
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    s.write_all(b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut status = [0; 12];
    s.read_exact(&mut status).await?;
    ensure!(status.ends_with(b" 200"), "model not ready");
    Ok(())
}

async fn start_model(
    base: &Path,
    server: &Path,
    model: &Path,
    port: u16,
    key: &str,
) -> Result<Child> {
    let profile = format!(
        "(version 1)(allow default)(deny network*)(allow network-bind network-inbound (local ip \"localhost:{port}\"))"
    );
    let log = File::create(base.join("model.log"))?;
    let mut process = sandbox(base, &profile, server)
        .args([
            "--offline",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--no-webui",
            "--cors-origins",
            "localhost",
            "--alias",
            "local-qwen",
            "--ctx-size",
            "32768",
            "--parallel",
            "1",
            "--jinja",
            "--temp",
            "0",
            "--seed",
            "4242",
            "--model",
        ])
        .arg(model)
        .env("LLAMA_API_KEY", key)
        .stdout(log.try_clone()?)
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .context("launching real loopback model; see model.log")?;
    timeout(Duration::from_secs(90), async {
        loop {
            if let Some(status) = process.try_wait()? {
                bail!("model exited: {status}; see model.log");
            }
            if matches!(
                timeout(Duration::from_secs(1), ready(port)).await,
                Ok(Ok(()))
            ) {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("waiting for real inference server; see model.log")??;
    Ok(process)
}

async fn wait_state(states: &mut Records, wanted: &str) -> Result<()> {
    let mut working = false;
    loop {
        let msg = states.next().await?;
        println!("{msg}");
        let e = &msg["event"];
        ensure!(
            msg["type"] == "agent_event" && e["source"] == "acp",
            "unexpected agent record: {msg}"
        );
        let state = e["state"].as_str().context("missing state")?;
        if state == "working" {
            working = true;
            continue;
        }
        // On the first turn the initial ready event can arrive just after
        // subscribing. It isn't a permission arising from this prompt.
        if !working && state == "waiting_for_input" {
            continue;
        }
        ensure!(
            working && state == wanted,
            "expected working then {wanted}, observed {msg}; see daemon.log and conversation.jsonl"
        );
        return Ok(());
    }
}

async fn capture(mut live: Records, mut log: File, mut rev: u64) -> Result<usize> {
    let mut chunks = 0;
    let mut agent_messages = std::collections::HashSet::new();
    loop {
        let msg = live.next().await?;
        writeln!(log, "{msg}")?;
        if msg["type"] == "ended" {
            return Ok(chunks);
        }
        rev += 1;
        ensure!(
            msg["type"] == "conversation_update" && msg["revision"] == rev,
            "unexpected stream record: {msg}"
        );
        let change = &msg["change"];
        if change["type"] == "put" && change["item"]["role"] == "agent" {
            agent_messages.insert(change["item"]["id"].as_u64().context("agent message ID")?);
        } else if change["type"] == "append_text"
            && change["id"]
                .as_u64()
                .is_some_and(|id| agent_messages.contains(&id))
        {
            chunks += 1;
        }
    }
}

async fn observe(
    daemon: &Daemon,
    work: &Path,
    session: u64,
    pane: u64,
) -> Result<(tokio::task::JoinHandle<Result<usize>>, Value)> {
    let subscribe = json!({"type":"subscribe_conversation","session":session,"pane":pane});
    let mut live = daemon.open(subscribe.clone()).await?;
    let first = live.next().await?;
    ensure!(first["type"] == "conversation_snapshot", "{first}");
    let mut log = File::create(work.with_file_name("conversation.jsonl"))?;
    writeln!(log, "{first}")?;
    let task = tokio::spawn(capture(
        live,
        log,
        first["revision"].as_u64().context("snapshot revision")?,
    ));
    let mut states = daemon.open(json!({"type":"subscribe"})).await?;
    let initial = states.next().await?;
    ensure!(initial["type"] == "subscribed", "{initial}");
    daemon
        .call(
            json!({"type":"prompt","session":session,"text":WRITE}),
            "ok",
        )
        .await?;
    wait_state(&mut states, "done").await?;
    let complete = daemon
        .call(subscribe.clone(), "conversation_snapshot")
        .await?;
    println!("After write: {complete}");
    let items = complete["items"].as_array().context("missing transcript")?;
    ensure!(
        items
            .iter()
            .any(|i| i["role"] == "agent"
                && i["text"].as_str().is_some_and(|s| !s.trim().is_empty())),
        "model returned no agent text"
    );
    ensure!(
        items
            .iter()
            .any(|i| i["type"] == "tool" && i["name"] == "write" && i["status"] == "completed"),
        "no completed write tool"
    );
    let actual = fs::read_to_string(work.join("receipt.txt"))?;
    ensure!(actual.trim() == "count=9", "unexpected file: {actual:?}");
    ensure!(
        items.iter().any(|i| i["type"] == "diff"
            && i["before"] == BEFORE
            && i["after"] == actual
            && i["written"] == true),
        "no normalized committed diff matching the workspace"
    );

    daemon
        .call(
            json!({"type":"prompt","session":session,"text":EXECUTE}),
            "ok",
        )
        .await?;
    wait_state(&mut states, "waiting_for_input").await?;
    let pending = daemon.call(subscribe, "conversation_snapshot").await?;
    let items = pending["items"]
        .as_array()
        .context("missing transcript after approval")?;
    let approval = items
        .iter()
        .find(|i| i["type"] == "permission")
        .context("no normalized permission")?;
    let tool = items
        .iter()
        .find(|i| i["type"] == "tool" && i["tool_id"] == approval["tool_id"])
        .context("permission missing its tool")?;
    println!("Pending tool: {tool}\nUnanswered permission: {approval}");
    ensure!(
        tool["arguments"]["command"]
            .as_str()
            .is_some_and(|s| s.contains("approved-copy.txt")),
        "unexpected permission context"
    );
    ensure!(
        approval["options"]
            .as_array()
            .is_some_and(|o| o.iter().any(|i| i["intent"] == "reject_once")),
        "permission has no reject choice"
    );
    ensure!(
        !work.join("approved-copy.txt").try_exists()?,
        "command ran before any approval"
    );
    Ok((task, pending))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    ensure!(
        cfg!(target_os = "macos"),
        "this proof uses macOS Seatbelt; the daemon has no such requirement"
    );
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [server, model, omp] = args.as_slice() else {
        bail!("usage: omp_acp /path/to/llama-server /path/to/model.gguf /path/to/omp");
    };
    let server = server.canonicalize()?;
    let model = model.canonicalize()?;
    let me = std::env::current_exe()?;
    let core = me
        .parent()
        .and_then(Path::parent)
        .context("expected target/<profile>/examples")?
        .join("astynomux-core");
    let base = socket::private_dir("mux-acp-proof-")?.keep();
    println!("Private run evidence: {}", base.display());
    for subdir in ["home", "tmp", "workspace"] {
        fs::create_dir(base.join(subdir))?;
    }
    let work = base.join("workspace");
    fs::write(work.join("receipt.txt"), BEFORE)?;
    clone_binary(&core, &base.join("astynomux-core")).await?;
    clone_binary(omp, &base.join("omp")).await?;
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port();
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("getting private local key: {e}"))?;
    let key: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let mut model = start_model(&base, &server, &model, port, &key).await?;
    let profile = format!(
        "(version 1)(allow default)(deny file-read* file-write* (subpath \"/Users\"))(deny network-outbound (remote ip \"*:*\"))(allow network-outbound (remote ip \"localhost:{port}\"))"
    );
    let mut cmd = sandbox(&base, &profile, base.join("astynomux-core"));
    // Name the actual loopback model. A small output budget and one tool
    // per completion let omp execute the call before the model continues.
    let agent_dir = base.join("home/.omp/agent");
    fs::create_dir_all(&agent_dir)?;
    fs::write(
        agent_dir.join("models.yml"),
        serde_json::to_vec(&json!({"providers":{"receipt-model":{
            "api":"openai-completions","baseUrl":format!("http://127.0.0.1:{port}/v1"),
            "apiKey":"RECEIPT_MODEL_TOKEN","authHeader":true,
            "models":[{"id":"local-qwen","name":"Local Qwen2.5-3B-Instruct","reasoning":false,
                "input":["text"],"contextWindow":32768,"maxTokens":320,
                "compat":{"supportsDeveloperRole":false,"supportsStore":false,
                          "extraBody":{"parallel_tool_calls":false,"temperature":0,"seed":4242}}}]
        }}}))?,
    )?;
    let log = File::create(base.join("daemon.log"))?;
    cmd.env("PI_CODING_AGENT_DIR", agent_dir)
        .env("RECEIPT_MODEL_TOKEN", key)
        .env("DO_NOT_TRACK", "1")
        .env("DISABLE_TELEMETRY", "1")
        .stdout(log.try_clone()?)
        .stderr(log);
    let mut daemon = Daemon::start(&base, cmd).await?;
    // The `write` approval tier permits a normal write; an executable bash
    // call is gated by omp's session/acp-permission-gate.ts. No approvals are sent.
    let command = json!([
        base.join("omp"),
        "acp",
        "--model",
        "receipt-model/local-qwen",
        "--thinking",
        "off",
        "--offline",
        "--no-tools",
        "--tools",
        "write,bash",
        "--no-extensions",
        "--no-context-files",
        "--no-rules",
        "--no-skills",
        "--no-title",
        "--no-lsp",
        "--approval-mode",
        "write",
        "--system-prompt",
        "You are a warehouse receipt clerk. Call the requested tool once, wait for the tool result, then respond in plain text. Never simulate or repeat a tool call."
    ]);
    let created = daemon
        .call(
            json!({"type":"create_acp","name":"inventory","cwd":work,"command":command}),
            "created",
        )
        .await?;
    println!("Opened omp ACP session: {created}");
    let session = created["session"]["id"].as_u64().context("session id")?;
    let pane = created["session"]["pane"].as_u64().context("pane id")?;
    let result = timeout(
        Duration::from_secs(180),
        observe(&daemon, &work, session, pane),
    )
    .await;
    // Explicit teardown of the real permission-pending child, on failure too.
    daemon
        .call(json!({"type":"kill","session":session}), "ok")
        .await?;
    let (task, snapshot) =
        result.context("waiting for real omp turn; see evidence directory")??;
    fs::write(
        base.join("final-snapshot.json"),
        serde_json::to_vec_pretty(&snapshot)?,
    )?;
    let chunks = timeout(Duration::from_secs(10), task)
        .await
        .context("ending subscription")???;
    ensure!(chunks > 0, "no live text delta on an agent message");
    ensure!(
        !work.join("approved-copy.txt").exists(),
        "pending command ran at shutdown"
    );
    daemon.process.kill().await?;
    model.kill().await?;
    println!(
        "Observed {chunks} agent text appends, a completed tool and matching file diff, and an unanswered permission. Full stream: {}/conversation.jsonl",
        base.display()
    );
    Ok(())
}
