use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

pub(super) const COMMAND: &str = "item/commandExecution/requestApproval";
pub(super) const EDIT: &str = "item/fileChange/requestApproval";
pub(super) const PROFILE: &str = "item/permissions/requestApproval";

struct OptionRow {
    id: String,
    label: String,
    kind: &'static str,
    response: Value,
}

pub(super) struct Approval {
    pub id: Value,
    rows: Vec<OptionRow>,
    profile: bool,
}

impl Approval {
    pub fn new(id: Value, method: &str, p: &Value) -> Result<Self> {
        let mut this = Self {
            id,
            rows: Vec::new(),
            profile: method == PROFILE,
        };
        if this.profile {
            // Never manufacture rights not in the request. In particular, declining
            // a RequestPermissions callback returns an empty profile, not a decision.
            let profile = p["permissions"]
                .as_object()
                .context("missing requested permissions")?;
            ensure!(
                profile
                    .keys()
                    .all(|k| matches!(k.as_str(), "fileSystem" | "network")),
                "unknown permission class"
            );
            for (scope, label, kind) in [
                (
                    "turn",
                    "Allow requested permissions for this turn",
                    "allow_once",
                ),
                (
                    "session",
                    "Allow requested permissions for this session",
                    "allow_always",
                ),
            ] {
                this.push(
                    scope,
                    label.into(),
                    kind,
                    json!({"permissions":profile,"scope":scope}),
                );
            }
            this.push(
                "decline",
                "Grant no additional permissions".into(),
                "reject_once",
                json!({"permissions":{},"scope":"turn"}),
            );
        } else {
            let decisions = match p.get("availableDecisions").filter(|v| !v.is_null()) {
                Some(v) => v.as_array().context("invalid availableDecisions")?.clone(),
                None if method == EDIT => vec![
                    json!("accept"),
                    json!("acceptForSession"),
                    json!("decline"),
                    json!("cancel"),
                ],
                None => default_command_decisions(p),
            };
            for decision in decisions {
                let human = p["kind"] == "humanCommand";
                if human && !matches!(decision.as_str(), Some("accept" | "decline" | "cancel")) {
                    continue;
                }
                let (id, label, kind) = match decision.as_str() {
                    Some("accept") => ("accept".into(), "Allow once".into(), "allow_once"),
                    Some("acceptForSession") => (
                        "acceptForSession".into(),
                        "Allow for this session".into(),
                        "allow_always",
                    ),
                    Some("decline") => (
                        "decline".into(),
                        "Decline and continue".into(),
                        "reject_once",
                    ),
                    Some("cancel") => (
                        "cancel".into(),
                        "Decline and interrupt turn".into(),
                        "reject_once",
                    ),
                    None if method == COMMAND => {
                        if let Some(prefix) = decision
                            .pointer("/acceptWithExecpolicyAmendment/execpolicy_amendment")
                            .and_then(Value::as_array)
                        {
                            ensure!(
                                !prefix.is_empty() && prefix.iter().all(Value::is_string),
                                "invalid command prefix"
                            );
                            (
                                decision.to_string(),
                                format!(
                                    "Allow and save command prefix {}",
                                    Value::Array(prefix.clone())
                                ),
                                "allow_always",
                            )
                        } else if let Some(rule) = decision
                            .pointer("/applyNetworkPolicyAmendment/network_policy_amendment")
                        {
                            let host =
                                rule["host"].as_str().context("missing network rule host")?;
                            let (label, kind) = match rule["action"].as_str() {
                                Some("allow") => ("Allow", "allow_always"),
                                Some("deny") => ("Deny", "reject_always"),
                                _ => continue,
                            };
                            (
                                decision.to_string(),
                                format!("{label} and save network rule for {host}"),
                                kind,
                            )
                        } else {
                            continue;
                        }
                    }
                    _ => continue,
                };
                this.push(&id, label, kind, json!({"decision":decision}));
            }
        }
        ensure!(
            !this.rows.is_empty(),
            "no supported approval decisions offered"
        );
        Ok(this)
    }

    fn push(&mut self, id: &str, label: String, kind: &'static str, response: Value) {
        if !self.rows.iter().any(|r| r.id == id) {
            self.rows.push(OptionRow {
                id: id.into(),
                label,
                kind,
                response,
            });
        }
    }

    pub fn options(&self) -> Value {
        self.rows
            .iter()
            .map(|r| json!({"optionId":r.id,"name":r.label,"kind":r.kind}))
            .collect()
    }

    pub fn answer(self, outcome: &Value) -> Result<Value> {
        match outcome["outcome"].as_str() {
            Some("selected") => self
                .rows
                .into_iter()
                .find(|r| outcome["optionId"] == r.id)
                .map(|r| r.response)
                .context("unoffered approval choice"),
            Some("cancelled") if self.profile => Ok(json!({"permissions":{},"scope":"turn"})),
            Some("cancelled") => self
                .rows
                .into_iter()
                .find(|r| r.id == "cancel")
                .map(|r| r.response)
                .context("approval withdrawn"),
            _ => bail!("approval not selected"),
        }
    }
}

// Older servers omit availableDecisions. This is the native protocol's
// ExecApprovalRequestEvent::default_available_decisions, not the union of all
// enum variants. An explicitly empty array must never enter this fallback.
fn default_command_decisions(p: &Value) -> Vec<Value> {
    let mut v = vec![json!("accept")];
    if p["kind"] == "humanCommand" {
        v.push(json!("decline"));
    } else if !p["networkApprovalContext"].is_null() {
        v.push(json!("acceptForSession"));
        if let Some(rule) = p["proposedNetworkPolicyAmendments"]
            .as_array()
            .and_then(|rules| rules.iter().find(|r| r["action"] == "allow"))
        {
            v.push(json!({"applyNetworkPolicyAmendment":{"network_policy_amendment":rule}}));
        }
    } else if p["additionalPermissions"].is_null()
        && let Some(prefix) = p["proposedExecpolicyAmendment"].as_array()
    {
        v.push(json!({"acceptWithExecpolicyAmendment":{"execpolicy_amendment":prefix}}));
    }
    v.push(json!("cancel"));
    v
}
