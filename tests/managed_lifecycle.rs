use std::{
    io,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use astynomux_core::{
    RELEASE_VERSION,
    config::Config,
    managed::{Authority, Operation, Outcome, challenge},
    protocol::{self, Reply, Request},
    transport,
};
use tokio::{io::BufReader, time::timeout};

const BIN: &str = env!("CARGO_BIN_EXE_astynomux-core");

fn sandbox() -> Result<(tempfile::TempDir, Config)> {
    let mut b = tempfile::Builder::new();
    b.prefix("am");
    #[cfg(unix)]
    let dir = b.tempdir_in("/tmp")?;
    #[cfg(windows)]
    let dir = b.tempdir()?;
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "socket_path = 'private/s'\ndata_dir = 'private'\n")?;
    let config = Config::load(Some(&path))?;
    Ok((dir, config))
}

async fn request(path: &Path, request: &Request) -> Result<Reply> {
    let mut peer = transport::connect(path).await?;
    protocol::write_request(&mut peer, request).await?;
    protocol::read_reply(&mut BufReader::new(peer))
        .await?
        .context("missing reply")
}

async fn ready(config: &Config) -> Result<()> {
    timeout(Duration::from_secs(8), async {
        loop {
            match transport::connect(&config.socket_path).await {
                Ok(_) => return Ok::<_, io::Error>(()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    tokio::time::sleep(Duration::from_millis(15)).await
                }
                Err(e) => return Err(e),
            }
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn managed_stop_matches_live_activity_and_pinned_child() -> Result<()> {
    let (_dir, config) = sandbox()?;
    let auth = Authority::mint(&config)?;
    let mut guard = tokio::process::Command::new(BIN)
        .args(["--supervise", "--config"])
        .arg(&config.config_path)
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut token = [0; 32];
    auth.bootstrap(&mut token[..])?;
    tokio::io::AsyncWriteExt::write_all(&mut guard.stdin.take().unwrap(), &token).await?;
    ready(&config).await?;
    let authority = Authority::load(&config)?.context("desktop restart lost authority")?;
    let nonce = challenge()?;
    let info = Request::CoreInfo {
        challenge: Some(nonce),
    };
    let Reply::CoreInfo {
        release,
        activity: empty,
        proof: Some(proof),
    } = request(&config.socket_path, &info).await?
    else {
        anyhow::bail!("missing capability")
    };
    assert!(authority.verifies(&nonce, &release, protocol::VERSION, &empty, &proof));
    assert!(!authority.verifies(&challenge()?, &release, protocol::VERSION, &empty, &proof));
    assert_eq!(release, RELEASE_VERSION);
    assert_eq!(
        authority
            .control(&config, Operation::Force, empty.fingerprint)
            .await?,
        Outcome::Changed
    );
    // The default shell stays alive until teardown; no external tools needed.
    let created = request(
        &config.socket_path,
        &Request::Create {
            name: "work".into(),
            repo: None,
            adapter: None,
            tsp: false,
            command: vec![],
            cols: 80,
            rows: 24,
        },
    )
    .await?;
    ensure!(
        matches!(created, Reply::Created { .. }),
        "create: {created:?}"
    );
    assert_eq!(
        authority
            .control(&config, Operation::Graceful, empty.fingerprint)
            .await?,
        Outcome::Changed
    );
    let Reply::CoreInfo { activity, .. } = request(&config.socket_path, &info).await? else {
        anyhow::bail!("changed daemon")
    };
    assert_eq!(activity.names, ["work"]);
    assert_eq!(
        authority
            .control(&config, Operation::Graceful, activity.fingerprint)
            .await?,
        Outcome::Exited
    );
    assert!(
        timeout(Duration::from_secs(5), guard.wait())
            .await??
            .success()
    );
    assert!(transport::connect(&config.socket_path).await.is_err());
    assert_eq!(
        authority
            .control(&config, Operation::Probe, empty.fingerprint)
            .await?,
        Outcome::Exited
    );
    Ok(())
}

#[test]
fn release_info_describes_the_binary_without_starting_a_server() -> Result<()> {
    let output = Command::new(BIN).arg("--release-info").output()?;
    ensure!(output.status.success());
    let info: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(info["version"], RELEASE_VERSION);
    assert_eq!(info["protocol_major"], protocol::VERSION.major);
    assert_eq!(info["protocol_minor"], protocol::VERSION.minor);
    Ok(())
}
