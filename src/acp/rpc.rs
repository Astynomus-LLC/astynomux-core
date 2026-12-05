//! JSON-RPC envelope validation and ACP v1 startup. Request IDs belong to
//! separate namespaces on each side; an agent's string ID is never coerced.

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Number, Value, json};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};

use super::adapters::Bridge;
use super::models::Models;
use crate::agent::lines::{MAX_NATIVE_BYTES, NativeLines};

#[derive(Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(untagged)]
pub(super) enum Id {
    Text(String),
    Number(Number),
}

impl Id {
    pub(super) fn parse(value: Value) -> Result<Self> {
        match value {
            Value::String(s) => Ok(Self::Text(s)),
            Value::Number(n) if n.is_i64() || n.is_u64() => Ok(Self::Number(n)),
            _ => bail!("expected a string or integer JSON-RPC id"),
        }
    }

    pub(super) fn matches(&self, request: u64) -> bool {
        matches!(self, Self::Number(n) if n.as_u64() == Some(request))
    }
}

#[derive(serde::Deserialize, Serialize)]
pub(super) struct Error {
    pub code: i64,
    pub message: String,
}

pub(super) enum Message {
    Call {
        method: String,
        id: Option<Id>,
        params: Value,
    },
    Response {
        id: Id,
        outcome: Result<Value, Error>,
    },
    /// Local translation of the harness retracting its own approval request.
    Withdraw(Id),
}

fn parse(mut record: Value) -> Result<Message> {
    let obj = record
        .as_object_mut()
        .context("expected a JSON-RPC object")?;
    ensure!(
        obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0"),
        "expected JSON-RPC 2.0"
    );
    let id = obj.remove("id").map(Id::parse).transpose()?;
    if let Some(method) = obj.remove("method") {
        let Value::String(method) = method else {
            bail!("invalid JSON-RPC method")
        };
        ensure!(
            !obj.contains_key("result") && !obj.contains_key("error"),
            "mixed JSON-RPC call and response"
        );
        ensure!(
            obj.get("params")
                .is_none_or(|p| p.is_object() || p.is_array()),
            "invalid JSON-RPC params"
        );
        let params = obj.remove("params").unwrap_or(Value::Null);
        return Ok(Message::Call { method, id, params });
    }
    let id = id.context("JSON-RPC response without id")?;
    ensure!(!obj.contains_key("params"), "invalid response params");
    let outcome = match (obj.remove("result"), obj.remove("error")) {
        (Some(value), None) => Ok(value),
        (None, Some(error)) => {
            ensure!(error.is_object(), "invalid JSON-RPC error object");
            Err(serde_json::from_value(error).context("invalid JSON-RPC error")?)
        }
        _ => bail!("expected exactly one of result/error"),
    };
    Ok(Message::Response { id, outcome })
}

pub(super) struct Wire<R, W> {
    input: NativeLines<R>,
    output: W,
    buffer: Vec<u8>,
    bridge: Option<Box<Bridge>>,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Wire<R, W> {
    pub(super) fn new(input: R, output: W) -> Self {
        Self {
            input: NativeLines::new(input),
            output,
            buffer: Vec::new(),
            bridge: None,
        }
    }

    pub(super) fn set_bridge(&mut self, bridge: Option<Bridge>) {
        self.bridge = bridge.map(Box::new);
    }

    pub(super) fn queued(&mut self) -> Option<Message> {
        self.bridge.as_mut()?.pop()
    }

    /// Only this read races the control inbox. Native decoding may need to
    /// write an acknowledgement or await a scoped file read; never cancel it
    /// halfway through handling a complete record to service a button click.
    pub(super) async fn read_record(&mut self) -> Result<Option<Value>> {
        match self.input.next_record().await? {
            Some(value) => Ok(Some(value)),
            None if self.input.has_partial() => bail!("truncated ACP stdio record"),
            None => Ok(None),
        }
    }

    pub(super) async fn decode(&mut self, record: Value) -> Result<Option<Message>> {
        let Some(bridge) = self.bridge.as_mut() else {
            return Ok(Some(parse(record)?));
        };
        bridge.native(record).await?;
        self.flush_native().await?;
        Ok(self.queued())
    }

    async fn next(&mut self) -> Result<Option<Message>> {
        loop {
            if let Some(message) = self.queued() {
                return Ok(Some(message));
            }
            let Some(record) = self.read_record().await? else {
                return Ok(None);
            };
            if let Some(message) = self.decode(record).await? {
                return Ok(Some(message));
            }
        }
    }

    async fn write(&mut self, message: impl Serialize) -> Result<()> {
        if let Some(bridge) = &mut self.bridge {
            bridge.host(serde_json::to_value(message)?).await?;
            self.flush_native().await
        } else {
            Self::record(&mut self.output, &mut self.buffer, message).await
        }
    }

    async fn flush_native(&mut self) -> Result<()> {
        for record in self.bridge.as_mut().unwrap().writes() {
            Self::record(&mut self.output, &mut self.buffer, record).await?;
        }
        Ok(())
    }

    async fn record(output: &mut W, buffer: &mut Vec<u8>, message: impl Serialize) -> Result<()> {
        buffer.clear();
        serde_json::to_writer(&mut *buffer, &message)?;
        ensure!(
            buffer.len() <= MAX_NATIVE_BYTES,
            "outgoing ACP record exceeds 16 MiB"
        );
        buffer.push(b'\n');
        output.write_all(buffer).await?;
        output.flush().await?;
        Ok(())
    }

    pub(super) async fn call(
        &mut self,
        id: Option<u64>,
        method: &str,
        params: impl Serialize,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct Request<'a, T> {
            jsonrpc: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            id: Option<u64>,
            method: &'a str,
            params: T,
        }
        self.write(Request {
            jsonrpc: "2.0",
            id,
            method,
            params,
        })
        .await
    }

