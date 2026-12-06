//! Local desktop lifecycle control. The public daemon socket only signs read-only
//! status. A separate supervisor owns the actual Child until wait completes;
//! neither force nor exit verification ever reopens a process by PID or path.
mod supervisor;
pub(crate) use supervisor::{ChildControl, supervise};

use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{config::Config, protocol::Version, transport};

type Word = [u8; 32];
type Tag = Hmac<Sha256>;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_TIMEOUT: Duration = Duration::from_secs(4);

fn mac(key: &Word, parts: &[&[u8]]) -> Tag {
    let mut m = Tag::new_from_slice(key).expect("256-bit HMAC key");
    for bytes in parts {
        m.update(bytes);
    }
    m
}
fn sign(key: &Word, parts: &[&[u8]]) -> Word {
    mac(key, parts).finalize().into_bytes().into()
}

pub fn challenge() -> Result<[u8; 32]> {
    let mut nonce = [0; 32];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("random launch challenge: {e}"))?;
    Ok(nonce)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub fingerprint: [u8; 32],
    pub active_sessions: usize,
    pub names: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct ChildIdentity(Word);
impl ChildIdentity {
    fn status(&self, nonce: &Word, release: &str, version: Version, activity: &Activity) -> Tag {
        let body = serde_json::to_vec(&(release, version, activity)).expect("serializable status");
        mac(&self.0, &[b"status", nonce, &body])
    }
    pub(crate) fn proof(
        &self,
        nonce: &Word,
        release: &str,
        version: Version,
        activity: &Activity,
    ) -> Word {
        self.status(nonce, release, version, activity)
            .finalize()
            .into_bytes()
            .into()
    }
}

/// Not Debug or Serialize. This capability belongs only to the local launcher.
pub struct Authority(Word);

fn record(config: &Config) -> Result<(PathBuf, String)> {
    let path = &config.config_path;
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    Ok((
        path.parent()
            .context("config needs a parent")?
            .join(".astynomux-managed"),
        URL_SAFE_NO_PAD.encode(&digest[..16]),
    ))
}

fn read_word(path: &Path) -> Result<Option<Word>> {
    let mut f = match transport::open_regular(path, OpenOptions::new().read(true)) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(f.metadata()?.len() == 32, "invalid managed state");
    let mut word = [0; 32];
    f.read_exact(&mut word)?;
    Ok(Some(word))
}

fn persist(dir: &Path, name: &str, word: &Word) -> Result<()> {
    transport::ensure_private_dir(dir)?;
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    f.write_all(word)?;
    f.as_file().sync_all()?;
    f.persist(dir.join(name))?;
    Ok(())
}

impl Authority {
    fn scoped(seed: &Word, config: &Config) -> Self {
        Self(sign(
            seed,
            &[
                b"local-config",
                config.config_path.as_os_str().as_encoded_bytes(),
                b"\0",
                config.socket_path.as_os_str().as_encoded_bytes(),
                b"\0",
                config.data_dir.as_os_str().as_encoded_bytes(),
            ],
        ))
    }
    /// Mint only under the existing socket launch lease, immediately before a
    /// trusted launch. Reusing a config never reuses a launch identity.
    pub fn mint(config: &Config) -> Result<Self> {
        let seed = challenge()?;
        let (dir, name) = record(config)?;
        persist(&dir, &name, &seed)?;
        Ok(Self::scoped(&seed, config))
    }
    pub fn load(config: &Config) -> Result<Option<Self>> {
        let (dir, name) = record(config)?;
        if !dir.try_exists()? {
            return Ok(None);
        }
        transport::ensure_private_dir(&dir)?;
        Ok(read_word(&dir.join(name))?.map(|seed| Self::scoped(&seed, config)))
    }
    /// Pass only to the newly spawned trusted supervisor's anonymous stdin pipe.
    pub fn bootstrap(&self, mut pipe: impl Write) -> io::Result<()> {
        pipe.write_all(&self.0)
    }
    pub fn instance(&self) -> Word {
        sign(&self.0, &[b"instance"])
    }
    fn child_identity(&self) -> ChildIdentity {
        ChildIdentity(sign(&self.0, &[b"child"]))
    }
    pub fn verifies(
        &self,
        nonce: &Word,
        release: &str,
        version: Version,
        activity: &Activity,
        proof: &Word,
    ) -> bool {
        self.child_identity()
            .status(nonce, release, version, activity)
            .verify_slice(proof)
            .is_ok()
    }
    fn socket(&self, config: &Config) -> PathBuf {
        config.socket_path.with_file_name(format!(
            "m{}",
            URL_SAFE_NO_PAD.encode(&self.instance()[..12])
        ))
    }
    fn receipt(&self, config: &Config, write: bool) -> Result<bool> {
        let (dir, name) = record(config)?;
        let name = format!("{name}.exited");
        if write {
            persist(&dir, &name, &sign(&self.0, &[b"waited"]))?;
            return Ok(true);
        }
        Ok(read_word(&dir.join(name))?
            .is_some_and(|r| mac(&self.0, &[b"waited"]).verify_slice(&r).is_ok()))
    }
    /// Authenticated, bounded transaction on the separate local control socket.
    /// `Exited` means the supervisor waited its owned Child, not merely EOF.
    pub async fn control(&self, config: &Config, op: Operation, expected: Word) -> Result<Outcome> {
        if self.receipt(config, false)? {
            return Ok(Outcome::Exited);
        }
        let result = tokio::time::timeout(STOP_TIMEOUT + IO_TIMEOUT * 3, async {
            let mut stream = transport::connect(&self.socket(config)).await?;
            let c = challenge()?;
            stream.write_all(&c).await?;
            let mut s = [0; 32];
            let mut proof = [0; 32];
            stream.read_exact(&mut s).await?;
            stream.read_exact(&mut proof).await?;
            mac(&self.0, &[b"supervisor", &c, &s])
                .verify_slice(&proof)
                .context("unverified supervisor")?;
            let op = [op as u8];
            let tag = sign(&self.0, &[b"request", &c, &s, &op, &expected]);
            stream.write_all(&op).await?;
            stream.write_all(&expected).await?;
            stream.write_all(&tag).await?;
            let reply = stream.read_u8().await?;
            stream.read_exact(&mut proof).await?;
            mac(&self.0, &[b"response", &tag, &[reply]])
                .verify_slice(&proof)
                .context("unverified stop result")?;
            Outcome::decode(reply)
        })
        .await
        .context("supervisor timed out")
        .and_then(|r| r);
        if result.is_err() && self.receipt(config, false)? {
            return Ok(Outcome::Exited);
        }
        result
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Probe = 1,
    Graceful = 2,
    Force = 3,
}
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Alive = 1,
    Exited = 2,
    Changed = 3,
    TimedOut = 4,
    Failed = 5,
}
impl Outcome {
    fn decode(n: u8) -> Result<Self> {
        Ok(match n {
            1 => Self::Alive,
            2 => Self::Exited,
            3 => Self::Changed,
            4 => Self::TimedOut,
            5 => Self::Failed,
            _ => anyhow::bail!("unexpected supervisor result"),
        })
    }
}
