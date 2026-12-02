use std::time::Duration;

use anyhow::{Context, Result};
use astynomux_core::{CommandBuilder, Pty, Signal, Size};
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(12);

async fn until_row(pty: &Pty, needle: &str) -> Result<String> {
    let mut changed = pty.subscribe();
    loop {
        if let Some(row) = pty.with_terminal(|term| {
            (0..term.size().rows())
                .filter_map(|r| term.row_text(r))
                .find(|row| row.contains(needle))
        }) {
            return Ok(row);
        }
        tokio::select! {
            r = changed.changed() => r?,
            r = pty.wait() => anyhow::bail!("child finished ({r:?}) before {needle:?}"),
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::path::PathBuf;

    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    fn shell(script: &str) -> CommandBuilder {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    fn fixture(mode: &str) -> CommandBuilder {
        let mut cmd = CommandBuilder::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "unix::child_fixture",
            "--nocapture",
            "--test-threads=1",
        ]);
        cmd.env("ASTYNOMUX_PTY_TEST_CHILD", mode);
        cmd
    }

    // This same test executable is the real PTY child. Normal suite runs do
    // nothing here; only the explicitly spawned child receives the selector.
    #[test]
    fn child_fixture() -> Result<()> {
        let Ok(mode) = std::env::var("ASTYNOMUX_PTY_TEST_CHILD") else {
            return Ok(());
        };
        match mode.as_str() {
            "duplex" => {
                let status = std::process::Command::new("stty")
                    .args(["raw", "-echo"])
                    .status()?;
                anyhow::ensure!(status.success(), "stty: {status}");
                let mut out = io::stdout().lock();
                out.write_all(b"\x1b[2J\x1b[HREADY")?;
                out.flush()?;
                let mut input = io::stdin().lock();
                let mut go = [0; 1];
                input.read_exact(&mut go)?;
                // Neither direction fits in the OS PTY buffers. A shared
                // blocking read/write lock deadlocks before either completes.
                const BLOCK: usize = 4096;
                for _ in 0..64 {
                    out.write_all(&[b'o'; BLOCK])?;
                }
                out.flush()?;
                let mut buf = [0; BLOCK];
                for _ in 0..64 {
                    input.read_exact(&mut buf)?;
                    anyhow::ensure!(buf.iter().all(|&b| b == b'i'), "corrupted input");
                }
                out.write_all(b"\x1b[2J\x1b[Hfinal\x1b_Gf=24,s=1;QUJD\x1b\\ bytes")?;
                out.flush()?;
                std::process::exit(23);
            }
            "holder" => {
                // Keep the inherited slave open independently of the primary.
                // The parent releases this advisory lock after observing exit.
                let gate = File::open(std::env::var_os("ASTYNOMUX_TEST_GATE").unwrap())?;
                print!("\x1b[2J\x1b[HHOLDER-READY");
                io::stdout().flush()?;
                gate.lock()?;
                std::process::exit(0);
            }
            mode => anyhow::bail!("unknown child mode {mode}"),
        }
    }

    #[tokio::test]
    async fn concurrent_bidirectional_pressure_and_exit_trailer() -> Result<()> {
        timeout(DEADLINE, async {
            let pty = Pty::spawn(fixture("duplex"), Size::default()).await?;
            until_row(&pty, "READY").await?;
            pty.write(b"!").await?;
            pty.write(&vec![b'i'; 256 * 1024]).await?;
            assert_eq!(pty.wait().await?.exit_code(), 23);
            assert_eq!(
                pty.with_terminal(|t| t.row_text(0)).as_deref(),
                Some("final bytes")
            );
            assert_eq!(pty.take_graphics(), [b"\x1b_Gf=24,s=1;QUJD\x1b\\".to_vec()]);
            assert_eq!(pty.take_graphics_dropped(), 0);
            assert!(pty.take_graphics().is_empty());
            Ok(())
        })
        .await
        .context("duplex PTY timed out")?
    }

    #[tokio::test]
    async fn resize_reaches_the_kernel_and_emulator_replies_reach_stdin() -> Result<()> {
        timeout(DEADLINE, async {
            let cmd = shell(
                r#"stty raw -echo || exit 2
printf '\033[2J\033[HREADY'
dd bs=1 count=1 of=/dev/null 2>/dev/null
size=$(stty size) || exit 3
printf '\033[2J\033[H\033[6n'
reply=$(dd bs=1 count=6 2>/dev/null)
[ "$reply" = "$(printf '\033[1;1R')" ] || exit 4
printf 'SIZE:%s DSR:ok' "$size""#,
            );
            let pty = Pty::spawn(cmd, Size::default()).await?;
            until_row(&pty, "READY").await?;
            let size = Size::new(71, 13)?;
            pty.resize(size).await?;
            pty.write(b"!").await?;
            assert!(pty.wait().await?.success());
            assert_eq!(
                pty.with_terminal(|t| (t.size(), t.row_text(0))),
                (size, Some("SIZE:13 71 DSR:ok".into()))
            );
            Ok(())
        })
        .await
        .context("PTY resize/DSR timed out")?
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[tokio::test]
    async fn interrupt_reaches_foreground_job_not_its_waiting_shell() -> Result<()> {
        timeout(DEADLINE, async {
            let cmd = shell(
                r#"set -m
trap 'exit 98' INT
/bin/sh -c 'trap "exit 37" INT; printf "\033[HJOB-READY"; read line'
exit $?"#,
            );
            let pty = Pty::spawn(cmd, Size::default()).await?;
            until_row(&pty, "JOB-READY").await?;
            pty.signal(Signal::Interrupt).await?;
            assert_eq!(pty.wait().await?.exit_code(), 37);
            Ok(())
        })
        .await
        .context("PTY foreground interrupt timed out")?
    }

    #[tokio::test]
    async fn terminate_can_be_handled_by_primary() -> Result<()> {
        timeout(DEADLINE, async {
            let cmd = shell(
                r#"trap 'printf "\033[2J\033[Htrapped"; exit 31' TERM
printf 'READY'; read line"#,
            );
            let pty = Pty::spawn(cmd, Size::default()).await?;
            until_row(&pty, "READY").await?;
            pty.signal(Signal::Terminate).await?;
            assert_eq!(pty.wait().await?.exit_code(), 31);
            assert_eq!(
                pty.with_terminal(|t| t.row_text(0)).as_deref(),
                Some("trapped")
            );
            Ok(())
        })
        .await
        .context("PTY termination timed out")?
    }

    #[tokio::test]
    async fn drop_kills_and_reaps_primary_which_ignores_hangup() -> Result<()> {
        timeout(DEADLINE, async {
            let pty = Pty::spawn(
                shell("trap '' HUP TERM; printf 'PID:%d!\\n' $$; exec sleep 20"),
                Size::default(),
            )
            .await?;
            let line = until_row(&pty, "!").await?;
            let pid = Pid::from_raw(
                line.trim_start_matches("PID:")
                    .strip_suffix('!')
                    .context("missing PID")?
                    .parse()?,
            );
            drop(pty);
            // kill(pid, 0) still succeeds for a zombie; wait for actual reap.
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            loop {
                match kill(pid, None) {
                    Err(Errno::ESRCH) => break,
                    Ok(()) => tick.tick().await,
                    Err(e) => return Err(e.into()),
                };
            }
            Ok(())
        })
        .await
        .context("dropped child not reaped")?
    }

    #[tokio::test]
    async fn primary_exit_does_not_depend_on_descendant_closing_slave() -> Result<()> {
        struct GatePath(PathBuf);
        impl Drop for GatePath {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        timeout(DEADLINE, async {
            let path =
                std::env::temp_dir().join(format!("astynomux-pty-{}.gate", std::process::id()));
            let gate = File::create_new(&path)?;
            let path = GatePath(path);
            gate.lock()?;
            let mut cmd = shell(
                r#"trap '' HUP
"$TEST_EXE" --exact unix::child_fixture --nocapture --test-threads=1 &
read go; exit 28"#,
            );
            cmd.env("TEST_EXE", std::env::current_exe()?);
            cmd.env("ASTYNOMUX_PTY_TEST_CHILD", "holder");
            cmd.env("ASTYNOMUX_TEST_GATE", &path.0);
            let pty = Pty::spawn(cmd, Size::default()).await?;
            until_row(&pty, "HOLDER-READY").await?;
            pty.write(b"go\n").await?;
            assert_eq!(pty.exited().await?.exit_code(), 28);
            drop(gate);
            assert_eq!(pty.wait().await?.exit_code(), 28);
            Ok(())
        })
        .await
        .context("child status was coupled to output EOF")?
    }
}

#[cfg(windows)]
mod windows {
    use super::*;

    fn powershell(script: &str) -> CommandBuilder {
        let mut cmd = CommandBuilder::new("powershell.exe");
        cmd.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ]);
        cmd
    }

    #[tokio::test]
    async fn conpty_keyboard_resize_and_final_output() -> Result<()> {
        timeout(DEADLINE, async {
            let pty = Pty::spawn(
                powershell(
                    r#"
[Console]::TreatControlCAsInput = $true
[Console]::WriteLine('READY')
$c = [int][Console]::ReadKey($true).KeyChar
[Console]::WriteLine(('KEY:{0} SIZE:{1}x{2}' -f $c,[Console]::WindowWidth,[Console]::WindowHeight))
exit 259"#,
                ),
                Size::default(),
            )
            .await?;
            until_row(&pty, "READY").await?;
            pty.resize(Size::new(73, 15)?).await?;
            pty.signal(Signal::Interrupt).await?;
            // 259 is both a valid exit code and Win32's STILL_ACTIVE value.
            assert_eq!(pty.wait().await?.exit_code(), 259);
            assert!(pty.with_terminal(|t| {
                (0..t.size().rows()).any(|r| t.row_text(r).as_deref() == Some("KEY:3 SIZE:73x15"))
            }));
            Ok(())
        })
        .await
        .context("ConPTY output/interrupt did not complete")?
    }

    #[tokio::test]
    async fn conpty_distinguishes_force_from_graceful_termination() -> Result<()> {
        timeout(DEADLINE, async {
            let pty = Pty::spawn(
                powershell("[Console]::WriteLine('READY'); [Console]::ReadLine()"),
                Size::default(),
            )
            .await?;
            until_row(&pty, "READY").await?;
            let e = pty.signal(Signal::Terminate).await.unwrap_err();
            assert_eq!(
                e.downcast_ref::<std::io::Error>().map(|e| e.kind()),
                Some(std::io::ErrorKind::Unsupported)
            );
            pty.signal(Signal::Kill).await?;
            assert_eq!(pty.wait().await?.exit_code(), 1);
            Ok(())
        })
        .await
        .context("ConPTY kill did not complete")?
    }

    #[tokio::test]
    async fn dropping_session_terminates_windows_process_handle() -> Result<()> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        timeout(DEADLINE, async {
            let cmd =
                powershell("[Console]::WriteLine(('PID:{0}!' -f $PID)); Start-Sleep -Seconds 20");
            let pty = Pty::spawn(cmd, Size::default()).await?;
            let row = until_row(&pty, "!").await?;
            let pid = row
                .strip_prefix("PID:")
                .and_then(|s| s.strip_suffix('!'))
                .context("missing PID")?
                .parse()?;
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
            drop(pty);
            let waited = tokio::task::spawn_blocking(move || unsafe {
                WaitForSingleObject(handle.as_raw_handle(), 4000)
            })
            .await?;
            assert_eq!(waited, WAIT_OBJECT_0);
            Ok(())
        })
        .await
        .context("dropped ConPTY child still running")?
    }
}
