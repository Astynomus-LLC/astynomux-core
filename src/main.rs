use std::io;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use astynomux_core::{config::Config, server};

const USAGE: &str = "Usage: astynomux-core [--config PATH]\nServe local sessions. Use `astynomux-cli create` to start a child.";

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

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = match args.next().as_deref().map(|s| s.to_str()) {
        None => None,
        Some(Some("--help" | "-h")) => {
            println!("{USAGE}");
            return Ok(());
        }
        Some(Some("--config")) => Some(PathBuf::from(args.next().context(USAGE)?)),
        _ => bail!("{USAGE}"),
    };
    ensure!(args.next().is_none(), "{USAGE}");
    server::run(Config::load(path.as_deref())?, shutdown()?).await
}
