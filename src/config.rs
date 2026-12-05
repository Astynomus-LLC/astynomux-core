//! Shared daemon/client configuration. Relative settings are relative to the TOML file.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::{MAX_SCROLLBACK_LINES, SCROLLBACK_LIMIT};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, Table, Value};

use crate::{agent, schedule::Schedule};

#[derive(Copy, Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SettlingRules {
    /// Zero disables inactivity-based settling.
    pub inactivity_days: u32,
    pub settle_closed_pr: bool,
    pub cleanup_merged_pr: bool,
    /// None disables time-based cleanup; zero allows it after Undo expires.
    pub cleanup_after_days: Option<u32>,
}

impl Default for SettlingRules {
    fn default() -> Self {
        Self {
            inactivity_days: 3,
            settle_closed_pr: true,
            cleanup_merged_pr: true,
            cleanup_after_days: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub socket_path: PathBuf,
    pub data_dir: PathBuf,
    pub scrollback_lines: usize,
    /// Bare shell commands eligible for native rendering when the desktop enables it.
    pub intercept_harnesses: Vec<String>,
    pub harnesses: BTreeMap<String, Vec<String>>,
    pub schedules: Vec<Schedule>,
    pub settling: SettlingRules,
    pub config_path: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    data_dir: Option<PathBuf>,
    socket_path: Option<PathBuf>,
    daemon_binary: Option<PathBuf>,
    scrollback_lines: Option<usize>,
    intercept_harnesses: Option<Vec<String>>,
    #[serde(default)]
    harnesses: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    schedules: Vec<Schedule>,
    #[serde(default)]
    settling: SettlingRules,
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        Self::load_for_launch(path).map(|(config, _)| config)
    }

    /// Read the same strict TOML once, retaining the optional client-side
    /// executable override without putting process-launch policy into Config.
    pub fn load_for_launch(path: Option<&Path>) -> Result<(Self, Option<PathBuf>)> {
        let home = || home::home_dir().context("cannot locate the user's home directory");
        let file = match path {
            Some(path) => std::path::absolute(path)?,
            None => home()?.join(".config/astynomux/config.toml"),
        };
        let parse = || -> Result<(Self, Option<PathBuf>)> {
            let settings = match fs::read_to_string(&file) {
                Ok(text) => toml::from_str::<Settings>(&text)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => Settings::default(),
                Err(e) => return Err(e.into()),
            };
            let resolve = |field: &str, path: PathBuf| -> Result<PathBuf> {
                ensure!(!path.as_os_str().is_empty(), "{field} must not be empty");
                ensure!(
                    !path.as_os_str().as_encoded_bytes().contains(&0),
                    "{field} contains NUL"
                );
                let base = file
                    .parent()
                    .context("config file needs a parent directory")?;
                Ok(base.join(path))
            };
            let daemon_binary = settings
                .daemon_binary
                .map(|p| resolve("daemon_binary", p))
                .transpose()?;
            let data_dir = match settings.data_dir {
                Some(path) => resolve("data_dir", path)?,
                None => home()?.join(".local/share/astynomux"),
            };
            let socket_path = match settings.socket_path {
                Some(path) => {
                    ensure!(
                        path.file_name().is_some(),
                        "socket_path must name a socket file"
                    );
                    resolve("socket_path", path)?
                }
                None => data_dir.join("astynomux.sock"),
            };
            let scrollback_lines = settings.scrollback_lines.unwrap_or(SCROLLBACK_LIMIT);
            ensure!(
                scrollback_lines <= MAX_SCROLLBACK_LINES,
                "scrollback_lines must be in 0..={MAX_SCROLLBACK_LINES}"
            );
            let intercept_harnesses = settings
                .intercept_harnesses
                .unwrap_or_else(|| vec![crate::intercept::DEFAULT_HARNESS.to_owned()]);
            for name in &intercept_harnesses {
                ensure!(
                    crate::intercept::supported(name),
                    "intercept_harnesses: unknown command {name:?}"
                );
            }
            for (name, argv) in &settings.harnesses {
                ensure!(
                    agent::native(name).is_some(),
                    "harnesses: unknown native adapter {name:?}"
                );
                ensure!(
                    argv.first().is_some_and(|exe| !exe.is_empty())
                        && !argv.iter().any(|arg| arg.contains('\0')),
                    "harnesses.{name} needs a nonempty executable and NUL-free argv"
                );
            }
            let mut schedules = settings.schedules;
            let mut names = BTreeSet::new();
            for schedule in &mut schedules {
                schedule.repo = resolve("schedule repo", std::mem::take(&mut schedule.repo))?;
                ensure!(
                    schedule.repo.is_absolute(),
                    "schedule repo must resolve to an absolute path"
                );
                let clock = schedule
                    .validate()
                    .with_context(|| format!("schedule {:?}", schedule.name))?;
                // Without a year field the Gregorian pattern repeats. Detect valid
                // syntax that cannot ever fire (such as February 31).
                clock
                    .find_next_occurrence(&chrono::DateTime::<chrono::Utc>::UNIX_EPOCH, false)
                    .with_context(|| {
                        format!("schedule {:?}: cron has no matching date", schedule.name)
                    })?;
                ensure!(
                    names.insert(&schedule.name),
                    "duplicate schedule name {:?}",
                    schedule.name
                );
            }
            Ok((
                Self {
                    socket_path,
                    data_dir,
                    scrollback_lines,
                    intercept_harnesses,
                    harnesses: settings.harnesses,
                    schedules,
                    settling: settings.settling,
                    config_path: file.clone(),
                },
                daemon_binary,
            ))
        };
        parse().with_context(|| format!("config {}", file.display()))
    }
}

pub(crate) fn save_settling(path: &Path, rules: SettlingRules) -> Result<()> {
    fn save(path: &Path, rules: SettlingRules) -> Result<()> {
        // Edit the existing file in place logically, including when it was
        // supplied through a symlink. Never truncate the published file.
        let (destination, permissions, mut doc) = match fs::canonicalize(path) {
            Ok(destination) => {
                let text = fs::read_to_string(&destination)?;
                let permissions = fs::metadata(&destination)?.permissions();
                (destination, Some(permissions), text.parse::<DocumentMut>()?)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                (std::path::absolute(path)?, None, DocumentMut::new())
            }
            Err(e) => return Err(e.into()),
        };
        if !doc.contains_key("settling") {
            doc.insert("settling", Item::Table(Table::new()));
        }
        let settling = doc["settling"]
            .as_table_like_mut()
            .context("settling must be a table")?;
        for (key, value) in [
            (
                "inactivity_days",
                Some(Value::from(i64::from(rules.inactivity_days))),
            ),
            (
                "settle_closed_pr",
                Some(Value::from(rules.settle_closed_pr)),
            ),
            (
                "cleanup_merged_pr",
                Some(Value::from(rules.cleanup_merged_pr)),
            ),
            (
                "cleanup_after_days",
                rules
                    .cleanup_after_days
                    .map(|days| Value::from(i64::from(days))),
            ),
        ] {
            match value {
                Some(mut value) => {
                    if let Some(old) = settling.get_mut(key).and_then(Item::as_value_mut) {
                        std::mem::swap(old.decor_mut(), value.decor_mut());
                        *old = value;
                    } else {
                        settling.insert(key, Item::Value(value));
                    }
                }
                None => {
                    settling.remove(key);
                }
            }
        }

        let dir = destination
            .parent()
            .context("config file needs a parent directory")?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(doc.to_string().as_bytes())?;
        if let Some(permissions) = permissions {
            tmp.as_file().set_permissions(permissions)?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(destination)?;
        Ok(())
    }

    save(path, rules).with_context(|| format!("save settling rules in {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_does_not_install_state_or_move_the_default_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("missing/config.toml");
        let config = Config::load(Some(&file)).unwrap();
        let data = home::home_dir().unwrap().join(".local/share/astynomux");
        assert_eq!(config.data_dir, data);
        assert_eq!(config.socket_path, data.join("astynomux.sock"));
        assert_eq!(config.scrollback_lines, SCROLLBACK_LIMIT);
        assert_eq!(config.settling, SettlingRules::default());
        assert_eq!(config.config_path, file);
        assert!(!file.parent().unwrap().exists());
    }

    #[test]
    fn paths_follow_the_config_not_the_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.toml");
        fs::write(&path, "data_dir = 'trees'\nscrollback_lines = 0\n").unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!(config.data_dir, dir.path().join("trees"));
        assert_eq!(config.socket_path, dir.path().join("trees/astynomux.sock"));
        assert_eq!(config.scrollback_lines, 0);
        fs::write(&path, "data_dir = 'trees'\nsocket_path = 'control/sock'\n").unwrap();
        assert_eq!(
            Config::load(Some(&path)).unwrap().socket_path,
            dir.path().join("control/sock")
        );
    }

    #[test]
    fn invalid_configuration_identifies_file_and_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        for (text, field) in [
            ("scrollbak_lines = 12", "scrollbak_lines"),
            ("scrollback_lines = 100001", "scrollback_lines"),
            ("scrollback_lines = -1", "scrollback_lines"),
            ("socket_path = ''", "socket_path"),
            ("data_dir = ''", "data_dir"),
            ("daemon_binary = ''", "daemon_binary"),
            ("intercept_harnesses = ['unknown']", "intercept_harnesses"),
            ("[settling]\ncleanup_after_day = 1", "cleanup_after_day"),
            ("[settling]\ninactivity_days = -1", "inactivity_days"),
        ] {
            fs::write(&path, text).unwrap();
            let error = format!("{:#}", Config::load(Some(&path)).unwrap_err());
            assert!(
                error.contains("bad.toml") && error.contains(field),
                "{error}"
            );
        }
    }

    #[test]
    fn schedule_configuration_checks_names_recipes_and_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let recipe = "[harnesses]\npi = ['omp', '--print']\n";
        let job = "[[schedules]]\nversion = 1\nname = 'docs'\ncron = '*/5 * * * *'\nharness = 'pi'\ntask = 'review changes'\nrepo = 'my repo'\n";
        fs::write(&path, format!("{recipe}{job}")).unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!(config.schedules[0].repo, dir.path().join("my repo"));
        assert_eq!(config.harnesses["pi"], ["omp", "--print"]);
        for (bad, field) in [
            (format!("{job}{job}"), "duplicate schedule"),
            (job.replace("version = 1", "version = 2"), "version"),
            (job.replace("*/5 * * * *", "60 * * * *"), "cron"),
            (job.replace("*/5 * * * *", "0 0 31 FEB *"), "cron"),
            (job.replace("'pi'", "'screen'"), "harness"),
            (job.replace("'docs'", "'../docs'"), "name"),
            (job.replace("'review changes'", "'   '"), "task"),
            (job.replace("repo = 'my repo'", ""), "repo"),
            (recipe.replace("pi =", "screen ="), "harnesses"),
            (recipe.replace("['omp', '--print']", "[]"), "harnesses.pi"),
            (recipe.replace("'omp'", "''"), "harnesses.pi"),
            (recipe.replace("'--print'", "\"\\u0000\""), "harnesses.pi"),
        ] {
            fs::write(&path, bad).unwrap();
            let error = format!("{:#}", Config::load(Some(&path)).unwrap_err());
            assert!(error.contains(field), "{error}");
        }
    }

