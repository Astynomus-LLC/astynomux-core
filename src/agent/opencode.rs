use serde_json::Value;

use super::{Adapter, AgentState, Observation};

pub struct OpenCode;

// `run --format json` and the session-filtered plugin bus publish the same
// part. A tool-calling step is not a finished task, even if its tool succeeded.
fn step(part: &Value, session: &str) -> Option<Observation> {
    use AgentState::*;
    if part.get("sessionID")?.as_str()? != session {
        return None;
    }
    Some(match part.get("type")?.as_str()? {
        "step-start" => Observation::new(Working),
        "step-finish" => match part.get("reason")?.as_str()? {
            "stop" => Observation::new(Done),
            "length" => Observation::reason(Blocked, "Output limit reached"),
            "content-filter" => Observation::reason(Blocked, "Content filter"),
            "error" => Observation::reason(Error, "Model request failed"),
            _ => return None,
        },
        _ => return None,
    })
}

impl Adapter for OpenCode {
    type Input = Value;

    fn observe(&self, event: &Value) -> Option<Observation> {
        use AgentState::*;
        let kind = event.get("type")?.as_str()?;
        let props = event.get("properties").unwrap_or(event);
        let session = props.get("sessionID")?.as_str()?;
        if session.is_empty() {
            return None;
        }
        Some(match kind {
            "step_start" if props["part"]["type"] == "step-start" => {
                return step(&props["part"], session);
            }
            "step_finish" if props["part"]["type"] == "step-finish" => {
                return step(&props["part"], session);
            }
            "message.part.updated" => return step(&props["part"], session),
            "permission.asked" | "permission.v2.asked" => {
                Observation::reason(WaitingForInput, "Permission requested")
            }
            "question.asked" | "question.v2.asked" => {
                Observation::reason(WaitingForInput, "Question")
            }
            "permission.replied" | "permission.v2.replied" => match props["reply"].as_str()? {
                "once" | "always" => Observation::new(Working),
                "reject" => Observation::reason(Blocked, "Permission denied"),
                _ => return None,
            },
            "question.replied" | "question.v2.replied" => Observation::new(Working),
            "question.rejected" | "question.v2.rejected" => {
                Observation::reason(Blocked, "Question declined")
            }
            // The bus sends another busy status *after* step-finish, then idle
            // even on failure. Only an actual step/reply establishes activity.
            "session.status" if props["status"]["type"] == "retry" => {
                Observation::reason(Blocked, "Retry scheduled")
            }
            "error" | "session.error" if props["error"].is_object() => {
                match props["error"]["name"].as_str()? {
                    "MessageAbortedError" => Observation::reason(Blocked, "Interrupted"),
                    "ContentFilterError" => Observation::reason(Blocked, "Content filter"),
                    _ => Observation::reason(Error, "Session failed"),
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
    fn scoped_callbacks_do_not_leak_tool_arguments_or_claim_intermediate_completion() {
        use AgentState::*;
        let events = [
            json!({"type":"step_start","sessionID":"s","part":{"type":"step-start","sessionID":"s"}}),
            json!({"type":"permission.asked","properties":{"sessionID":"s","id":"per_1","patterns":["/private/*"]}}),
            json!({"type":"message.part.updated","properties":{"sessionID":"s","part":{"sessionID":"child","type":"step-finish","reason":"stop"}}}),
            json!({"type":"permission.replied","properties":{"sessionID":"s","requestID":"per_1","reply":"once"}}),
            json!({"type":"step_finish","sessionID":"s","part":{"sessionID":"s","type":"step-finish","reason":"tool-calls"}}),
            json!({"type":"message.part.updated","properties":{"sessionID":"s","part":{"sessionID":"s","type":"step-finish","reason":"stop"}}}),
            json!({"type":"session.status","properties":{"sessionID":"s","status":{"type":"busy"}}}),
        ];
        let observations: Vec<_> = events.iter().filter_map(|e| OpenCode.observe(e)).collect();
        assert_eq!(
            observations[1].detail.as_deref(),
            Some("Permission requested")
        );
        let states: Vec<_> = observations.into_iter().map(|o| o.state).collect();
        assert_eq!(states, [Working, WaitingForInput, Working, Done]);
    }

    #[test]
    fn only_a_scoped_failure_changes_state_and_idle_does_not_hide_it() {
        let error = json!({"name":"APIError","data":{"message":"secret"}});
        let status = |e: Value| OpenCode.observe(&e).map(|o| o.state);
        assert_eq!(
            status(json!({"type":"session.error","properties":{"error":error}})),
            None
        );
        assert_eq!(
            status(
                json!({"type":"session.status","properties":{"sessionID":"s","status":{"type":"retry","attempt":1,"message":"secret"}}})
            ),
            Some(AgentState::Blocked)
        );
        assert_eq!(
            status(json!({"type":"error","sessionID":"s","error":error})),
            Some(AgentState::Error)
        );
        assert_eq!(
            status(
                json!({"type":"session.status","properties":{"sessionID":"s","status":{"type":"idle"}}})
            ),
            None
        );
    }
}
