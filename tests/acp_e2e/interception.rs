//! Run `cargo test -p astynomux-core --test acp_e2e interactive_shell_launch_interception`.
//! Actual daemon, Bash, slave PTYs, local socket, native translators and TSP host;
//! deterministic local executables stand in for the five vendor programs.
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::time::timeout;

use super::socket::{Daemon, Records, private_dir};
use super::{AFTER, BEFORE, CRASH, FIRST, adapters, fixture};

fn tsp_reply(input: &mut impl BufRead, verb: char) -> Result<Value> {
    let mut record = Vec::new();
    input.read_until(b'\\', &mut record)?;
    let body = record
        .strip_prefix(format!("\x1b_tsp;{verb};").as_bytes())
        .and_then(|r| r.strip_suffix(b"\x1b\\"))
        .context("invalid TSP reply")?;
    Ok(serde_json::from_slice(body)?)
}

fn omp_peer() -> Result<()> {
    let saved = std::process::Command::new("stty")
        .arg("-g")
        .stdin(std::process::Stdio::inherit())
        .output()?;
    ensure!(saved.status.success(), "read tty mode");
    ensure!(
        std::process::Command::new("stty")
            .args(["raw", "-echo"])
            .status()?
            .success(),
        "stty raw"
    );
    let mut input = io::stdin().lock();
    print!("OMP-PTY:ready\r\n");
    io::stdout().flush()?;
    let mut begin = [0];
    input.read_exact(&mut begin)?;
    if begin == *b"Q" {
        ensure!(
            std::process::Command::new("stty")
                .arg(std::str::from_utf8(&saved.stdout)?.trim())
                .status()?
                .success(),
            "restore tty mode"
        );
        println!("OMP-PTY:quit");
        return Ok(());
    }
    assert_eq!(begin, *b"!");
    let send = |verb, msg: Value| -> io::Result<()> {
        write!(io::stdout(), "\x1b_tsp;{verb};{msg}\x1b\\")?;
        io::stdout().flush()
    };
    send(
        'q',
        json!({"q":"hello","app":"omp","v":[1],"features":["edit","send"]}),
    )?;
    let hello = tsp_reply(&mut input, 'r')?;
    ensure!(hello["r"] == "hello" && hello["v"] == 1, "{hello}");
    send(
        'o',
        json!({"id":"main","mode":"inline","role":"omp.session"}),
    )?;
    send(
        'f',
        json!({"sf":"main","s":1,"ops":[["add","draft","main",null,{"id":"draft","k":"editor","p":{"text":"foreground draft","sendable":true}}],["focus","draft"]]}),
    )?;
    assert_eq!(
        tsp_reply(&mut input, 'e')?,
        json!({"ev":"ack","sf":"main","s":1})
    );
    assert_eq!(
        tsp_reply(&mut input, 'e')?,
        json!({"ev":"send","sf":"main","id":"draft","text":"submit draft"})
    );
    let mut key = [0];
    input.read_exact(&mut key)?;
    assert_eq!(key, *b"Q");
    fs::write("tsp-received", "submitted and quit")?;
    Ok(())
}

pub(super) fn peer(kind: &str, args: &[String]) -> Result<()> {
    assert_eq!(std::env::var("LIVE_VALUE")?, "value with spaces");
    if kind == "omp" && args.is_empty() {
        return omp_peer();
    }
    if (kind == "claude" && args.iter().any(|a| a == "--print"))
        || (kind == "codex" && args.first().is_some_and(|a| a == "app-server"))
    {
        return adapters::peer(kind);
    }
    if (kind == "gemini" && args == ["--acp"]) || (kind == "opencode" && args == ["acp"]) {
        return fixture(1);
    }
    let mut data = String::new();
    let tty = [
        io::stdin().is_terminal(),
        io::stdout().is_terminal(),
        io::stderr().is_terminal(),
    ];
    if !tty[0] {
        io::stdin().read_to_string(&mut data)?;
    }
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open("raw.log")?;
    writeln!(
        log,
        "{}",
        json!({"kind":kind,"args":args,"tty":tty,"stdin":data})
    )?;
    println!("raw stdout");
    eprintln!("raw stderr");
    std::process::exit(23);
}

