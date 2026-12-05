//! Version 1 local run declaration. The clock is UTC; the task is one literal argv element.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use croner::Cron;
use serde::{Deserialize, Serialize};

use crate::{agent, worktree};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub version: u32,
    pub name: String,
    pub cron: String,
    pub harness: String,
    pub task: String,
    pub repo: PathBuf,
}

impl Schedule {
    pub(crate) fn validate(&self) -> Result<Cron> {
        ensure!(
            self.version == 1,
            "unsupported schedule version {}",
            self.version
        );
        worktree::validate_name(&self.name)?;
        // Reserve room for the UTC slot suffix in the generated session/branch name.
        ensure!(
            self.name.len() <= 48,
            "schedule name must be at most 48 bytes"
        );
        ensure!(
            agent::native(&self.harness).is_some(),
            "unknown schedule harness {:?}",
            self.harness
        );
        ensure!(
            !self.task.trim().is_empty() && !self.task.contains('\0'),
            "schedule task is empty or contains NUL"
        );
        ensure!(
            self.repo
                .to_str()
                .is_some_and(|s| !s.is_empty() && !s.contains('\0')),
            "schedule repo must be a nonempty UTF-8 path without NUL"
        );
        ensure!(
            matches!(self.cron.split_whitespace().count(), 5 | 6),
            "cron requires five fields, or six with leading seconds"
        );
        self.cron
            .parse()
            .with_context(|| format!("invalid cron expression {:?}", self.cron))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn next(expression: &str, after: &str) -> String {
        let schedule = Schedule {
            version: 1,
            name: "job".into(),
            cron: expression.into(),
            harness: "pi".into(),
            task: "work".into(),
            repo: "repo".into(),
        };
        let after = after.parse::<DateTime<Utc>>().unwrap();
        schedule
            .validate()
            .unwrap()
            .find_next_occurrence(&after, false)
            .unwrap()
            .to_rfc3339()
    }

    #[test]
    fn civil_clock_uses_utc_minutes_sunday_zero_and_dom_or_dow() {
        assert_eq!(
            next("*/15 9-10 * * 0", "2026-05-17T09:45:00Z"),
            "2026-05-17T10:00:00+00:00"
        );
        // Monday 18th matches DOW even though it is not the first of the month.
        assert_eq!(
            next("0 8 1 * MON", "2026-05-17T22:00:00Z"),
            "2026-05-18T08:00:00+00:00"
        );
        assert_eq!(
            next("*/5 * * * * *", "2026-05-17T23:59:57Z"),
            "2026-05-18T00:00:00+00:00"
        );
    }
}
