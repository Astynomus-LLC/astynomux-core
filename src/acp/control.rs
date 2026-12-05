use super::*;
use crate::conversation::{ConversationItem, PermissionOutcome};
use models::Setter;
use serde_json::json;

pub(super) struct PendingPermission {
    id: Id,
    key: u64,
    item: Arc<ConversationItem>,
}

impl PendingPermission {
    fn resolved(mut self, result: PermissionOutcome) -> ConversationUpdate {
        let ConversationItem::Permission { outcome, .. } = Arc::make_mut(&mut self.item) else {
            unreachable!()
        };
        *outcome = Some(result);
        ConversationUpdate::Put { item: self.item }
    }

    async fn cancel(
        self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
    ) -> Result<ConversationUpdate> {
        wire.result(&self.id, json!({"outcome":{"outcome":"cancelled"}}))
            .await?;
        Ok(self.resolved(PermissionOutcome::Cancelled))
    }
}

impl Actor {
    pub(super) async fn handle(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        envelope: Envelope,
    ) -> Result<()> {
        let Envelope {
            command,
            permit,
            ack,
        } = envelope;
        if permit.is_some() && self.has_permissions() {
            drop(permit);
            return reject(ack, ControlError::Conflict("a permission is still pending"));
        }
        match command {
            Control::Prompt(text) => self.send_prompt(wire, text, permit.unwrap(), ack).await,
            Control::SetModel { model_id } => {
                self.set_model(wire, model_id, permit.unwrap(), ack).await
            }
            Control::AnswerPermission {
                request_key,
                option_id,
            } => self.answer(wire, request_key, option_id, ack).await,
            Control::CancelTurn { turn_id } => self.cancel(wire, turn_id, ack).await,
        }
    }

    pub(super) fn awaiting(&self, id: &Id) -> bool {
        self.permissions.iter().any(|p| &p.id == id)
    }

    fn forget_permission(&self, key: u64) -> bool {
        let mut live = self.live();
        let Some(index) = live.permission_keys.iter().position(|&k| k == key) else {
            return false;
        };
        live.permission_keys.remove(index);
        true
    }

    fn claim_permission(&self, key: u64) -> bool {
        let mut live = self.live();
        let Some(index) = live.permission_keys.iter().position(|&k| k == key) else {
            return false;
        };
        live.permission_keys.remove(index);
        live.handling_request = true;
        true
    }

    async fn cancel_permission(
        &self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        pending: PendingPermission,
    ) -> Result<Option<ConversationUpdate>> {
        if !self.claim_permission(pending.key) {
            return Ok(None);
        }
        let result = pending.cancel(wire).await;
        self.live().handling_request = false;
        result.map(Some)
    }

    /// The native harness no longer accepts this request (e.g. timeout or
    /// cancellation). Close the original card without sending an answer.
    pub(super) async fn withdraw(&mut self, id: &Id) -> Result<()> {
        let Some(index) = self.permissions.iter().position(|p| &p.id == id) else {
            return Ok(()); // A selection or host cancellation crossed the withdrawal.
        };
        let pending = self.permissions.swap_remove(index);
        if !self.forget_permission(pending.key) {
            return Ok(()); // A settled request stays unanswered in the transcript.
        }
        let change = pending.resolved(PermissionOutcome::Cancelled);
        self.emit(HostEvent {
            changes: vec![change],
            observation: (!self.has_permissions()).then(|| match self.turn {
                TurnState::Running { .. } | TurnState::Cancelling { .. } => {
                    Observation::new(AgentState::Working)
                }
                _ => Observation::reason(AgentState::WaitingForInput, "ready for a prompt"),
            }),
            ..self.controls_event()
        })
        .await
    }

    pub(super) async fn permission(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        id: Id,
        params: Value,
    ) -> Result<()> {
        let key = action_key()?;
        let Ok((mut changes, row)) = self.normalizer.permission(key, params) else {
            return wire.error(&id, -32602, "Invalid permission request").await;
        };
        let request = PendingPermission {
            id,
            key,
            item: Arc::new(row),
        };
        let observation = if matches!(self.turn, TurnState::Cancelling { .. }) {
            // This request crossed the cancel notification. Never offer its
            // options to the user (and don't leave the agent blocked on stdin).
            changes.push(request.cancel(wire).await?);
            None
        } else {
            changes.push(ConversationUpdate::Put {
                item: request.item.clone(),
            });
            self.permissions.push(request);
            self.live().permission_keys.push(key);
            Some(Observation::reason(
                AgentState::WaitingForInput,
                "permission requested",
            ))
        };
        self.emit(HostEvent {
            changes,
            observation,
            ..self.controls_event()
        })
        .await
    }

