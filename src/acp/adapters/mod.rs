//! Translate only at the child stdio boundary. The ACP actor still owns turn
//! reservations, transcript IDs, permission decisions, and the child lifetime.
mod claude;
mod codex;

use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::process::Command;

use super::fs::Root;
use super::rpc::{Error, Id, Message};
use crate::protocol::AcpAdapter;

enum Driver {
    Claude(claude::Claude),
    Codex(codex::Codex),
}

pub(super) struct Bridge {
    driver: Driver,
    out: Output,
}

impl Bridge {
    pub(super) fn new(kind: AcpAdapter, cmd: &mut Command, root: Arc<Root>) -> Self {
        let driver = match kind {
            AcpAdapter::Claude => {
                claude::Claude::configure(cmd);
                Driver::Claude(claude::Claude::default())
            }
            AcpAdapter::Codex => {
                codex::Codex::configure(cmd);
                Driver::Codex(codex::Codex::default())
            }
        };
        Self {
            driver,
            out: Output {
                root,
                writes: Vec::new(),
                events: VecDeque::new(),
            },
        }
    }

    pub(super) async fn host(&mut self, message: Value) -> Result<()> {
        match &mut self.driver {
            Driver::Claude(driver) => driver.host(message, &mut self.out).await,
            Driver::Codex(driver) => driver.host(message, &mut self.out).await,
        }
    }

    pub(super) async fn native(&mut self, message: Value) -> Result<()> {
        match &mut self.driver {
            Driver::Claude(driver) => driver.native(message, &mut self.out).await,
            Driver::Codex(driver) => driver.native(message, &mut self.out).await,
        }
    }

    pub(super) fn writes(&mut self) -> std::vec::Drain<'_, Value> {
        self.out.writes.drain(..)
    }

    pub(super) fn pop(&mut self) -> Option<Message> {
        self.out.events.pop_front()
    }
}

/// At most the output of one input record. No process handle, ambient file
/// access, or ability to apply a proposed edit is given to a translator.
struct Output {
    root: Arc<Root>,
    writes: Vec<Value>,
    events: VecDeque<Message>,
}

impl Output {
    fn send(&mut self, record: Value) {
        self.writes.push(record);
    }

    fn reply(&mut self, id: Value, result: Value) -> Result<()> {
        self.events.push_back(Message::Response {
            id: Id::parse(id)?,
            outcome: Ok(result),
        });
        Ok(())
    }

    fn fail(&mut self, id: Value, code: i64, message: &str) -> Result<()> {
        self.events.push_back(Message::Response {
            id: Id::parse(id)?,
            outcome: Err(Error {
                code,
                message: message.into(),
            }),
        });
        Ok(())
    }

    fn update(&mut self, session: &str, update: Value) {
        let mut params = json!({"sessionId":session});
        params["update"] = update;
        self.events.push_back(Message::Call {
            method: "session/update".into(),
            id: None,
            params,
        });
    }

    fn permission(&mut self, session: &str, id: Value, tool: Value, options: Value) -> Result<()> {
        let mut params = json!({"sessionId":session});
        params["toolCall"] = tool;
        params["options"] = options;
        self.events.push_back(Message::Call {
            method: "session/request_permission".into(),
            id: Some(Id::parse(id)?),
            params,
        });
        Ok(())
    }

    fn withdraw(&mut self, id: Value) -> Result<()> {
        self.events.push_back(Message::Withdraw(Id::parse(id)?));
        Ok(())
    }

    async fn snapshot(&self, path: &str) -> Result<Option<String>> {
        let root = self.root.clone();
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || root.snapshot(&path)).await?
    }
}