    #[test]
    fn settling_overrides_leave_unset_rules_at_their_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[settling]\ninactivity_days = 0\ncleanup_after_days = 0\n",
        )
        .unwrap();
        assert_eq!(
            Config::load(Some(&path)).unwrap().settling,
            SettlingRules {
                inactivity_days: 0,
                settle_closed_pr: true,
                cleanup_merged_pr: true,
                cleanup_after_days: Some(0),
            }
        );
    }

    #[test]
    fn saving_settling_preserves_other_settings_and_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let head = "# Daemon options\nscrollback_lines = 11 # history\n";
        let table = "\n[settling] # rules\ninactivity_days = 3 # grace\ncleanup_after_days = 0\n";
        let harness = "\n[harnesses]\npi = ['omp', '--print'] # native\n";
        fs::write(&path, format!("{head}{table}{harness}")).unwrap();
        let rules = SettlingRules {
            inactivity_days: 9,
            settle_closed_pr: false,
            cleanup_merged_pr: false,
            cleanup_after_days: None,
        };
        save_settling(&path, rules).unwrap();
        assert_eq!(Config::load(Some(&path)).unwrap().settling, rules);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            saved.starts_with(head) && saved.ends_with(harness),
            "{saved}"
        );
        assert!(
            saved.contains("[settling] # rules\ninactivity_days = 9 # grace\n"),
            "{saved}"
        );
        assert!(!saved.contains("cleanup_after_days"), "{saved}");
    }

    #[test]
    fn saving_settling_creates_missing_config_and_updates_inline_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/config.toml");
        let rules = SettlingRules {
            cleanup_after_days: Some(0),
            ..SettlingRules::default()
        };
        save_settling(&path, rules).unwrap();
        assert_eq!(Config::load(Some(&path)).unwrap().settling, rules);

        fs::write(&path, "settling = { inactivity_days = 41 } # planner\n").unwrap();
        save_settling(&path, rules).unwrap();
        assert_eq!(Config::load(Some(&path)).unwrap().settling, rules);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .ends_with("} # planner\n")
        );
    }
}