    async fn answer(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        key: u64,
        option_id: String,
        ack: Ack,
    ) -> Result<()> {
        let unavailable = ControlError::Conflict("permission is no longer pending");
        let Some(index) = self.permissions.iter().position(|p| p.key == key) else {
            return reject(ack, unavailable);
        };
        if !self.live().permission_keys.contains(&key) {
            return reject(ack, unavailable);
        }
        let pending = &self.permissions[index];
        let ConversationItem::Permission { options, .. } = pending.item.as_ref() else {
            unreachable!()
        };
        if !options.iter().any(|o| o.id == option_id) {
            return reject(
                ack,
                ControlError::Invalid("option was not offered for this permission"),
            );
        }
        if !self.claim_permission(key) {
            return reject(ack, unavailable);
        }
        let written = wire
            .result(
                &pending.id,
                json!({"outcome":{"outcome":"selected","optionId":option_id}}),
            )
            .await;
        self.live().handling_request = false;
        written?;
        let change = self
            .permissions
            .swap_remove(index)
            .resolved(PermissionOutcome::Selected { option_id });
        self.commit(HostEvent {
            changes: vec![change],
            observation: (!self.has_permissions()).then(|| match self.turn {
                TurnState::Running { .. } => Observation::new(AgentState::Working),
                _ => Observation::reason(AgentState::WaitingForInput, "ready for a prompt"),
            }),
            ..self.controls_event()
        })
        .await?;
        let _ = ack.send(Ok(()));
        Ok(())
    }

    async fn cancel(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        turn_id: u64,
        ack: Ack,
    ) -> Result<()> {
        if self.turn != (TurnState::Running { turn_id }) {
            return reject(ack, ControlError::Conflict("turn is no longer cancellable"));
        }
        wire.call(None, "session/cancel", json!({"sessionId":self.session}))
            .await?;
        self.turn = TurnState::Cancelling { turn_id };
        let mut event = HostEvent {
            observation: Some(Observation::reason(AgentState::Working, "cancelling turn")),
            ..self.controls_event()
        };
        // Publish each successful write even if a later response fails. The
        // final barrier commits all of them before the local caller gets ok.
        while let Some(pending) = self.permissions.pop() {
            let Some(change) = self.cancel_permission(wire, pending).await? else {
                continue;
            };
            self.emit(event).await?;
            event = HostEvent {
                changes: vec![change],
                ..HostEvent::default()
            };
        }
        event.controls = Some(self.controls());
        self.commit(event).await?;
        let _ = ack.send(Ok(()));
        Ok(())
    }

    async fn set_model(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        requested: String,
        permit: OwnedSemaphorePermit,
        ack: Ack,
    ) -> Result<()> {
        // The exclusive prompt/model reservation extends *through* the RPC
        // response, not just through this write or the calling socket's life.
        let setter = match self.models.selection(&requested) {
            Ok(setter) => setter,
            Err(error) => {
                drop(permit);
                return reject(ack, error);
            }
        };
        let legacy = matches!(setter, Setter::Legacy);
        let (method, params) = match setter {
            Setter::Config(id) => (
                "session/set_config_option",
                json!({"sessionId":self.session,"configId":id,"value":requested}),
            ),
            Setter::Legacy => (
                "session/set_model",
                json!({"sessionId":self.session,"modelId":requested}),
            ),
        };
        let id = self.next_request_id()?;
        wire.call(Some(id), method, params).await?;
        let previous = std::mem::replace(&mut self.turn, TurnState::SwitchingModel);
        self.in_flight = Some(InFlight {
            id,
            _permit: permit,
            kind: RequestKind::Model {
                legacy,
                requested,
                previous,
                ack,
            },
        });
        self.emit(self.controls_event()).await
    }

