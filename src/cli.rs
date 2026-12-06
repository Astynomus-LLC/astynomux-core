use std::io;
use std::path::PathBuf;

use crate::{RELEASE_VERSION, config::Config, intercept, managed, protocol::VERSION, server};
use anyhow::{Context, Result, bail, ensure};

const USAGE: &str = "Usage: astynomux-core [--config PATH | --version | --release-info]\nServe local sessions. Use `astynomux-cli create` to start a child.";

#[cfg(unix)]
fn shutdown() -> io::Result<impl Future<Output = io::Result<()>>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => Ok(()),
            _ = terminate.recv() => Ok(()),
        }
    })
}

#[cfg(windows)]
fn shutdown() -> io::Result<impl Future<Output = io::Result<()>>> {
    use tokio::signal::windows::{ctrl_break, ctrl_c};
    let mut interrupt = ctrl_c()?;
    let mut terminate = ctrl_break()?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => Ok(()),
            _ = terminate.recv() => Ok(()),
        }
    })
}

pub fn run_cli() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mut managed_mode = None;
    let path = match args.next().as_deref().map(|s| s.to_str()) {
        None => None,
        Some(Some("--foreground")) => {
            let harness = args.next().context("missing foreground harness")?;
            let executable = args.next().context("missing foreground executable")?;
            ensure!(args.next().is_none(), "unexpected foreground arguments");
            return intercept::run(harness, executable.into());
        }
        #[cfg(windows)]
        Some(Some("--cmd-init")) => return intercept::install_cmd_aliases(),
        #[cfg(windows)]
        Some(Some("--cmd-probe")) => {
            let harness = args.next().context("missing console alias")?;
            ensure!(args.next().is_none(), "unexpected console arguments");
            return intercept::cmd_probe(harness);
        }
        Some(Some("--version" | "-V")) => {
            ensure!(args.next().is_none(), "{USAGE}");
            println!("astynomux-core {RELEASE_VERSION}");
            return Ok(());
        }
        Some(Some("--release-info")) => {
            ensure!(args.next().is_none(), "{USAGE}");
            println!(
                "{}",
                serde_json::json!({"version": RELEASE_VERSION,
                "protocol_major": VERSION.major, "protocol_minor": VERSION.minor})
            );
            return Ok(());
        }
        Some(Some(mode @ ("--supervise" | "--managed-child"))) => {
            managed_mode = Some(mode == "--supervise");
            ensure!(
                args.next().as_deref() == Some(std::ffi::OsStr::new("--config")),
                "{USAGE}"
            );
            Some(PathBuf::from(args.next().context(USAGE)?))
        }
        Some(Some("--help" | "-h")) => {
            println!("{USAGE}");
            return Ok(());
        }
        Some(Some("--config")) => Some(PathBuf::from(args.next().context(USAGE)?)),
        _ => bail!("{USAGE}"),
    };
    ensure!(args.next().is_none(), "{USAGE}");
    serve(path, managed_mode)
}

#[tokio::main]
async fn serve(path: Option<PathBuf>, managed_mode: Option<bool>) -> Result<()> {
    let config = Config::load(path.as_deref())?;
    match managed_mode {
        Some(true) => managed::supervise(config).await,
        Some(false) => {
            server::run_inner(config, shutdown()?, Some(managed::ChildControl::open()?)).await
        }
        None => server::run(config, shutdown()?).await,
    }
}
