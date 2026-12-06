use std::process::Stdio;

use tokio::{
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::mpsc,
    time::timeout,
};

use super::*;

pub(crate) struct ChildControl {
    pub(crate) identity: ChildIdentity,
    pub(crate) requests: mpsc::Receiver<Word>,
}
impl ChildControl {
    pub(crate) fn open() -> Result<Self> {
        let mut key = [0; 32];
        io::stdin().read_exact(&mut key)?;
        let (tx, requests) = mpsc::channel(1);
        // A blocking stdio task on Tokio's pool could keep the runtime alive
        // forever on external shutdown. This thread owns no process or store.
        std::thread::Builder::new()
            .name("core-control".into())
            .spawn(move || {
                let mut stdin = io::stdin().lock();
                let mut request = [0; 32];
                while stdin.read_exact(&mut request).is_ok() && tx.blocking_send(request).is_ok() {}
            })?;
        Ok(Self {
            identity: ChildIdentity(key),
            requests,
        })
    }
    pub(crate) fn reply(accepted: bool) -> io::Result<()> {
        let mut out = io::stdout().lock();
        out.write_all(&[u8::from(accepted)])?;
        out.flush()
    }
}

struct Owner {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    // A force authorization exists only after this very supervisor issued
    // the corresponding graceful request and the same child timed out.
    pending: Option<(Word, bool)>,
}
impl Owner {
    async fn apply(&mut self, op: u8, expected: Word) -> Result<Outcome> {
        if op == Operation::Probe as u8 {
            return Ok(Outcome::Alive);
        }
        if op == Operation::Graceful as u8 {
            match self.pending {
                Some((previous, _)) if previous != expected => return Ok(Outcome::Changed),
                None => {
                    self.input.write_all(&expected).await?;
                    self.pending = Some((expected, false));
                }
                _ => {}
            }
            let graceful = async {
                if self.pending == Some((expected, false)) {
                    if self.output.read_u8().await? != 1 {
                        self.pending = None;
                        return Ok(Outcome::Changed);
                    }
                    self.pending = Some((expected, true));
                }
                Ok(if self.child.wait().await?.success() {
                    Outcome::Exited
                } else {
                    Outcome::Failed
                })
            };
            return match timeout(STOP_TIMEOUT, graceful).await {
                Ok(result) => result,
                Err(_) => Ok(match self.child.try_wait()? {
                    Some(status) if status.success() => Outcome::Exited,
                    Some(_) => Outcome::Failed,
                    None => Outcome::TimedOut,
                }),
            };
        }
        ensure!(op == Operation::Force as u8, "unknown lifecycle command");
        match self.pending {
            Some((previous, accepted)) if previous == expected => {
                // A slow rather than hung daemon may now have rejected the
                // original comparison. Never turn that rejection into a kill.
                if !accepted
                    && let Ok(response) =
                        timeout(Duration::from_millis(300), self.output.read_u8()).await
                    && response? != 1
                {
                    self.pending = None;
                    return Ok(Outcome::Changed);
                }
            }
            _ => return Ok(Outcome::Changed),
        }
        // `Child` is still ours, never detached/reaped then reopened. On Unix
        // even an exited-but-unwaited child pins its PID; Windows uses a handle.
        self.child.start_kill()?;
        timeout(STOP_TIMEOUT, self.child.wait())
            .await
            .context("wait for forced exit")??;
        Ok(Outcome::Exited)
    }
}

async fn authenticate(s: &mut transport::Stream, auth: &Authority) -> Result<(u8, Word, Word)> {
    let mut c = [0; 32];
    s.read_exact(&mut c).await?;
    let nonce = challenge()?;
    s.write_all(&nonce).await?;
    s.write_all(&sign(&auth.0, &[b"supervisor", &c, &nonce]))
        .await?;
    let op = s.read_u8().await?;
    let mut expected = [0; 32];
    let mut tag = [0; 32];
    s.read_exact(&mut expected).await?;
    s.read_exact(&mut tag).await?;
    mac(&auth.0, &[b"request", &c, &nonce, &[op], &expected])
        .verify_slice(&tag)
        .context("unauthorized supervisor request")?;
    Ok((op, expected, tag))
}

pub(crate) async fn supervise(config: Config) -> Result<()> {
    let mut seed = [0; 32];
    io::stdin()
        .read_exact(&mut seed)
        .context("read private launcher pipe")?;
    let auth = Authority(seed);
    let listener = transport::Listener::bind(&auth.socket(&config))?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--managed-child")
        .arg("--config")
        .arg(&config.config_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("missing child control pipe")?;
    input.write_all(&auth.child_identity().0).await?;
    let output = child.stdout.take().context("missing child status pipe")?;
    let mut owner = Owner {
        child,
        input,
        output,
        pending: None,
    };
    loop {
        let mut s = tokio::select! {
            status = owner.child.wait() => {
                let status = status?;
                ensure!(status.success(), "core exited with {status}");
                auth.receipt(&config, true)?;
                return Ok(());
            }
            peer = listener.accept() => peer?,
        };
        let Ok(Ok((op, expected, tag))) = timeout(IO_TIMEOUT, authenticate(&mut s, &auth)).await
        else {
            continue;
        };
        let result = owner.apply(op, expected).await;
        let outcome = result.unwrap_or(Outcome::Failed);
        if outcome == Outcome::Exited {
            auth.receipt(&config, true)?;
        }
        let reply = [outcome as u8];
        let _ = timeout(IO_TIMEOUT, async {
            s.write_all(&reply).await?;
            s.write_all(&sign(&auth.0, &[b"response", &tag, &reply]))
                .await
        })
        .await;
        if outcome == Outcome::Exited {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn blocked_child() {
        if std::env::var_os("ASTYNOMUX_SUPERVISOR_TEST_PIPE").is_none() {
            return;
        }
        println!("child is ready");
        let mut sink = io::sink();
        io::copy(&mut io::stdin().lock(), &mut sink).unwrap();
    }

    #[tokio::test]
    async fn force_requires_timed_out_graceful_on_the_same_owned_child() -> Result<()> {
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "managed::supervisor::tests::blocked_child",
                "--nocapture",
            ])
            .env("ASTYNOMUX_SUPERVISOR_TEST_PIPE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let input = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        timeout(IO_TIMEOUT, async {
            loop {
                line.clear();
                ensure!(reader.read_line(&mut line).await? != 0, "fixture exited");
                if line.contains("child is ready") {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        })
        .await??;
        let mut owner = Owner {
            child,
            input,
            output: reader.into_inner(),
            pending: None,
        };
        let expected = [7; 32];
        assert_eq!(
            owner.apply(Operation::Force as u8, expected).await?,
            Outcome::Changed
        );
        assert_eq!(
            owner.apply(Operation::Graceful as u8, expected).await?,
            Outcome::TimedOut
        );
        assert_eq!(
            owner.apply(Operation::Force as u8, [8; 32]).await?,
            Outcome::Changed
        );
        assert!(owner.child.try_wait()?.is_none());
        assert_eq!(
            owner.apply(Operation::Force as u8, expected).await?,
            Outcome::Exited
        );
        assert!(owner.child.try_wait()?.is_some());
        Ok(())
    }
}