    pub(super) async fn result(&mut self, id: &Id, result: impl Serialize) -> Result<()> {
        #[derive(Serialize)]
        struct Response<'a, T> {
            jsonrpc: &'static str,
            id: &'a Id,
            result: T,
        }
        self.write(Response {
            jsonrpc: "2.0",
            id,
            result,
        })
        .await
    }

    pub(super) async fn error(&mut self, id: &Id, code: i64, message: &str) -> Result<()> {
        #[derive(Serialize)]
        struct Failure<'a> {
            jsonrpc: &'static str,
            id: &'a Id,
            error: Error,
        }
        self.write(Failure {
            jsonrpc: "2.0",
            id,
            error: Error {
                code,
                message: message.into(),
            },
        })
        .await
    }

    async fn startup_call(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.call(Some(id), method, params).await?;
        loop {
            match self
                .next()
                .await?
                .context("agent closed stdout during ACP startup")?
            {
                Message::Response {
                    id: actual,
                    outcome,
                } => {
                    ensure!(actual.matches(id), "unexpected ACP startup response id");
                    return outcome.map_err(|e| {
                        anyhow::anyhow!("{method} failed ({}): {}", e.code, e.message)
                    });
                }
                Message::Call {
                    id: Some(inbound),
                    method: requested,
                    ..
                } => {
                    // No session authority before session/new succeeds.
                    let (code, message) = if method == "initialize" {
                        (-32600, "ACP not initialized")
                    } else if matches!(
                        requested.as_str(),
                        "session/request_permission" | "fs/read_text_file" | "fs/write_text_file"
                    ) {
                        (-32002, "No active ACP session")
                    } else {
                        (-32601, "Method not found")
                    };
                    self.error(&inbound, code, message).await?;
                }
                Message::Call { method, .. } if method == "session/update" => {
                    bail!("session update before session/new response");
                }
                Message::Call { id: None, .. } => {} // Unknown notifications have no response.
                Message::Withdraw(_) => bail!("permission withdrawn before ACP startup"),
            }
        }
    }

    pub(super) async fn handshake(&mut self, cwd: &str) -> Result<(String, Models)> {
        let result = self
            .startup_call(
                0,
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {"fs": {"readTextFile": true, "writeTextFile": true}},
                    "clientInfo": {"name": "astynomux", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        ensure!(
            result["protocolVersion"].as_u64() == Some(1),
            "agent did not negotiate ACP v1"
        );
        ensure!(
            result.get("agentCapabilities").is_none_or(Value::is_object),
            "invalid agentCapabilities"
        );
        let mut session = self
            .startup_call(1, "session/new", json!({"cwd": cwd, "mcpServers": []}))
            .await?;
        match session.get_mut("sessionId").map(Value::take) {
            Some(Value::String(id)) if !id.is_empty() => {
                Ok((id, Models::from_session(&mut session)?))
            }
            _ => bail!("missing or invalid ACP session id"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[test]
    fn rejects_ambiguous_envelopes() {
        for value in [
            json!({"jsonrpc":"1.0","id":1,"result":{}}),
            json!({"jsonrpc":"2.0","method":"m","result":null}),
            json!({"jsonrpc":"2.0","id":"x","result":{},"error":{"code":1,"message":"bad"}}),
            json!({"jsonrpc":"2.0","error":{"code":1,"message":"bad"}}),
            json!({"jsonrpc":"2.0","id":1.5,"result":{}}),
            json!({"jsonrpc":"2.0","id":1,"error":{"code":"1","message":"bad"}}),
            json!({"jsonrpc":"2.0","method":"m","id":null}),
        ] {
            assert!(parse(value).is_err());
        }
    }

    #[tokio::test]
    async fn eof_is_not_a_record_terminator() {
        let input = b"{\"jsonrpc\":\"2.0\",\"method\":\"extension\"}";
        let mut wire = Wire::new(BufReader::new(&input[..]), tokio::io::sink());
        assert!(wire.next().await.is_err());
    }

    #[tokio::test]
    async fn startup_never_accepts_a_coerced_response_id() {
        let input = b"{\"jsonrpc\":\"2.0\",\"id\":\"0\",\"result\":{\"protocolVersion\":1}}\n";
        let mut wire = Wire::new(BufReader::new(&input[..]), tokio::io::sink());
        assert!(
            wire.handshake("/workspace")
                .await
                .unwrap_err()
                .to_string()
                .contains("response id")
        );
    }
}
