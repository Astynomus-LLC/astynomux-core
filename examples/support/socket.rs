//! Equipment shared only by the wire-level integration test and the manual example.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use astynomux_core::transport::{self, Stream};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

/// Short Unix socket paths and a trusted parent even with a group-writable umask.
pub fn private_dir(prefix: &str) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
        Ok(builder.tempdir_in(Path::new("/tmp").canonicalize()?)?)
    }
    #[cfg(windows)]
    {
        Ok(builder.tempdir()?)
    }
}

pub struct Daemon {
    pub process: Child,
    socket: PathBuf,
}

impl Daemon {
    pub async fn start(base: &Path, command: Command) -> Result<Self> {
        Self::start_with_config(base, command, "").await
    }

    pub async fn start_with_config(
        base: &Path,
        mut command: Command,
        settings: &str,
    ) -> Result<Self> {
        let config = base.join("mux.toml");
        fs::write(
            &config,
            format!("data_dir='data'\nsocket_path='data/socket'\n{settings}"),
        )?;
        let socket = base.join("data/socket");
        let mut process = command
            .arg("--config")
            .arg(config)
            .current_dir(base)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting private daemon")?;
        timeout(Duration::from_secs(10), async {
            loop {
                if let Some(status) = process.try_wait()? {
                    anyhow::bail!("private daemon exited at startup: {status}");
                }
                // On an abrupt restart the old pathname can still exist.
                if socket.try_exists()? && transport::connect(&socket).await.is_ok() {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("waiting for the private daemon socket")??;
        Ok(Self { process, socket })
    }

    pub async fn open(&self, mut req: Value) -> Result<Records> {
        req["version"] = json!(astynomux_core::protocol::VERSION);
        let mut stream = transport::connect(&self.socket).await?;
        let mut bytes = serde_json::to_vec(&req)?;
        bytes.push(b'\n');
        stream.write_all(&bytes).await?;
        Ok(Records(BufReader::new(stream).lines()))
    }

    pub async fn call(&self, req: Value, kind: &str) -> Result<Value> {
        let record = self.open(req).await?.next().await?;
        ensure!(record["type"] == kind, "expected {kind}, received {record}");
        Ok(record)
    }
}

pub struct Records(Lines<BufReader<Stream>>);

impl Records {
    pub async fn next(&mut self) -> Result<Value> {
        let line = self.0.next_line().await?.context("daemon closed stream")?;
        let record: Value = serde_json::from_str(&line)?;
        ensure!(record["version"]["major"] == 1, "bad envelope: {record}");
        Ok(record)
    }
}
