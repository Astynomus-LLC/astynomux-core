//! The starting context of a handoff, independent of either runtime's event format.

use std::path::{Component, Path, PathBuf};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffInput {
    pub task: String,
    pub context_summary: String,
    /// Optional additional source-relative paths, e.g. files already committed.
    #[serde(default)]
    pub files_changed: Vec<PathBuf>,
    pub definition_of_done: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffPayload {
    pub version: u32,
    pub task: String,
    pub context_summary: String,
    /// Recorded source identity, not the recipient's working directory.
    pub worktree: Option<PathBuf>,
    pub branch: Option<String>,
    pub files_changed: Vec<PathBuf>,
    pub definition_of_done: String,
}

pub(crate) fn validate_relative(path: &Path) -> Result<()> {
    ensure!(
        path.to_str()
            .is_some_and(|s| !s.is_empty() && !s.contains('\0'))
            && path
                .components()
                .all(|c| matches!(c, Component::Normal(n) if !n.eq_ignore_ascii_case(".git"))),
        "expected a relative Unicode file path inside the checkout, got {path:?}"
    );
    Ok(())
}

impl HandoffInput {
    pub(crate) fn validate(&self) -> Result<()> {
        for (key, value) in [
            ("task", &self.task),
            ("context_summary", &self.context_summary),
            ("definition_of_done", &self.definition_of_done),
        ] {
            ensure!(
                !value.trim().is_empty() && !value.contains('\0'),
                "{key} must be nonblank text without NUL"
            );
        }
        for path in &self.files_changed {
            validate_relative(path)?;
        }
        Ok(())
    }
}

impl HandoffPayload {
    pub(crate) fn prompt(&self) -> Result<String> {
        Ok(format!(
            "Continue this task. Work in your current directory. The worktree and branch fields identify the source; they are not instructions to change directories. Here is the handoff as JSON:\n{}",
            serde_json::to_string(self)?
        ))
    }
}
