//! Intercept at the shell's interactive command boundary, never in PATH, a
//! terminal input parser, or a descendant process monitor.

use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use portable_pty::CommandBuilder;
use tokio::io::BufReader;

use crate::{CONTROL_SOCKET_ENV, protocol, server::foreground::ROUTES, transport};

pub(crate) const TOKEN_ENV: &str = "ASTYNOMUX_FOREGROUND_TOKEN";
pub(crate) const DIR_ENV: &str = "ASTYNOMUX_FOREGROUND_DIR";
pub(crate) const ROUTES_ENV: &str = "ASTYNOMUX_FOREGROUND_ROUTES";
pub(crate) const DEFAULT_HARNESS: &str = "omp";
const HELPER_ENV: &str = "ASTYNOMUX_FOREGROUND_HELPER";

#[cfg(unix)]
#[path = "intercept/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "intercept/windows.rs"]
mod platform;
#[cfg(windows)]
pub use platform::{cmd_probe, install_cmd_aliases};

fn shell(command: &CommandBuilder) -> Option<platform::Shell> {
    // portable-pty may use the passwd shell (even when $SHELL is present but
    // unusable). Ask it, rather than guessing a default login shell.
    if command.is_default_prog() {
        return platform::shell(OsStr::new(&command.get_shell()), &[]);
    }
    let (program, args) = command.get_argv().split_first()?;
    platform::shell(program, args)
}

pub(crate) fn supports(command: &CommandBuilder) -> bool {
    shell(command).is_some()
}

pub(crate) fn before_spawn(command: &mut CommandBuilder) -> Result<()> {
    if command.get_env(TOKEN_ENV).is_none() {
        return Ok(());
    }
    let Some(shell) = shell(command) else {
        return Ok(());
    };
    let dir = PathBuf::from(
        command
            .get_env(DIR_ENV)
            .context("missing shell integration directory")?,
    );
    command.env(HELPER_ENV, env::current_exe()?);
    platform::configure(command, shell, &dir)
}

pub(crate) fn supported(name: &str) -> bool {
    ROUTES.iter().any(|route| route.name == name)
}

pub(crate) fn allows(routes: &str, name: &str) -> bool {
    routes.split_ascii_whitespace().any(|r| r == name)
}

fn attached() -> bool {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal()) {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: tcgetpgrp only queries the controlling terminal of fd 0.
        unsafe { nix::libc::tcgetpgrp(0) == nix::libc::getpgrp() }
    }
    #[cfg(windows)]
    {
        true
    }
}

/// Returns true exclusively for raw execution. All ambiguous outcomes *after*
/// sending the request are failures, including EOF without a terminal reply.
#[tokio::main(flavor = "current_thread")]
async fn request(harness: &str, executable: &Path) -> Result<bool> {
    ensure!(supported(harness), "unknown foreground harness");
    // Shells already running at upgrade still have the old, all-harness hooks.
    // Without an explicit route from the shell, they must take the raw path too.
    let routes = env::var(ROUTES_ENV);
    if !allows(routes.as_deref().unwrap_or(DEFAULT_HARNESS), harness) || !attached() {
        return Ok(true);
    }
    let cwd = env::current_dir()?;
    let executable = cwd.join(executable);
    let mut environment = BTreeMap::new();
    for (key, value) in env::vars_os() {
        if [TOKEN_ENV, DIR_ENV, ROUTES_ENV, HELPER_ENV]
            .iter()
            .any(|&k| key == k)
        {
            continue;
        }
        let (Ok(key), Ok(value)) = (key.into_string(), value.into_string()) else {
            // JSON cannot represent this environment. No request has been sent.
            return Ok(true);
        };
        // cmd's private per-drive bookkeeping (=C:, etc.) is not a process
        // environment key that Command::env can set. cwd travels separately.
        #[cfg(windows)]
        if key.starts_with('=') {
            continue;
        }
        environment.insert(key, value);
    }
    if executable.to_str().is_none() || cwd.to_str().is_none() {
        return Ok(true);
    }
    let token = env::var(TOKEN_ENV).context("missing shell launch credential")?;
    let socket = env::var_os(CONTROL_SOCKET_ENV).context("missing shell control endpoint")?;
    let mut io = BufReader::new(transport::connect(Path::new(&socket)).await?);
    protocol::write_request(
        io.get_mut(),
        &protocol::Request::LaunchHarness {
            token,
            harness: harness.to_owned(),
            executable,
            cwd,
            env: environment,
        },
    )
    .await?;
    // Do not shutdown the write half: EOF is the daemon's release notification
    // if this helper is interrupted or the whole shell/PTY goes away.
    match protocol::read_reply(&mut io).await? {
        Some(protocol::Reply::LaunchRaw) => return Ok(true),
        Some(protocol::Reply::Ok) => (),
        Some(protocol::Reply::Error { message, .. }) => bail!("foreground launch: {message}"),
        _ => bail!("unexpected foreground launch response"),
    }
    match protocol::read_reply(&mut io).await? {
        Some(protocol::Reply::Ended) => Ok(false),
        Some(protocol::Reply::Error { message, .. }) => bail!("foreground: {message}"),
        _ => bail!("foreground lease ended without a release notification"),
    }
}

/// Entry point of the pane-side helper, not an alternate public launch API.
#[doc(hidden)]
pub fn run(harness: OsString, executable: PathBuf) -> Result<()> {
    let name = harness.to_str().context("invalid harness name")?;
    if request(name, &executable)? {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let err = std::process::Command::new(&executable)
                .arg0(harness)
                .env_remove(TOKEN_ENV)
                .env_remove(ROUTES_ENV)
                .env("_", &executable)
                .exec();
            return Err(err).context("execute raw harness");
        }
        #[cfg(windows)]
        bail!("cmd must execute the raw command in the original shell");
    }
    Ok(())
}
