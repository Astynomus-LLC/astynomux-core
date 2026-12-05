//! Model selection is a projection of the session's advertised state, not a
//! guess based on the executable name, launch arguments, or slash commands.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;

use crate::conversation::{ModelChoice, ModelState};

#[derive(Debug)]
pub(super) enum Setter {
    Config(String),
    Legacy,
}

#[derive(Debug)]
pub(super) struct Offer {
    pub setter: Setter,
    pub state: Arc<ModelState>,
}

#[derive(Debug, Default)]
pub(super) struct Models {
    pub offer: Option<Offer>,
    // A fresh config_option_update reports values, not the availability of a
    // method already rejected as unknown on this connection.
    config_method_missing: bool,
}

#[derive(Deserialize)]
struct Choice {
    value: String,
    name: String,
}

impl From<Choice> for ModelChoice {
    fn from(c: Choice) -> Self {
        Self {
            id: c.value,
            name: c.name,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Select {
    Value(Choice),
    Group { options: Vec<Choice> },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    id: String,
    current_value: String,
    options: Option<Vec<Select>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Legacy {
    current_model_id: String,
    available_models: Option<Vec<LegacyChoice>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyChoice {
    model_id: String,
    name: String,
}

impl Models {
    pub fn from_session(session: &mut Value) -> Result<Self> {
        let mut models = Self::default();
        if session.get("configOptions").is_some_and(|v| !v.is_null()) {
            models.update_config(session)?;
        }
        if models.offer.is_none()
            && let Some(value) = session.get_mut("models").filter(|v| !v.is_null())
        {
            let legacy: Legacy = serde_json::from_value(value.take())?;
            models.offer = Some(Offer {
                setter: Setter::Legacy,
                state: Arc::new(ModelState {
                    current: legacy.current_model_id,
                    choices: legacy
                        .available_models
                        .unwrap_or_default()
                        .into_iter()
                        .map(|c| ModelChoice {
                            id: c.model_id,
                            name: c.name,
                        })
                        .collect(),
                }),
            });
        }
        Ok(models)
    }

    pub fn update_config(&mut self, report: &mut Value) -> Result<()> {
        let options = report
            .get_mut("configOptions")
            .and_then(Value::as_array_mut)
            .context("expected ACP configOptions array")?;
        // Categories are optional. Treat the conventional `model` id as a
        // fallback only if the agent has not assigned it a different meaning.
        let index = options
            .iter()
            .position(|v| v["type"] == "select" && v["category"] == "model")
            .or_else(|| {
                options.iter().position(|v| {
                    v["type"] == "select" && v["category"].is_null() && v["id"] == "model"
                })
            });
        if let Some(index) = index {
            let config: Config = serde_json::from_value(options[index].take())?;
            let mut choices = Vec::new();
            for option in config.options.unwrap_or_default() {
                match option {
                    Select::Value(value) => choices.push(value.into()),
                    Select::Group { options } => {
                        choices.extend(options.into_iter().map(ModelChoice::from))
                    }
                }
            }
            let mut state = ModelState {
                current: config.current_value,
                choices,
            };
            if self.config_method_missing {
                retain_current(&mut state);
            }
            self.offer = Some(Offer {
                setter: Setter::Config(config.id),
                state: Arc::new(state),
            });
        } else if matches!(
            self.offer.as_ref().map(|o| &o.setter),
            Some(Setter::Config(_))
        ) {
            // Each report is complete. Removal of the selected config means
            // it and its old choices are no longer advertised.
            self.offer = None;
        }
        Ok(())
    }

    pub fn selection(&self, requested: &str) -> Result<&Setter, super::ControlError> {
        use super::ControlError::{Conflict, Invalid};
        let offer = self
            .offer
            .as_ref()
            .ok_or(Invalid("agent did not report model selection"))?;
        if requested == offer.state.current {
            return Err(Conflict("model is already current"));
        }
        if !offer
            .state
            .choices
            .iter()
            .any(|choice| choice.id == requested)
        {
            return Err(Invalid("model was not offered by the agent"));
        }
        Ok(&offer.setter)
    }

    pub fn method_missing(&mut self, legacy: bool) {
        if !legacy {
            self.config_method_missing = true;
        }
        if let Some(offer) = &mut self.offer
            && matches!(offer.setter, Setter::Legacy) == legacy
        {
            retain_current(Arc::make_mut(&mut offer.state));
        }
    }

    pub fn confirm(&mut self, legacy: bool, requested: String, mut result: Value) -> Result<()> {
        if legacy {
            // The legacy session/set_model result is an empty object: that
            // correlated success IS the confirmation. Do not replace a newer
            // standard config report with the legacy projection.
            ensure!(result.is_object(), "invalid ACP set_model result");
            if let Some(offer) = &mut self.offer
                && matches!(offer.setter, Setter::Legacy)
            {
                Arc::make_mut(&mut offer.state).current = requested;
                return Ok(());
            }
        } else {
            self.update_config(&mut result)?;
        }
        ensure!(
            self.offer
                .as_ref()
                .is_some_and(|o| o.state.current == requested),
            "agent did not confirm requested model"
        );
        Ok(())
    }
}

fn retain_current(state: &mut ModelState) {
    state.choices.retain(|c| c.id == state.current);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_is_preferred_and_method_failure_stays_read_only_across_updates() -> Result<()> {
        let report = json!({"configOptions":[
            {"id":"other","category":"model_config","type":"select","currentValue":"x"},
            {"id":"engine","category":"model","type":"select","currentValue":"x","options":[
                {"group":"local","name":"Local","options":[{"value":"x","name":"First"},{"value":"y","name":"Second"}]}
            ]}
        ],"models":{"currentModelId":"legacy"}});
        let mut models = Models::from_session(&mut report.clone())?;
        let offer = models.offer.as_ref().unwrap();
        assert!(matches!(&offer.setter, Setter::Config(id) if id == "engine"));
        assert_eq!(offer.state.choices[1].id, "y");
        assert!(models.confirm(false, "y".into(), report.clone()).is_err());
        models.method_missing(false);
        let mut update = report;
        update["configOptions"][1]["currentValue"] = json!("y");
        models.update_config(&mut update)?;
        let state = &models.offer.as_ref().unwrap().state;
        assert_eq!(state.current, "y");
        assert_eq!(
            state
                .choices
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["Second"]
        );
        models.update_config(&mut json!({"configOptions":[]}))?;
        assert!(models.offer.is_none());
        Ok(())
    }
}
