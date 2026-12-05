//! Manual macOS acceptance against the installed standalone omp 19.4.3, without a GUI.
//! cargo build -p astynomux-core --bin astynomux-core
//! cargo run -p astynomux-core --example omp_tsp -- "$(command -v omp)"
//! Both real PTYs run the same executable, model config and argv. The only difference is `create.tsp`.

#[path = "support/socket.rs"]
mod socket;

use std::{fs, path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use socket::{Daemon, Records};
use tokio::{process::Command, time::timeout};

const WAIT: Duration = Duration::from_secs(30);
const ALPHA: &str = "smoke/alpha";
const BETA: &str = "smoke/beta";

// Same private, no-keychain catalog as omp's test/tern-interactions.test.ts. The
// provider is never called: no prompt is submitted, no server runs, and Seatbelt
// denies outbound IP even to loopback (the daemon socket is AF_UNIX).
fn sandbox(base: &Path, exe: &str) -> Command {
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.args(["-p", "(version 1)(allow default)(deny file-read* file-write* (subpath \"/Users\"))(deny network-outbound (remote ip \"*:*\"))"])
        .arg(base.join(exe))
        .env_clear()
        .env("HOME", base.join("home"))
        .env("TMPDIR", base.join("tmp"))
        .env("PI_CODING_AGENT_DIR", base.join("agent"))
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("SHELL", "/bin/sh")
        .env("LANG", "en_US.UTF-8")
        .env("OMP_SKIP_SETUP", "1")
        .env("PI_TEST_RUNTIME", "1")
        .env("DO_NOT_TRACK", "1")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(base)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn prepare(base: &Path, omp: &Path) -> Result<()> {
    for dir in ["home", "tmp", "agent"] {
        fs::create_dir(base.join(dir))?;
    }
    let me = std::env::current_exe()?;
    let core = me
        .parent()
        .and_then(Path::parent)
        .context("expected target/<profile>/examples")?
        .join("astynomux-core");
    for (from, name) in [(core.as_path(), "astynomux-core"), (omp, "omp")] {
        // APFS clone: sandboxed processes need not traverse the operator's home.
        let copied = std::process::Command::new("/bin/cp")
            .arg("-c")
            .arg(from.canonicalize()?)
            .arg(base.join(name))
            .status()?;
        ensure!(
            copied.success(),
            "cloning {from:?} for the sandbox: {copied}"
        );
    }
    let models = ["alpha", "beta"].map(|id| {
        json!({"id":id,"name":format!("Smoke {id}"),"reasoning":true,
        "input":["text"],"contextWindow":32768,"maxTokens":4096})
    });
    fs::write(
        base.join("agent/models.yml"),
        serde_json::to_vec(&json!({"providers":{"smoke":{
            "api":"openai-completions","baseUrl":"http://127.0.0.1:1/v1","apiKey":"unused","models":models
        }}}))?,
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
struct Pane {
    session: u64,
    pane: u64,
}

impl Pane {
    fn request(self, ty: &str) -> Value {
        json!({"type":ty,"session":self.session,"pane":self.pane})
    }

    async fn create(d: &Daemon, omp: &Path, tsp: bool, owned: &mut Vec<u64>) -> Result<Self> {
        let mut req = json!({"type":"create","name":if tsp { "native" } else { "plain" },"cols":132,"rows":48,
            "command":[omp,"--no-session","--offline","--no-extensions","--no-context-files","--no-skills","--no-rules",
                "--no-lsp","--no-title","--no-tools","--model",ALPHA,"--models","smoke/alpha,smoke/beta","--thinking","high"]});
        if tsp {
            req["tsp"] = json!(true);
        }
        let reply = d.call(req, "created").await?;
        let session = reply["session"]["id"].as_u64().context("session id")?;
        owned.push(session);
        Ok(Self {
            session,
            pane: reply["session"]["pane"].as_u64().context("pane id")?,
        })
    }

    async fn input(self, d: &Daemon, input: Value) -> Result<()> {
        let mut req = self.request("input");
        req["input"] = input;
        d.call(req, "ok").await?;
        Ok(())
    }

    async fn gesture(self, d: &Daemon, tree: &Value, node: &Value, input: Value) -> Result<()> {
        let mut req = self.request("tree_input");
        req["tree_id"] = json!(tree["id"].as_u64().context("tree id")?);
        req["node"] = json!(node["id"].as_u64().context("node id")?);
        req["input"] = input;
        d.call(req, "ok").await?;
        Ok(())
    }
}

struct Trees<'a> {
    daemon: &'a Daemon,
    pane: Pane,
    stream: Records,
    patches: u64,
}

impl Trees<'_> {
    // Keep the original subscription to see transitions. On patch, inspect a
    // fresh public snapshot rather than reimplement a tree renderer in this driver.
    async fn until(&mut self, stage: &str, ready: impl Fn(&Value) -> bool) -> Result<Value> {
        let mut last = Value::Null;
        timeout(WAIT, async {
            loop {
                let mut r = self.stream.next().await?;
                ensure!(
                    r["session"] == self.pane.session && r["pane"] == self.pane.pane,
                    "wrong pane: {r}"
                );
                last = match (r["type"].as_str(), r["change"]["type"].as_str()) {
                    (Some("tree_snapshot"), _) => r["tree"].take(),
                    (Some("tree_update"), Some("show")) => r["change"]["tree"].take(),
                    (Some("tree_update"), Some("rows")) => Value::Null,
                    (Some("tree_update"), Some("patch")) => {
                        self.patches += 1;
                        self.daemon
                            .call(self.pane.request("subscribe_tree"), "tree_snapshot")
                            .await?["tree"]
                            .take()
                    }
                    _ => bail!("unexpected tree record: {r}"),
                };
                if ready(&last) {
                    return Ok(std::mem::take(&mut last));
                }
            }
        })
        .await
        .with_context(|| {
            format!(
                "waiting for {stage}; last mode={}, nodes={}, model={:?}, picker={}",
                last["mode"],
                nodes(&last).count(),
                chip(&last).map(|(_, s)| s),
                picker(&last).is_some()
            )
        })?
    }
}

fn nodes(t: &Value) -> impl Iterator<Item = &Value> {
    t["nodes"].as_object().into_iter().flat_map(|m| m.values())
}

fn chip(t: &Value) -> Option<(&Value, String)> {
    let node = nodes(t).find(|n| n["purpose"] == "model_chip" && n["click"] == "status.model")?;
    let name = node["children"]
        .as_array()?
        .iter()
        .filter_map(|id| t["nodes"].get(id.as_u64()?.to_string()))
        .find(|n| n["kind"] == "text")?;
    let label = name["text"].as_str().map(str::to_owned).or_else(|| {
        Some(
            name["spans"]
                .as_array()?
                .iter()
                .filter_map(|s| s["text"].as_str())
                .collect(),
        )
    })?;
    Some((node, label))
}

fn editor(t: &Value, draft: &str) -> bool {
    nodes(t).any(|n| n["kind"] == "editor" && n["text"] == draft)
}

fn picker(t: &Value) -> Option<&Value> {
    nodes(t).find(|n| n["kind"] == "picker" && n["picker"]["items"].get(BETA).is_some())
}

async fn rows(stream: &mut Records, in_picker: bool, wanted: &[&str]) -> Result<String> {
    let mut last = String::new();
    timeout(WAIT, async {
        loop {
            let r = stream.next().await?;
            ensure!(r["type"] == "frame", "unexpected row record: {r}");
            last.clear();
            for row in r["frame"]["screen"].as_array().context("frame screen")? {
                // All compared strings are ASCII, and fit on one physical row.
                last.push_str(row["chars"].as_str().unwrap_or_default());
                last.push('\n');
            }
            if last.contains("Session-only switch") == in_picker
                && wanted.iter().all(|&s| last.contains(s))
            {
                return Ok(std::mem::take(&mut last));
            }
        }
    })
    .await
    .with_context(|| format!("waiting for plain rows {wanted:?}; last screen:\n{last}"))?
}

async fn prove(d: &Daemon, omp: &Path, owned: &mut Vec<u64>) -> Result<()> {
    let native = Pane::create(d, omp, true, owned).await?;
    let mut trees = Trees {
        daemon: d,
        pane: native,
        stream: d.open(native.request("subscribe_tree")).await?,
        patches: 0,
    };
    let t = trees
        .until("initial clickable model chip", |t| {
            chip(t).is_some_and(|(_, s)| s == "Smoke alpha")
        })
        .await?;
    let (_, initial) = chip(&t).unwrap();
    let initial_nodes = nodes(&t).count();
    let mut state = d.open(json!({"type":"subscribe"})).await?;
    timeout(WAIT, async {
        let ready = |e: &Value| {
            e["session"] == native.session
                && e["pane"] == native.pane
                && e["state"] == "waiting_for_input"
                && e["source"] == "tsp"
                && e["confidence"] == "high"
        };
        loop {
            let r = state.next().await?;
            if r["states"]
                .as_array()
                .is_some_and(|states| states.iter().any(ready))
                || ready(&r["event"])
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await
    .context("waiting for live omp composer state")??;

    let plain = Pane::create(d, omp, false, owned).await?;
    let mut frames = d.open(plain.request("attach")).await?;
    rows(&mut frames, false, &[&initial]).await?;
    let snapshot = d
        .call(plain.request("subscribe_tree"), "tree_snapshot")
        .await?;
    ensure!(
        snapshot.get("tree") == Some(&Value::Null),
        "ordinary create negotiated a tree"
    );
    println!(
        "Initial model: native clickable chip = plain status row = {initial:?}; {initial_nodes} retained nodes; state = waiting_for_input (tsp/high); plain tree = null"
    );

    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("draft nonce: {e}"))?;
    let draft = format!("unsent-{:016x}", u64::from_be_bytes(nonce));
    let typed = format!("{draft}!");
    native.input(d, json!({"type":"text","text":typed})).await?;
    trees
        .until("exact, nonduplicated draft", |t| editor(t, &typed))
        .await?;
    native
        .input(d, json!({"type":"key","key":"backspace"}))
        .await?;
    let mut t = trees
        .until("one backspace and clickable chip", |t| {
            editor(t, &draft) && chip(t).is_some()
        })
        .await?;
    let original = t["id"].clone();
    let start = draft.encode_utf16().count();
    let mut len = start;
    // pi-tui's reconciler shares the high surrogate between these two
    // scalars. A host that rejects the legal splice will reopen this tree.
    for suffix in ["\u{1f600}", "\u{1f603}", ""] {
        let field = nodes(&t)
            .find(|n| n["kind"] == "editor")
            .context("live editor")?;
        let cursor = start + suffix.encode_utf16().count();
        native.gesture(d,&t,field,json!({"type":"edit","from":start,"to":len,"text":suffix,"cursor":cursor,"len":len})).await?;
        let wanted = format!("{draft}{suffix}");
        t = trees
            .until("semantic UTF-16 edit", |t| editor(t, &wanted))
            .await?;
        ensure!(
            t["id"] == original,
            "valid text splice forced a new surface"
        );
        len = cursor;
    }
    println!(
        "Semantic editor edits replaced two supplementary characters sharing a UTF-16 surrogate, then restored the exact draft; surface ID unchanged."
    );
    native
        .gesture(d, &t, chip(&t).unwrap().0, json!({"type":"click"}))
        .await?;

    let t = trees
        .until("model picker with both real choices", |t| {
            picker(t).is_some_and(|n| {
                n["picker"]["selected"] == ALPHA && n["picker"]["items"].get(ALPHA).is_some()
            })
        })
        .await?;
    let p = picker(&t).unwrap();
    let choices = &p["picker"];
    ensure!(
        choices["current"]
            .as_array()
            .context("current model")?
            .iter()
            .any(|id| id == ALPHA),
        "wrong current model"
    );
    let labels = [ALPHA, BETA].map(|id| choices["items"][id]["label"].as_str().unwrap_or_default());
    ensure!(
        labels == ["Smoke alpha", "Smoke beta"],
        "unexpected offered labels {labels:?}"
    );
    let other = choices["items"][BETA]["id"]
        .as_str()
        .context("alternative item id")?;
    ensure!(
        other == BETA
            && choices["order"]
                .as_array()
                .context("visible choices")?
                .iter()
                .any(|id| id == other),
        "alternative is not offered"
    );

    // Independent row reference: alt+p is omp's app.model.selectTemporary.
    // Rows name entries by selector, and the selected item's detail by model name.
    plain
        .input(d, json!({"type":"bytes","bytes":[27,112]}))
        .await?;
    rows(&mut frames, true, &[ALPHA, other, labels[0]]).await?;
    plain.input(d, json!({"type":"text","text":other})).await?;
    rows(&mut frames, true, &[other, labels[1]]).await?;
    println!(
        "Click opened model picker. Native item IDs/labels matched ordinary picker rows/details: {ALPHA} = {:?}, {other} = {:?}",
        labels[0], labels[1]
    );

    native
        .gesture(d, &t, p, json!({"type":"select","item":other}))
        .await?;
    let selected = trees
        .until("semantic selection moved to alternative", |t| {
            picker(t).is_some_and(|p| p["picker"]["selected"] == other)
        })
        .await?;
    let p = picker(&selected).unwrap();
    native
        .gesture(d, &selected, p, json!({"type":"activate","item":other}))
        .await?;
    let final_tree = trees
        .until("closed picker, changed chip and preserved draft", |t| {
            picker(t).is_none() && editor(t, &draft) && chip(t).is_some_and(|(_, s)| s == labels[1])
        })
        .await?;
    let (_, final_model) = chip(&final_tree).unwrap();
    ensure!(trees.patches > 0, "never saw a live tree patch");
    // Enter is sent to the *plain model picker*, never to a composer/draft.
    plain.input(d, json!({"type":"key","key":"enter"})).await?;
    rows(&mut frames, false, &[&final_model]).await?;
    plain.input(d, json!({"type":"text","text":draft})).await?;
    let screen = rows(&mut frames, false, &[&final_model, &draft]).await?;
    ensure!(
        screen.matches(draft.as_str()).count() == 1,
        "duplicated ordinary draft"
    );
    println!(
        "Select + activate changed the model to {final_model:?} on both interfaces. One raw text + one Backspace left the exact native draft {draft:?} across the switch; live patch observed. The ordinary frame shows the matching unsent draft exactly once."
    );

    let reply = d.call(json!({"type":"create","name":"no-tsp","tsp":true,"command":["/bin/sh","-c",
        "printf 'rows-only ready\\n'; IFS= read -r s; printf 'child received <%s>\\n' \"$s\"; read -r s"]}), "created").await?;
    let session = reply["session"]["id"].as_u64().context("shell session")?;
    owned.push(session);
    let shell = Pane {
        session,
        pane: reply["session"]["pane"].as_u64().context("shell pane")?,
    };
    let mut frames = d.open(shell.request("attach")).await?;
    rows(&mut frames, false, &["rows-only ready"]).await?;
    shell
        .input(d, json!({"type":"text","text":"plain-key"}))
        .await?;
    shell.input(d, json!({"type":"key","key":"enter"})).await?;
    rows(&mut frames, false, &["child received <plain-key>"]).await?;
    let snapshot = d
        .call(shell.request("subscribe_tree"), "tree_snapshot")
        .await?;
    ensure!(
        snapshot["revision"] == 0 && snapshot.get("tree") == Some(&Value::Null),
        "shell switched away from rows"
    );
    println!(
        "Non-TSP /bin/sh with negotiation enabled: attach showed `child received <plain-key>`; tree = null, revision 0. Native stream delivered {} patch updates during the comparison.",
        trees.patches
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    ensure!(
        cfg!(target_os = "macos"),
        "manual proof requires macOS Seatbelt and APFS"
    );
    let mut args = std::env::args_os().skip(1);
    let omp = args
        .next()
        .context("usage: omp_tsp /path/to/standalone/omp")?;
    ensure!(args.next().is_none(), "expected only the omp executable");
    let dir = socket::private_dir("mux-tsp-")?;
    let base = dir.path();
    prepare(base, Path::new(&omp))?;
    let version = timeout(WAIT, sandbox(base, "omp").arg("--version").output()).await??;
    let version_text = String::from_utf8(version.stdout)?;
    ensure!(
        version.status.success() && version_text.trim() == "omp/19.4.3",
        "expected omp/19.4.3, got {version_text:?}: {}",
        String::from_utf8_lossy(&version.stderr)
    );
    println!("Equipment: {}", version_text.trim());
    let mut daemon = Daemon::start(base, sandbox(base, "astynomux-core")).await?;
    let mut owned = Vec::new();
    let proof = timeout(
        Duration::from_secs(120),
        prove(&daemon, &base.join("omp"), &mut owned),
    )
    .await;
    // End all created children even when an assertion or deadline failed. A
    // dropped daemon handle kills the daemon, and TempDir removes the sandbox.
    let mut cleanup = Ok(());
    for session in owned {
        let result = timeout(
            WAIT,
            daemon.call(json!({"type":"kill","session":session}), "ok"),
        )
        .await;
        cleanup = cleanup.and(
            result
                .context("session kill timeout")
                .and_then(|r| r.map(|_| ())),
        );
    }
    daemon.process.kill().await?;
    proof.context("overall proof timeout")??;
    cleanup
}