fn executable(path: &Path, script: &str) -> Result<()> {
    fs::write(path, script)?;
    Ok(fs::set_permissions(path, Permissions::from_mode(0o700))?)
}

#[derive(Clone, Copy)]
struct Shell<'a> {
    daemon: &'a Daemon,
    session: u64,
    pane: u64,
}

impl<'a> Shell<'a> {
    async fn create(daemon: &'a Daemon) -> Result<Self> {
        let created = daemon
            .call(
                json!({"type":"create","name":"ordinary-shells","command":["/bin/bash"],"tsp":false}),
                "created",
            )
            .await?;
        Ok(Self {
            daemon,
            session: created["session"]["id"].as_u64().context("session")?,
            pane: created["session"]["pane"].as_u64().context("pane")?,
        })
    }

    async fn inspect(self) -> Result<Value> {
        let info = self
            .daemon
            .call(json!({"type":"inspect","session":self.session}), "session")
            .await?;
        let p = info["session"]["panes"]
            .as_array()
            .context("pane list")?
            .iter()
            .find(|p| p["id"] == self.pane)
            .context("original pane missing")?;
        assert_eq!(p["command"], json!(["/bin/bash"]));
        assert_eq!(p["mode"].as_str().unwrap_or("terminal"), "terminal");
        assert_ne!(p["tsp"], true);
        assert_eq!(p["running"], true);
        Ok(p["foreground"].clone())
    }

    async fn line(self, cmd: &str) -> Result<()> {
        self.daemon
            .call(
                json!({"type":"input","session":self.session,"pane":self.pane,
            "input":{"type":"text","text":format!("{cmd}\r")}}),
                "ok",
            )
            .await?;
        Ok(())
    }

    async fn stream(self, kind: &str) -> Result<Records> {
        self.daemon
            .open(json!({"type":kind,"session":self.session,"pane":self.pane,"controls":true}))
            .await
    }

    async fn rows(self, cmd: &str, marker: &str) -> Result<()> {
        let view = self.stream("attach").await?;
        self.line(cmd).await?;
        Self::showing(view, marker)
            .await
            .with_context(|| format!("shell command: {cmd}"))
    }

