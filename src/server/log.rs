//! Follow one explicitly bound regular file descriptor, never a directory or
//! the newest file in a shared harness home. No raw JSON leaves this observer.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::fs::File;
use tokio::io::BufReader;

use super::{Fault, Outcome, Server, launch};
use crate::agent::{self, Adapter, lines::NativeLines};
use crate::protocol::Reply;
use crate::transport::open_regular;

impl Server {
    pub(super) async fn follow(self: &Arc<Self>, run: String, path: PathBuf) -> Outcome<Reply> {
        launch::validate_path(&path).map_err(Fault::invalid)?;
        self.registry.lock().await.agents.route(&run)?;
        let file = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut file = open_regular(&path, OpenOptions::new().read(true))
                .with_context(|| format!("open log {}", path.display()))?;
            let len = file.metadata()?.len();
            if len != 0 {
                file.seek(SeekFrom::Start(len - 1))?;
                let mut lf = [0];
                file.read_exact(&mut lf)?;
                ensure!(lf == [b'\n'], "existing log must end at a record boundary");
            }
            Ok(file)
        })
        .await
        .context("open log worker")??;
        let mut r = self.registry.lock().await;
        let id = r.agents.route(&run)?;
        if r.agents.following(id) {
            return Err(Fault {
                code: "conflict",
                cause: anyhow::anyhow!("generation already has a log observer"),
            });
        }
        let adapter = agent::native(r.agents.adapter(id).unwrap()).unwrap();
        let server = Arc::downgrade(self);
        r.agents.observe_with(
            id,
            tokio::spawn(async move {
                if let Err(e) = tail(File::from_std(file), adapter, server, &run).await {
                    eprintln!("agent log for pane {} stopped: {e:#}", id.0);
                }
            }),
        );
        Ok(Reply::Ok)
    }
}

async fn tail(
    file: File,
    adapter: &'static dyn Adapter<Input = serde_json::Value>,
    server: Weak<Server>,
    run: &str,
) -> Result<()> {
    let mut lines = NativeLines::new(BufReader::new(file));
    loop {
        match lines.next_record().await? {
            Some(value) => {
                if let Some(observation) = adapter.observe(&value) {
                    let Some(server) = server.upgrade() else {
                        return Ok(());
                    };
                    let mut registry = server.registry.lock().await;
                    let Ok(pane) = registry.agents.route(run) else {
                        return Ok(());
                    };
                    if registry.agents.report(run, observation).is_err() {
                        return Ok(());
                    }
                    if let Some(event) = registry.agents.last(pane) {
                        registry.record_activity(crate::SessionId(event.session));
                    }
                }
            }
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}
