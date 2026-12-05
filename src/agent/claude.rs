use serde_json::Value;

use super::{Adapter, AgentState, Observation};

pub struct Claude;

impl Adapter for Claude {
    type Input = Value;

    fn observe(&self, input: &Value) -> Option<Observation> {
        use AgentState::*;

        // agent_type alone can identify the primary session started with --agent.
        if !input["agent_id"].is_null() {
            return None;
        }
        Some(match input["hook_event_name"].as_str()? {
            "UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "ElicitationResult" => {
                Observation::new(Working)
            }
            "PostToolUseFailure" if input["is_interrupt"] != true => Observation::new(Working),
            "PermissionRequest" => Observation::reason(WaitingForInput, "permission requested"),
            "Elicitation" => Observation::reason(WaitingForInput, "input requested"),
            "Notification" => match input["notification_type"].as_str()? {
                "permission_prompt" => Observation::reason(WaitingForInput, "permission requested"),
                "elicitation_dialog" | "elicitation_url_dialog" => {
                    Observation::reason(WaitingForInput, "input requested")
                }
                _ => return None,
            },
            "Stop" => Observation::new(Done),
            "StopFailure" => match input["error"].as_str()? {
                "rate_limit" => Observation::reason(Blocked, "rate limit"),
                "account_on_hold" | "billing_error" => {
                    Observation::reason(Blocked, "account limit")
                }
                _ => Observation::reason(Error, "turn failed"),
            },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn foreground_approval_is_not_a_tool_argument_or_a_background_notification() {
        let mut event = json!({"hook_event_name":"PermissionRequest", "agent_type":"reviewer",
            "tool_name":"private_tool_name", "tool_input":{"command":"secret"}});
        let approval = Claude.observe(&event).unwrap();
        assert_eq!(approval.state, AgentState::WaitingForInput);
        assert_eq!(approval.detail.as_deref(), Some("permission requested"));
        event["agent_id"] = json!("child");
        assert!(Claude.observe(&event).is_none());
        for kind in ["agent_needs_input", "agent_completed", "idle_prompt"] {
            assert!(
                Claude
                    .observe(&json!({"hook_event_name":"Notification",
                "notification_type":kind, "message":"Permission requested"}))
                    .is_none()
            );
        }
    }

    #[test]
    fn only_the_foreground_turn_finishes_or_fails() {
        let observe = |input| Claude.observe(&input).map(|o| o.state);
        assert_eq!(observe(json!({"hook_event_name":"SubagentStop"})), None);
        assert_eq!(
            observe(json!({"hook_event_name":"Stop"})),
            Some(AgentState::Done)
        );
        assert_eq!(
            observe(json!({"hook_event_name":"PostToolUseFailure"})),
            Some(AgentState::Working)
        );
        assert_eq!(
            observe(json!({"hook_event_name":"PostToolUseFailure", "is_interrupt":true})),
            None
        );
        assert_eq!(
            observe(json!({"hook_event_name":"StopFailure", "error":"rate_limit"})),
            Some(AgentState::Blocked)
        );
        assert_eq!(
            observe(json!({"hook_event_name":"StopFailure", "error":"server_error"})),
            Some(AgentState::Error)
        );
    }
}