    pub(super) async fn response(
        &mut self,
        wire: &mut Wire<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        id: Id,
        outcome: Result<Value, rpc::Error>,
    ) -> Result<()> {
        let pending = self
            .in_flight
            .take()
            .context("unexpected ACP response while idle")?;
        ensure!(id.matches(pending.id), "unexpected ACP response id");
        match pending.kind {
            RequestKind::Prompt => {
                let (turn, observed) = turn_result(outcome)?;
                if turn == TurnState::Interrupted {
                    // An agent can report a cancelled prompt before the user
                    // has answered outstanding requests. They cannot be used
                    // as authorization in any future turn.
                    while let Some(pending) = self.permissions.pop() {
                        let Some(change) = self.cancel_permission(wire, pending).await? else {
                            continue;
                        };
                        self.emit(HostEvent {
                            changes: vec![change],
                            ..HostEvent::default()
                        })
                        .await?;
                    }
                }
                ensure!(
                    !self.has_permissions(),
                    "turn finished with unresolved permissions"
                );
                self.permissions.clear();
                self.turn = turn;
                drop(pending._permit);
                self.emit(HostEvent {
                    observation: Some(observed),
                    ..self.controls_event()
                })
                .await
            }
            RequestKind::Model {
                legacy,
                requested,
                previous,
                ack,
            } => {
                let result = match outcome {
                    Ok(result) => self
                        .models
                        .confirm(legacy, requested, result)
                        .map_err(ControlError::Failed),
                    Err(e) if e.code == -32601 => {
                        self.models.method_missing(legacy);
                        Err(ControlError::Invalid(
                            "agent does not support switching models",
                        ))
                    }
                    Err(e) => Err(ControlError::Failed(anyhow!(
                        "agent rejected model selection ({})",
                        e.code
                    ))),
                };
                self.turn = previous;
                // Release before publishing a selectable chip or accepting a
                // follow-up immediately after the caller sees success.
                drop(pending._permit);
                self.commit(self.controls_event()).await?;
                let _ = ack.send(result);
                Ok(())
            }
        }
    }
}

