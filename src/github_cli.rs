//! Shared local GitHub CLI boundary for task inspection and daemon polling.
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::de::DeserializeOwned;
use tokio::{process::Command, time::timeout};

pub fn validate_repository(repository: &str) -> Result<()> {
    let (owner, name) = repository
        .split_once('/')
        .context("Expected a GitHub owner/repository identity")?;
    ensure!(
        (1..=39).contains(&owner.len())
            && !owner.starts_with('-')
            && !owner.ends_with('-')
            && owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "Invalid GitHub owner"
    );
    ensure!(
        (1..=100).contains(&name.len())
            && !matches!(name, "." | "..")
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "Invalid GitHub repository name"
    );
    Ok(())
}

// Allow only platform/user context for trusted executables and the user's gh
// keyring; don't inherit tracing, HTTP proxy, endpoint or helper overrides.
pub fn clean_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear().stdin(Stdio::null()).kill_on_drop(true);
    for key in [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "TMP",
        "TEMP",
        "SystemRoot",
        "WINDIR",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "PATHEXT",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub struct GitHubCli {
    executable: PathBuf,
    cwd: tempfile::TempDir,
}

impl GitHubCli {
    pub fn new() -> Result<Self> {
        // Resolve from the local application's PATH, never relative PATH
        // entries, a checkout, or Windows' implicit executable search.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let name = if cfg!(windows) { "gh.exe" } else { "gh" };
        let executable = std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|path| is_executable(path))
            .context("GitHub CLI (gh) is not installed or not on PATH")?;
        Ok(Self {
            executable,
            cwd: tempfile::tempdir().context("create isolated GitHub CLI directory")?,
        })
    }

    pub fn command(&self, repository: &str) -> Command {
        let mut cmd = clean_command(&self.executable);
        for key in ["GH_TOKEN", "GITHUB_TOKEN", "GH_CONFIG_DIR"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        cmd.current_dir(self.cwd.path())
            .env("GH_HOST", "github.com")
            .env("GH_REPO", format!("github.com/{repository}"))
            .env("GH_TELEMETRY", "false")
            .env("DO_NOT_TRACK", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_SPINNER_DISABLED", "1")
            .env("NO_COLOR", "1");
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        cmd
    }

    pub fn request(&self, repository: &str) -> Command {
        let mut cmd = self.command(repository);
        cmd.args(["api", "--hostname", "github.com"]);
        cmd
    }

    pub async fn json<T: DeserializeOwned>(cmd: &mut Command) -> Result<T> {
        let output = timeout(Duration::from_secs(45), cmd.output())
            .await
            .context("GitHub CLI request timed out")?
            .context("could not run GitHub CLI")?;
        // Never disclose gh diagnostics (which can contain credentials), the
        // command environment, or attacker-controlled response fragments.
        ensure!(
            output.status.success(),
            "GitHub request failed ({}); check GitHub CLI authentication and repository access",
            output.status
        );
        serde_json::from_slice(&output.stdout).map_err(|_| anyhow!("Unexpected GitHub response"))
    }
}
