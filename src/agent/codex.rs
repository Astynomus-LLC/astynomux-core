use serde_json::Value;

use super::{Adapter, AgentState, Observation};

pub struct Codex;

impl Adapter for Codex {
    type Input = Value;

    fn observe(&self, input: &Value) -> Option<Observation> {
        use AgentState::*;

        if let Some(hook) = input["hook_event_name"].as_str() {
            if !input["agent_id"].is_null() {
                return None;
            }
            return Some(match hook {
                "UserPromptSubmit" | "PreModelRequest" | "PreToolUse" | "PostToolUse" => {
                    Observation::new(Working)
                }
                "PermissionRequest" => Observation::reason(WaitingForInput, "permission requested"),
                "Stop" => Observation::new(Done),
                "Interrupt" => Observation::reason(Blocked, "turn interrupted"),
                _ => return None,
            });
        }
        if let Some(method) = input["method"].as_str() {
            return notification(method, &input["params"]);
        }
        Some(match input["type"].as_str()? {
            "event_msg" => return rollout(&input["payload"]),
            "turn.started" => Observation::new(Working),
            "turn.completed" => Observation::new(Done),
            "turn.failed" => Observation::reason(Error, "turn failed"),
            // Exec also emits `error` during retries; only turn.failed is terminal.
            _ => return None,
        })
    }
}

// App-server clients must select their foreground threadId before forwarding
// notifications: the server can multiplex several unrelated threads on stdio.
fn notification(method: &str, params: &Value) -> Option<Observation> {
    use AgentState::*;

    params["threadId"].as_str()?;
    Some(match method {
        "thread/status/changed" => {
            let status = &params["status"];
            match status["type"].as_str()? {
                "systemError" => Observation::reason(Error, "thread error"),
                "active" => {
                    let flags = status["activeFlags"].as_array()?;
                    if flags.iter().any(|flag| flag == "waitingOnApproval") {
                        Observation::reason(WaitingForInput, "permission requested")
                    } else if flags.iter().any(|flag| flag == "waitingOnUserInput") {
                        Observation::reason(WaitingForInput, "input requested")
                    } else if flags.is_empty() {
                        Observation::new(Working)
                    } else {
                        return None;
                    }
                }
                // idle can also mean no turn has ever run.
                _ => return None,
            }
        }
        "turn/completed" => match params["turn"]["status"].as_str()? {
            "completed" => Observation::new(Done),
            "failed" => Observation::reason(Error, "turn failed"),
            "interrupted" => Observation::reason(Blocked, "turn interrupted"),
            _ => return None,
        },
        _ => return None,
    })
}

fn rollout(payload: &Value) -> Option<Observation> {
    use AgentState::*;

    if !payload["root_turn_id"].is_null() && payload["root_turn_id"] != payload["turn_id"] {
        return None;
    }
    Some(match payload["type"].as_str()? {
        "task_started" | "turn_started" => Observation::new(Working),
        "task_complete" | "turn_complete" | "turn_aborted" if payload["error"].is_object() => {
            Observation::reason(Error, "turn failed")
        }
        "task_complete" | "turn_complete" => Observation::new(Done),
        "turn_aborted" => match payload["reason"].as_str()? {
            "interrupted" => Observation::reason(Blocked, "turn interrupted"),
            "budget_limited" => Observation::reason(Blocked, "budget limit"),
            _ => return None,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_rollout_completion_can_mean_failure_and_a_child_cannot_finish_the_pane() {
        let mut event = json!({"type":"event_msg", "payload":{"type":"task_complete",
            "root_turn_id":"parent", "turn_id":"child", "last_agent_message":"private"}});
        assert!(Codex.observe(&event).is_none());
        event["payload"]["turn_id"] = json!("parent");
        assert_eq!(Codex.observe(&event).unwrap().state, AgentState::Done);
        event["payload"]["error"] = json!({"message":"secret provider text"});
        let error = Codex.observe(&event).unwrap();
        assert_eq!(error.state, AgentState::Error);
        assert_eq!(error.detail.as_deref(), Some("turn failed"));
    }

    #[test]
    fn a_tool_attempt_is_not_a_permission_request_or_an_unsuccessful_turn() {
        for event in [
            json!({"type":"response_item", "payload":{"type":"function_call",
                "name":"request_user_input", "arguments":"{}"}}),
            json!({"type":"item.completed","item":{"type":"error","message":"private"}}),
            json!({"type":"error","message":"retrying"}),
            json!({"hook_event_name":"PermissionRequest","agent_id":"child"}),
        ] {
            assert!(Codex.observe(&event).is_none());
        }
        let observed = Codex
            .observe(&json!({"hook_event_name":"PermissionRequest",
            "tool_input":{"command":"private"}}))
            .unwrap();
        assert_eq!(observed.state, AgentState::WaitingForInput);
        assert_eq!(observed.detail.as_deref(), Some("permission requested"));
    }

    #[test]
    fn live_status_distinguishes_waiting_resumed_and_idle() {
        let status = |value| {
            Codex
                .observe(&json!({"method":"thread/status/changed",
                "params":{"threadId":"primary","status":value}}))
                .map(|o| o.state)
        };
        assert_eq!(
            status(json!({"type":"active","activeFlags":["waitingOnApproval"]})),
            Some(AgentState::WaitingForInput)
        );
        assert_eq!(
            status(json!({"type":"active","activeFlags":[]})),
            Some(AgentState::Working)
        );
        assert_eq!(
            status(json!({"type":"active","activeFlags":["future"]})),
            None
        );
        assert_eq!(status(json!({"type":"idle"})), None);
    }

    #[test]
    fn distinct_exec_and_rollout_envelopes_identify_the_primary_turn() {
        let state = |event| Codex.observe(&event).map(|o| o.state);
        assert_eq!(
            state(json!({"type":"turn.started"})),
            Some(AgentState::Working)
        );
        assert_eq!(
            state(json!({"type":"event_msg","payload":{"type":"task_started"}})),
            Some(AgentState::Working)
        );
        assert_eq!(
            state(json!({"type":"turn.failed","error":{"message":"upstream"}})),
            Some(AgentState::Error)
        );
        assert_eq!(
            state(
                json!({"type":"event_msg","payload":{"type":"turn_aborted","reason":"budget_limited"}})
            ),
            Some(AgentState::Blocked)
        );
    }
}
