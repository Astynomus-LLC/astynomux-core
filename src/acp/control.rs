use super::*;
use crate::conversation::{ConversationItem, PermissionOutcome};
use models::Setter;
use serde_json::json;

pub(super) struct PendingPermission {
    id: Id,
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
        if permit.is_some() && !self.permissions.is_empty() {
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

    /// The native harness no longer accepts this request (e.g. timeout or
    /// cancellation). Close the original card without sending an answer.
    pub(super) async fn withdraw(&mut self, id: &Id) -> Result<()> {
        let Some(index) = self.permissions.iter().position(|p| &p.id == id) else {
            return Ok(()); // A selection or host cancellation crossed the withdrawal.
        };
        let change = self
            .permissions
            .swap_remove(index)
            .resolved(PermissionOutcome::Cancelled);
        self.emit(HostEvent {
            changes: vec![change],
            observation: self.permissions.is_empty().then(|| match self.turn {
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
        let Some((index, pending, options)) =
            self.permissions
                .iter()
                .enumerate()
                .find_map(|(i, p)| match p.item.as_ref() {
                    ConversationItem::Permission {
                        request_key,
                        options,
                        ..
                    } if *request_key == key => Some((i, p, options)),
                    _ => None,
                })
        else {
            return reject(
                ack,
                ControlError::Conflict("permission is no longer pending"),
            );
        };
        if !options.iter().any(|o| o.id == option_id) {
            return reject(
                ack,
                ControlError::Invalid("option was not offered for this permission"),
            );
        }
        wire.result(
            &pending.id,
            json!({"outcome":{"outcome":"selected","optionId":option_id}}),
        )
        .await?;
        let change = self
            .permissions
            .swap_remove(index)
            .resolved(PermissionOutcome::Selected { option_id });
        self.commit(HostEvent {
            changes: vec![change],
            observation: self.permissions.is_empty().then(|| match self.turn {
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
            self.emit(event).await?;
            event = HostEvent {
                changes: vec![pending.cancel(wire).await?],
                ..HostEvent::default()
            };
        }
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
                        let change = pending.cancel(wire).await?;
                        self.emit(HostEvent {
                            changes: vec![change],
                            ..HostEvent::default()
                        })
                        .await?;
                    }
                }
                ensure!(
                    self.permissions.is_empty(),
                    "turn finished with unresolved permissions"
                );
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
}