    async fn showing(mut view: Records, marker: &str) -> Result<()> {
        timeout(Duration::from_secs(5), async {
            loop {
                let r = view.next().await?;
                ensure!(r["type"] == "frame", "expected shell frame: {r}");
                if r["frame"]["screen"]
                    .as_array()
                    .context("screen")?
                    .iter()
                    .any(|row| {
                        row["chars"]
                            .as_str()
                            .is_some_and(|s| s.trim_end() == marker)
                    })
                {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        })
        .await
        .with_context(|| format!("waiting for terminal row: {marker}"))?
    }

    async fn launch(self, kind: &str) -> Result<u64> {
        self.line(kind).await?;
        timeout(Duration::from_secs(5), async {
            loop {
                let f = self.inspect().await?;
                if !f.is_null() {
                    assert_eq!(f["harness"], kind);
                    assert_eq!(f["mode"], if kind == "omp" { "terminal" } else { "acp" });
                    return f["id"].as_u64().context("launch id");
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .with_context(|| format!("waiting for bare {kind}"))?
    }

    async fn close(self, launch: u64, result: &str) -> Result<()> {
        self.daemon.call(json!({"type":"close_foreground","session":self.session,"pane":self.pane,"launch":launch}),result).await?;
        Ok(())
    }

    async fn bootstrap(self, subdir: &str) -> Result<()> {
        self.rows(&format!("cd \"$HOME/{subdir}\" && export PATH=\"$HOME/peer bin:/usr/bin:/bin\" LIVE_VALUE='value with spaces' && secret='not exported' && printf '%s\\n' \"$$\" > initial.pid && printf 'SHELL:%s\\n' ready"), "SHELL:ready").await
    }

    async fn handback(self, stage: &str) -> Result<()> {
        timeout(Duration::from_secs(5), async {
            while !self.inspect().await?.is_null() {
                tokio::task::yield_now().await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("waiting for shell handback")??;
        self.rows(&format!("[ \"$$\" = \"$(< initial.pid)\" ] && [ \"$PWD\" = \"$(pwd -P)\" ] && [ \"$secret:$LIVE_VALUE\" = 'not exported:value with spaces' ] && printf 'RETURN:%s\\n' {stage}"), &format!("RETURN:{stage}")).await
    }
}

async fn acp_turn(shell: Shell<'_>, work: &Path, exit: bool) -> Result<()> {
    let mut live = shell.stream("subscribe_conversation").await?;
    assert_eq!(live.next().await?["items"], json!([]));
    let prompt =
        |text: &str| json!({"type":"prompt","session":shell.session,"pane":shell.pane,"text":text});
    shell.daemon.call(prompt(FIRST), "ok").await?;
    loop {
        let m = live.next().await?;
        if m["controls"]["turn"]["state"] == "ready" {
            break;
        }
        ensure!(
            m["controls"]["turn"]["state"] != "stopped",
            "agent stopped: {m}"
        );
    }
    assert_eq!(fs::read_to_string(work.join("ledger.txt"))?, AFTER);
    if exit {
        shell.daemon.call(prompt(CRASH), "ok").await?;
    }
    Ok(())
}

async fn raw_cases(shell: Shell<'_>, work: &Path) -> Result<()> {
    let cases = [
        (
            "claude --version",
            json!(["--version"]),
            [true, true, true],
            "",
            23,
        ),
        (
            "claude --help",
            json!(["--help"]),
            [true, true, true],
            "",
            23,
        ),
        ("./ordinary.sh", json!([]), [true, true, true], "", 23),
        (". ./sourced.sh", json!([]), [true, true, true], "", 23),
        (
            "/bin/bash -c 'exec claude'",
            json!([]),
            [true, true, true],
            "",
            23,
        ),
        ("./replace.sh", json!([]), [true, true, true], "", 23),
        (
            "printf pipe-in | claude",
            json!([]),
            [false, true, true],
            "pipe-in",
            23,
        ),
        (
            "claude | /bin/cat > pipe-out",
            json!([]),
            [true, false, true],
            "",
            0,
        ),
        (
            "claude < input",
            json!([]),
            [false, true, true],
            "file-in",
            23,
        ),
        ("claude > output", json!([]), [true, false, true], "", 23),
        ("claude 2> errors", json!([]), [true, true, false], "", 23),
    ];
    for (n, (cmd, args, tty, stdin, code)) in cases.into_iter().enumerate() {
        shell.line(cmd).await?;
        shell
            .rows(
                &format!("printf 'RAW-{n}:%s\\n' \"$?\""),
                &format!("RAW-{n}:{code}"),
            )
            .await?;
        let log = fs::read_to_string(work.join("raw.log"))?;
        let actual: Value = serde_json::from_str(log.lines().last().context("raw invocation")?)?;
        assert_eq!(
            actual,
            json!({"kind":"claude","args":args,"tty":tty,"stdin":stdin}),
            "{cmd}"
        );
        assert_eq!(
            log.lines().count(),
            n + 2,
            "expected exactly one raw execution: {cmd}"
        );
        assert!(shell.inspect().await?.is_null());
    }
    for path in ["pipe-out", "output"] {
        assert_eq!(fs::read_to_string(work.join(path))?, "raw stdout\n");
    }
    assert_eq!(fs::read_to_string(work.join("errors"))?, "raw stderr\n");
    Ok(())
}

fn shell_command(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_astynomux-core"));
    cmd.env("HOME", home)
        .env("SHELL", "/bin/bash")
        .env("PATH", "/usr/bin:/bin")
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .env_remove("PROMPT_COMMAND");
    cmd
}

async fn raw_omp(shell: Shell<'_>) -> Result<()> {
    let rows = shell.stream("attach").await?;
    shell.line("omp").await?;
    Shell::showing(rows, "OMP-PTY:ready").await?;
    assert!(shell.inspect().await?.is_null());
    let quit = shell.stream("attach").await?;
    shell.daemon.call(json!({"type":"input","session":shell.session,"pane":shell.pane,"input":{"type":"text","text":"Q"}}), "ok").await?;
    // Don't enqueue shell input while the raw CLI still owns and reads stdin.
    Shell::showing(quit, "OMP-PTY:quit").await?;
    shell.handback("raw-omp").await
}

async fn launch_policy(
    base: &Path,
    subdir: &str,
    config: &str,
    native: Option<&str>,
) -> Result<()> {
    let work = base.join(subdir);
    fs::create_dir(&work)?;
    let mut daemon = Daemon::start_with_config(&work, shell_command(base), config).await?;
    let shell = Shell::create(&daemon).await?;
    shell.bootstrap(subdir).await?;
    daemon
        .call(json!({"type":"set_native_ui","enabled":true}), "ok")
        .await?;
    let log = work.join("raw.log");
    let mut expected = Vec::new();
    for kind in ["codex", "claude", "gemini", "opencode"] {
        if Some(kind) != native {
            shell.line(kind).await?;
            shell
                .rows(
                    &format!("printf '{kind}:%s\\n' \"$?\""),
                    &format!("{kind}:23"),
                )
                .await?;
            expected.push(json!({"kind":kind,"args":[],"tty":[true,true,true],"stdin":""}));
            assert!(shell.inspect().await?.is_null());
        }
    }
    let actual: Vec<Value> = fs::read_to_string(log)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(actual, expected);
    assert!(
        !work.join("helper.log").exists(),
        "raw commands invoked the helper"
    );
    if let Some(kind) = native {
        // Even a client with a valid shell token cannot opt a command in via the wire.
        daemon.call(json!({"type":"launch_harness","token":fs::read_to_string(base.join("shell.token"))?,
            "harness":"claude","executable":base.join("peer bin/claude"),"cwd":work,"env":{}}), "launch_raw").await?;
        let launch = shell.launch(kind).await?;
        assert_eq!(
            fs::read_to_string(work.join("helper.log"))?,
            format!("{kind}\n")
        );
        shell.close(launch, "ok").await?;
        shell.handback(kind).await?;
    }
    if native == Some("omp") {
        daemon
            .call(json!({"type":"set_native_ui","enabled":false}), "ok")
            .await?;
    }
    raw_omp(shell).await?;
    daemon
        .call(json!({"type":"kill","session":shell.session}), "ok")
        .await?;
    daemon.process.kill().await?;
    Ok(())
}

pub(super) async fn exercise() -> Result<()> {
    let dir = private_dir("mux-launch-")?;
    let base = dir.path();
    let bin = base.join("peer bin");
    let work = base.join("work one");
    let other = base.join("work two");
    for path in [&work, &other, &bin] {
        fs::create_dir(path)?;
    }
    let exe = std::env::current_exe()?
        .to_str()
        .context("test executable path")?
        .replace('\'', "'\\''");
    for kind in ["claude", "codex", "gemini", "opencode", "omp"] {
        executable(
            &bin.join(kind),
            &format!("#!/bin/sh\nexec '{exe}' --launch-peer {kind} \"$@\"\n"),
        )?;
    }
    executable(
        &work.join("ordinary.sh"),
        "#!/bin/bash\nclaude\nstatus=$?\nexit \"$status\"\n",
    )?;
    executable(&work.join("replace.sh"), "#!/bin/bash\nexec claude\n")?;
    fs::write(work.join("sourced.sh"), "claude\n")?;
    fs::write(work.join("input"), "file-in")?;
    // Login profiles may append more prompt hooks to the exported bootstrap;
    // an interactive command must still be recognized after they have run.
    fs::write(
        base.join(".bash_profile"),
        "if (( BASH_VERSINFO[0] >= 5 )); then PROMPT_COMMAND+=(':'); fi\n",
    )?;
    // Observe actual helper invocations, not just the absence of a finished
    // foreground: an intercepted-then-fallback command looks raw on screen.
    fs::write(
        base.join(".bashrc"),
        "if [[ -n $ASTYNOMUX_FOREGROUND_HELPER ]]; then\nprintf %s \"$ASTYNOMUX_FOREGROUND_TOKEN\" > \"$HOME/shell.token\"\nexport ORIGINAL_HELPER=$ASTYNOMUX_FOREGROUND_HELPER; ASTYNOMUX_FOREGROUND_HELPER=\"$HOME/trace-helper\"\nfi\n",
    )?;
    executable(
        &base.join("trace-helper"),
        "#!/bin/sh\nprintf '%s\\n' \"$2\" >> helper.log\nexec \"$ORIGINAL_HELPER\" \"$@\"\n",
    )?;
    launch_policy(base, "default", "", Some("omp")).await?;
    launch_policy(
        base,
        "selective",
        "intercept_harnesses=['codex']",
        Some("codex"),
    )
    .await?;
    launch_policy(base, "none", "intercept_harnesses=[]", None).await?;

    let mut daemon = Daemon::start_with_config(
        base,
        shell_command(base),
        "intercept_harnesses=['omp','claude','codex','gemini','opencode']",
    )
    .await?;
    let a = Shell::create(&daemon).await?;
    let session = a.session;
    let setting = |enabled| json!({"type":"set_native_ui","enabled":enabled});
    a.bootstrap("work one").await?;
    a.line("claude").await?; // Off by default, despite the shell having been integrated.
    a.rows("printf 'OFF:%s\\n' \"$?\"", "OFF:23").await?;
    daemon.call(setting(true), "ok").await?;
    raw_cases(a, &work).await?;
    let claude = a.launch("claude").await?;
    daemon
        .call(
            json!({"type":"close_pane","session":session,"pane":a.pane}),
            "error",
        )
        .await?;
    let split = daemon
        .call(
            json!({"type":"split","axis":"vertical","session":session,"pane":a.pane,"tsp":false}),
            "created",
        )
        .await?;
    let b = Shell {
        pane: split["session"]["pane"].as_u64().context("new pane")?,
        ..a
    };
    assert_ne!(a.pane, b.pane);
    b.bootstrap("work two").await?;
    let codex = b.launch("codex").await?;
    let list = daemon.call(json!({"type":"list"}), "sessions").await?;
    let sessions = list["sessions"].as_array().context("sessions")?;
    assert_eq!(sessions.len(), 1, "foreground is not a standalone session");
    assert_eq!(sessions[0]["id"], session);
    assert_eq!(sessions[0]["pane"], b.pane);
    adapters::approvals(&daemon, "claude", &work, session, a.pane).await?;
    a.close(claude, "ok").await?;
    a.handback("claude").await?;
    assert_eq!(b.inspect().await?["id"], codex);
    adapters::approvals(&daemon, "codex", &other, session, b.pane).await?;
    b.close(codex, "ok").await?;
    b.handback("codex").await?;
    for kind in ["gemini", "opencode"] {
        fs::write(work.join("ledger.txt"), BEFORE)?;
        let id = a.launch(kind).await?;
        assert_ne!(id, claude);
        a.close(claude, "error").await?; // Delayed close of previous launch must miss.
        daemon.call(json!({"type":"prompt","session":session,"pane":a.pane,"launch":claude,"text":"wrong agent"}), "error").await?;
        daemon.call(json!({"type":"set_model","session":session,"pane":a.pane,"launch":claude,"model_id":"wrong agent"}), "error").await?;
        acp_turn(a, &work, kind == "gemini").await?;
        if kind == "opencode" {
            a.close(id, "ok").await?;
        }
        a.handback(kind).await?;
    }
    let launch = a.launch("omp").await?;
    let key = |text: &str| json!({"type":"foreground_input","session":session,"pane":a.pane,"launch":launch,"input":{"type":"text","text":text}});
    Shell::showing(a.stream("attach").await?, "OMP-PTY:ready").await?;
    let mut trees = a.stream("subscribe_tree").await?;
    daemon.call(key("!"), "ok").await?;
    let tree = loop {
        let m = trees.next().await?;
        if !m["tree"].is_null() {
            break m["tree"].clone();
        }
        if m["change"]["type"] == "show" {
            break m["change"]["tree"].clone();
        }
    };
    let node = tree["focus"].as_u64().context("omp editor focus")?;
    assert_eq!(tree["nodes"][node.to_string()]["text"], "foreground draft");
    let send = json!({"type":"tree_input","session":session,"pane":a.pane,"tree_id":tree["id"],"node":node,"input":{"type":"send","text":"submit draft"}});
    daemon.call(send, "ok").await?;
    daemon.call(key("Q"), "ok").await?;
    a.handback("omp").await?;
    assert_eq!(
        fs::read_to_string(work.join("tsp-received"))?,
        "submitted and quit"
    );
    daemon.call(key("touch leaked\r"), "error").await?;
    let next = a.launch("omp").await?;
    assert_ne!(next, launch);
    Shell::showing(a.stream("attach").await?, "OMP-PTY:ready").await?;
    daemon.call(key("Q"), "error").await?;
    a.close(launch, "error").await?;
    a.close(next, "ok").await?;
    a.handback("omp-closed").await?;
    daemon
        .call(
            json!({"type":"subscribe_conversation","session":session,"pane":a.pane}),
            "error",
        )
        .await?;
    daemon.call(setting(false), "ok").await?;
    a.line("claude").await?;
    a.rows("printf 'OFF-AGAIN:%s\\n' \"$?\"", "OFF-AGAIN:23")
        .await?;
    assert!(!work.join("leaked").exists());
    daemon.call(setting(true), "ok").await?;
    // Remove the executable, including Bash's hash entry. No ambient user PATH.
    fs::remove_file(bin.join("gemini"))?;
    a.rows(
        "export PATH=\"$HOME/peer bin\"; hash -r; printf 'PATH:%s\\n' private",
        "PATH:private",
    )
    .await?;
    a.line("gemini").await?;
    a.rows("printf 'MISSING:%s\\n' \"$?\"", "MISSING:127")
        .await?;
    assert!(a.inspect().await?.is_null());
    // A split-tab close pins both the leaf and its foreground. An old tab or
    // a second client racing to close the survivor cannot delete the session.
    let current = b.launch("omp").await?;
    let close_split = |pane, launch: Option<u64>| json!({"type":"close_split_pane","session":session,"pane":pane,"launch":launch});
    daemon
        .call(close_split(b.pane, Some(codex)), "error")
        .await?;
    assert_eq!(b.inspect().await?["id"], current);
    daemon
        .call(close_split(b.pane, Some(current)), "ok")
        .await?;
    let refused = daemon.call(close_split(a.pane, None), "error").await?;
    assert_eq!(refused["code"], "conflict");
    a.rows("printf 'SURVIVOR:%s\\n' alive", "SURVIVOR:alive")
        .await?;
    daemon
        .call(json!({"type":"kill","session":session}), "ok")
        .await?;
    daemon.process.kill().await?;
    Ok(())
}
