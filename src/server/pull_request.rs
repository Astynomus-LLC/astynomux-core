use anyhow::{Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::{
    github_cli::{GitHubCli, validate_repository},
    protocol::PullRequestLink,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PullState {
    Open,
    Closed(u64),
    Merged(u64),
}

pub(super) fn validate(link: &PullRequestLink) -> Result<()> {
    validate_repository(&link.repository)?;
    ensure!(link.number > 0, "Invalid GitHub pull request number");
    Ok(())
}

#[derive(Deserialize)]
struct NumberedPull {
    number: u64,
    base: Base,
    state: String,
    closed_at: Option<DateTime<Utc>>,
    merged_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct Base {
    repo: Repository,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

fn epoch_ms(time: DateTime<Utc>) -> Result<u64> {
    let ms = time.timestamp_millis();
    ensure!(ms >= 0, "GitHub pull request timestamp precedes the epoch");
    Ok(ms as u64)
}

impl NumberedPull {
    fn classify(self, link: &PullRequestLink) -> Result<PullState> {
        ensure!(
            self.number == link.number
                && self
                    .base
                    .repo
                    .full_name
                    .eq_ignore_ascii_case(&link.repository),
            "GitHub response does not match the linked pull request"
        );
        match (self.state.as_str(), self.merged_at, self.closed_at) {
            ("open", None, None) => Ok(PullState::Open),
            ("closed", Some(merged), _) => Ok(PullState::Merged(epoch_ms(merged)?)),
            ("closed", None, Some(closed)) => Ok(PullState::Closed(epoch_ms(closed)?)),
            _ => bail!("GitHub did not report a consistent pull request state"),
        }
    }
}

pub(super) async fn observe(link: &PullRequestLink) -> Result<PullState> {
    validate(link)?;
    let gh = GitHubCli::new()?;
    let mut request = gh.request(&link.repository);
    request.args(["--method", "GET"]);
    request.arg(format!("repos/{}/pulls/{}", link.repository, link.number));
    let response: NumberedPull = GitHubCli::json(&mut request).await?;
    response.classify(link)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn link() -> PullRequestLink {
        PullRequestLink {
            repository: "AcmeInc/tool.rs".into(),
            number: 42,
        }
    }

    fn response(state: &str, closed_at: Option<&str>, merged_at: Option<&str>) -> Value {
        json!({
            "number": 42,
            "base": {"repo": {"full_name": "acmeinc/Tool.rs"}},
            "head": {"repo": {"full_name": "contributor/fork"}},
            "state": state,
            "closed_at": closed_at,
            "merged_at": merged_at,
        })
    }

    fn classify(response: Value) -> Result<PullState> {
        serde_json::from_value::<NumberedPull>(response)?.classify(&link())
    }

    #[test]
    fn prevents_links_that_are_not_literal_repository_paths_and_numbers() {
        assert!(validate(&link()).is_ok());
        for repository in [
            "",
            "https://github.com/acme/tool",
            "acme@github.com/tool",
            "acme/tool/extra",
            "acme/tool?state=open",
            "acme/to%6fl",
            "acme/..",
            "acme/.",
            "acme/",
            "/tool",
            "-acme/tool",
            "acme/tool\n",
            "acme/tool#fragment",
            "acme/工具",
        ] {
            assert!(
                validate(&PullRequestLink {
                    repository: repository.into(),
                    number: 42,
                })
                .is_err(),
                "{repository:?}"
            );
        }
        assert!(
            validate(&PullRequestLink {
                number: 0,
                ..link()
            })
            .is_err()
        );
    }

    #[test]
    fn observes_exact_event_time_and_does_not_treat_closures_as_merges() {
        assert_eq!(
            classify(response("open", None, None)).unwrap(),
            PullState::Open
        );
        let closed = Some("2025-01-01T00:00:02Z");
        assert_eq!(
            classify(response("closed", closed, None)).unwrap(),
            PullState::Closed(1_735_689_602_000)
        );
        assert_eq!(
            classify(response("closed", closed, Some("2025-01-01T00:00:01.750Z"))).unwrap(),
            PullState::Merged(1_735_689_601_750)
        );
    }

    #[test]
    fn refuses_other_pulls_and_unconfirmed_terminal_states() {
        let valid_time = Some("2025-01-01T00:00:00Z");
        let mut wrong_number = response("closed", valid_time, None);
        wrong_number["number"] = json!(43);
        let mut wrong_repository = response("closed", valid_time, None);
        wrong_repository["base"]["repo"]["full_name"] = json!("redirected/tool.rs");
        let mut without_base = response("closed", valid_time, None);
        without_base["base"]["repo"] = Value::Null;
        for rejected in [
            wrong_number,
            wrong_repository,
            without_base,
            response("open", valid_time, None),
            response("closed", None, None),
            response("closed", Some("not a timestamp"), None),
            response("closed", Some("1969-12-31T23:59:59Z"), None),
            response("unknown", valid_time, None),
        ] {
            assert!(classify(rejected).is_err());
        }
    }
}
