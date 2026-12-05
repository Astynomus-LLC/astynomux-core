use serde_json::Value;

use super::{Adapter, AgentState, Observation};

pub struct Pi;

impl Adapter for Pi {
    type Input = Value;

    fn observe(&self, event: &Value) -> Option<Observation> {
        use AgentState::*;
        Some(match event.get("type")?.as_str()? {
            "agent_start" | "turn_start" => Observation::new(Working),
            // Only the ask tool necessarily requests operator input. A failed or
            // pending ordinary tool call is not evidence the *agent* is blocked.
            "tool_execution_start" if event["toolName"] == "ask" => {
                Observation::reason(WaitingForInput, "Question")
            }
            "tool_execution_end" if event["toolName"] == "ask" => Observation::new(Working),
            "extension_ui_request" => match event.get("method")?.as_str()? {
                "select" | "confirm" | "input" | "editor" | "form" | "ask" => {
                    Observation::reason(WaitingForInput, "Input requested")
                }
                _ => return None,
            },
            "auto_retry_start" => Observation::reason(Blocked, "Retry scheduled"),
            "auto_retry_end" if event["success"] == false => {
                Observation::reason(Error, "Retry failed")
            }
            "agent_end" => {
                // The session stream uses isTerminal; omp's extension callback
                // uses willContinue, upstream Pi uses willRetry. A background
                // wait yields to outside work, not necessarily to an operator.
                if event["awaitingAsyncWork"] == true {
                    return Some(Observation::reason(Blocked, "Awaiting background work"));
                }
                if event["isTerminal"] == false
                    || event["willContinue"] == true
                    || event["willRetry"] == true
                {
                    return None;
                }
                // Extension messages may contain old cycles; don't search the
                // transcript for a previous success or failure. RPC can omit
                // already-streamed messages; an empty list proves no outcome.
                let last = event.get("messages")?.as_array()?.last()?;
                if last["role"] != "assistant" {
                    return None;
                }
                match last.get("stopReason")?.as_str()? {
                    "stop" => Observation::new(Done),
                    "error" => Observation::reason(Error, "Model request failed"),
                    "length" => Observation::reason(Blocked, "Output limit reached"),
                    "aborted" => Observation::reason(Blocked, "Interrupted"),
                    _ => return None,
                }
            }
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn observes_the_parent_turn_not_tool_output_or_child_lifecycle() {
        use AgentState::*;
        let events = [
            json!({"type":"session","version":3,"cwd":"/private"}),
            json!({"type":"agent_start"}),
            json!({"type":"tool_execution_start","toolName":"ask","args":{"form":"secret"}}),
            json!({"type":"subagent_event","event":{"type":"agent_start"}}),
            json!({"type":"extension_ui_request","method":"setStatus","text":"working"}),
            json!({"type":"tool_execution_end","toolName":"ask","result":{"content":[]}}),
            json!({"type":"turn_end","message":{"role":"assistant","stopReason":"toolUse"}}),
            json!({"type":"agent_end","isTerminal":false,"awaitingAsyncWork":true,"messages":[]}),
            json!({"type":"turn_start"}),
            json!({"type":"agent_end","isTerminal":true,"messages":[{"role":"assistant","stopReason":"stop"}]}),
        ];
        let states: Vec<_> = events
            .iter()
            .filter_map(|e| Pi.observe(e))
            .map(|o| o.state)
            .collect();
        assert_eq!(
            states,
            [Working, WaitingForInput, Working, Blocked, Working, Done]
        );
    }

    #[test]
    fn continued_or_stale_outcomes_do_not_finish_the_pane() {
        let messages = json!([{"role":"assistant","stopReason":"error","errorMessage":"private"}]);
        for continued in ["willContinue", "willRetry"] {
            assert!(
                Pi.observe(&json!({"type":"agent_end",(continued):true,"messages":messages}))
                    .is_none()
            );
        }
        assert!(Pi.observe(&json!({"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop"},{"role":"user"}]})).is_none());
        let o = Pi
            .observe(&json!({"type":"agent_end","messages":messages}))
            .unwrap();
        assert_eq!(o.state, AgentState::Error);
        assert_eq!(o.detail.as_deref(), Some("Model request failed"));
    }
}
