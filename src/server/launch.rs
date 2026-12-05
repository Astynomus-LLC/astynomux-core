use std::path::{Path, PathBuf};

use crate::{CommandBuilder, Pane, PaneId, PaneLaunch};
use anyhow::{Context, Result, ensure};

use super::Worktree;
use crate::{protocol::PaneMetadata, worktree};

pub(super) fn validate_argv(argv: &[String]) -> Result<()> {
    ensure!(
        argv.first().is_none_or(|p| !p.is_empty()) && !argv.iter().any(|a| a.contains('\0')),
        "empty executable or NUL in command arguments"
    );
    Ok(())
}

pub(super) fn validate_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && path.to_str().is_some_and(|s| !s.contains('\0')),
        "expected an absolute UTF-8 path without NUL: {path:?}"
    );
    Ok(())
}

/// Pin portable-pty's launch directory at creation. A restarted daemon may
/// have a different HOME/USERPROFILE and current directory.
pub(super) fn default_cwd() -> Result<PathBuf> {
    #[cfg(unix)]
    let cwd = home::home_dir().context("cannot locate the child home directory")?;
    #[cfg(windows)]
    let cwd = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .map_or_else(std::env::current_dir, Ok)?;
    Ok(std::path::absolute(cwd)?)
}

pub(super) fn builder(command: Vec<String>) -> CommandBuilder {
    CommandBuilder::from_argv(command.into_iter().map(Into::into).collect())
}

pub(super) fn rebuild(launch: &PaneLaunch) -> Result<CommandBuilder> {
    if !launch.default_shell {
        return Ok(CommandBuilder::from_argv(launch.command.clone()));
    }
    let mut cmd = CommandBuilder::new_default_prog();
    // Preserve Unix login-shell argv[0], not merely the shell basename. Refuse
    // portable-pty's passwd fallback if the original shell is no longer usable.
    #[cfg(unix)]
    {
        cmd.env("SHELL", &launch.command[0]);
        ensure!(
            std::ffi::OsStr::new(&cmd.get_shell()) == launch.command[0],
            "recorded default shell {:?} is no longer executable",
            launch.command[0]
        );
    }
    #[cfg(windows)]
    cmd.env("ComSpec", &launch.command[0]);
    Ok(cmd)
}

pub(super) async fn prepare(
    mut command: CommandBuilder,
    cwd: &Path,
    worktree: Option<&Worktree>,
) -> Result<CommandBuilder> {
    validate_path(cwd)?;
    if let Some(tree) = worktree {
        ensure!(
            !tree.removed,
            "this session's worktree was cleaned up; its branch and history remain"
        );
        worktree::configure_child(&tree.path, &tree.branch, |key| command.env_remove(key)).await?;
    }
    ensure!(
        cwd.is_dir(),
        "recorded working directory {} is missing or not a directory",
        cwd.display()
    );
    #[cfg(windows)]
    if command.is_default_prog()
        && let Some(shell) = command.get_env("ComSpec")
    {
        ensure!(shell.to_str().is_some(), "default shell path is not UTF-8");
    }
    command.cwd(cwd);
    command.env("TERM", "xterm-256color");
    Ok(command)
}

pub(super) fn metadata(id: PaneId, pane: &Pane, adapter: Option<&str>) -> Result<PaneMetadata> {
    let launch = pane.launch();
    Ok(PaneMetadata {
        id: id.0,
        mode: crate::protocol::PaneMode::Terminal,
        tsp: launch.tsp,
        adapter: adapter.map(str::to_owned),
        acp_adapter: None,
        command: launch
            .command
            .iter()
            .map(|arg| {
                arg.to_str()
                    .map(str::to_owned)
                    .context("command is not UTF-8")
            })
            .collect::<Result<_>>()?,
        default_shell: launch.default_shell,
        cwd: launch
            .cwd
            .clone()
            .context("daemon pane has no launch directory")?,
        created_at_ms: pane.created_at_ms(),
    })
}