fn reject(ack: Ack, error: ControlError) -> Result<()> {
    let _ = ack.send(Err(error));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_legacy_setter_commits_read_only_chip_before_returning_error() -> Result<()> {
        let root = tempfile::tempdir()?;
        let models = Models::from_session(&mut json!({"models": {
            "currentModelId":"a", "availableModels":[
                {"modelId":"a","name":"First"}, {"modelId":"b","name":"Second"}
            ]
        }}))?;
        let (mut actor, mut events) = Actor::new(
            "session".into(),
            models,
            fs::Root::open(root.path().into())?,
            root.path(),
        );
        let mut outgoing = Vec::new();
        let (ack, mut received) = oneshot::channel();
        actor
            .set_model(
                &mut Wire::new(tokio::io::empty(), &mut outgoing),
                "b".into(),
                Arc::new(Semaphore::new(1)).try_acquire_owned()?,
                ack,
            )
            .await?;
        let request: Value = serde_json::from_slice(&outgoing)?;
        assert_eq!(request["method"], "session/set_model");
        assert_eq!(
            request["params"],
            json!({"sessionId":"session","modelId":"b"})
        );
        let switching = events.try_recv()?.controls.unwrap();
        assert_eq!(switching.turn, TurnState::SwitchingModel);
        assert_eq!(switching.model.unwrap().current, "a");
        let peer = Message::Response {
            id: Id::Number(request["id"].as_u64().unwrap().into()),
            outcome: Err(rpc::Error {
                code: -32601,
                message: "Method not found".into(),
            }),
        };
        let mut wire = Wire::new(tokio::io::empty(), tokio::io::sink());
        let apply = async {
            let event = events.recv().await.unwrap();
            let controls = event.controls.unwrap();
            assert_eq!(controls.turn, TurnState::Ready);
            let model = controls.model.unwrap();
            assert_eq!(model.current, "a");
            assert_eq!(
                model
                    .choices
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>(),
                ["First"]
            );
            assert!(matches!(
                received.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            event.applied.unwrap().send(()).unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(2), async {
            tokio::join!(actor.receive(&mut wire, peer), apply)
        })
        .await?;
        result?;
        assert!(matches!(
            received.try_recv()?,
            Err(ControlError::Invalid(_))
        ));
        Ok(())
    }
    #[tokio::test]
    async fn a_between_turns_permission_blocks_input_but_can_be_answered() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut actor, mut events) = Actor::new(
            "autonomous".into(),
            Models::default(),
            fs::Root::open(root.path().into())?,
            root.path(),
        );
        let mut output = Vec::new();
        let mut wire = Wire::new(tokio::io::empty(), &mut output);
        actor
            .permission(
                &mut wire,
                Id::Text("ask".into()),
                json!({
                    "toolCall":{"toolCallId":"background-check"},
                    "options":[{"optionId":"no","name":"Skip","kind":"reject_once"}]
                }),
            )
            .await?;
        let event = events.try_recv()?;
        assert_eq!(event.controls.unwrap().turn, TurnState::AwaitingPermission);
        let key = event
            .changes
            .iter()
            .find_map(|c| match c {
                ConversationUpdate::Put { item } => match item.as_ref() {
                    ConversationItem::Permission { request_key, .. } => Some(*request_key),
                    _ => None,
                },
                _ => None,
            })
            .context("permission not in transcript")?;
        let (ack, reply) = oneshot::channel();
        actor
            .handle(
                &mut wire,
                Envelope {
                    command: Control::Prompt("must not start".into()),
                    ack,
                    permit: Some(Arc::new(Semaphore::new(1)).try_acquire_owned()?),
                },
            )
            .await?;
        assert!(matches!(reply.await?, Err(ControlError::Conflict(_))));
        let (ack, reply) = oneshot::channel();
        let (answered, ()) = tokio::join!(actor.answer(&mut wire, key, "no".into(), ack), async {
            let event = events.recv().await.unwrap();
            assert_eq!(event.controls.unwrap().turn, TurnState::Ready);
            event.applied.unwrap().send(()).unwrap();
        });
        answered?;
        assert!(reply.await?.is_ok());
        let response: Value = serde_json::from_slice(&output)?;
        assert_eq!(response["id"], "ask");
        assert_eq!(
            response["result"],
            json!({"outcome":{"outcome":"selected","optionId":"no"}})
        );
        Ok(())
    }

    #[tokio::test]
    async fn permission_crossing_cancel_is_never_published_as_actionable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut actor, mut events) = Actor::new(
            "session".into(),
            Models::default(),
            fs::Root::open(root.path().into())?,
            root.path(),
        );
        actor.turn = TurnState::Cancelling { turn_id: 42 };
        let mut outgoing = Vec::new();
        actor
            .receive(
                &mut Wire::new(tokio::io::empty(), &mut outgoing),
                Message::Call {
                    id: Some(Id::Text("001".into())),
                    method: "session/request_permission".into(),
                    params: json!({"sessionId":"session","toolCall":{"toolCallId":"edit"},
                    "options":[{"optionId":"yes","kind":"allow_once","name":"Allow"}]}),
                },
            )
            .await?;
        let reply: Value = serde_json::from_slice(&outgoing)?;
        assert_eq!(reply["id"], "001");
        assert_eq!(reply["result"], json!({"outcome":{"outcome":"cancelled"}}));
        let changes = events.try_recv()?.changes;
        let permissions: Vec<_> = changes
            .iter()
            .filter_map(|change| {
                if let ConversationUpdate::Put { item } = change
                    && let ConversationItem::Permission { outcome, .. } = item.as_ref()
                {
                    Some(outcome.as_ref())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(permissions, [Some(&PermissionOutcome::Cancelled)]);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dismissing_a_permission_revokes_the_key_without_writing_to_the_agent() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, duplex, split};

        timeout(Duration::from_secs(2), async {
            let root = tempfile::tempdir()?;
            let (actor, mut events) = Actor::new(
                "session".into(),
                Models::default(),
                fs::Root::open(root.path().into())?,
                root.path(),
            );
            let child = Command::new("sleep").arg("30").kill_on_drop(true).spawn()?;
            let (local, peer) = duplex(2048);
            let (rx, tx) = split(local);
            let (peer_rx, mut peer_tx) = split(peer);
            let mut peer_rx = BufReader::new(peer_rx);
            let host = Host::serve(
                Process {
                    child: Some(child),
                    runtime: Handle::current(),
                },
                Wire::new(BufReader::new(rx), tx),
                actor,
            );
            events.recv().await.context("agent did not start")?;
            let permission = json!({
                "jsonrpc":"2.0","id":"ask","method":"session/request_permission",
                "params":{"sessionId":"session","toolCall":{"toolCallId":"edit"},
                "options":[{"optionId":"yes","kind":"allow_once","name":"Allow"}]}
            });
            peer_tx
                .write_all(format!("{permission}\n").as_bytes())
                .await?;
            let event = events
                .recv()
                .await
                .context("permission was not published")?;
            let keys = event.controls.unwrap().permission_keys.unwrap();
            let [key] = keys.as_slice() else {
                panic!("expected one actionable request");
            };
            assert!(event.changes.iter().any(|change| {
                matches!(change, ConversationUpdate::Put { item }
                    if matches!(item.as_ref(), ConversationItem::Permission {
                        request_key, outcome: None, ..
                    } if request_key == key))
            }));
            assert!(host.settlement_status().pending);
            host.dismiss_permissions();
            assert!(!host.settlement_status().pending);
            assert!(matches!(
                host.control(Control::AnswerPermission {
                    request_key: *key,
                    option_id: "yes".into(),
                })
                .await,
                Err(ControlError::Conflict(_))
            ));

            let sent = tokio::spawn(host.control(Control::Prompt("new message".into())));
            let mut line = String::new();
            peer_rx.read_line(&mut line).await?;
            let request: Value = serde_json::from_str(&line)?;
            // The next wire output is a new prompt, not an answer or a
            // cancellation. The original connection remains available.
            assert_eq!(request["method"], "session/prompt");
            let event = events
                .recv()
                .await
                .context("new prompt was not published")?;
            event.applied.unwrap().send(()).unwrap();
            assert!(sent.await?.is_ok());
            host.close().await
        })
        .await?
    }
}
