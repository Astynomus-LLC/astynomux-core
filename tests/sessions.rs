use std::io::{self, Write};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use astynomux_core::{Axis, CommandBuilder, Direction, Pane, Sessions, Size, Terminal};
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(12);
const CHILD_MODE: &str = "ASTYNOMUX_SESSION_TEST_CHILD";

fn command(mode: &str) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "pane_child", "--nocapture", "--test-threads=1"]);
    cmd.env(CHILD_MODE, mode);
    cmd
}

// A real child executable on every host, independent of shell syntax. The
// ownership probe comes from the slave, not a PID cached by the session model.
#[test]
fn pane_child() -> Result<()> {
    let Ok(mode) = std::env::var(CHILD_MODE) else {
        return Ok(());
    };
    let mut out = io::stdout().lock();
    if mode == "gate" {
        #[cfg(unix)]
        let slave = {
            let tty = std::process::Command::new("tty")
                .stdin(std::process::Stdio::inherit())
                .output()?;
            ensure!(tty.status.success(), "not a slave tty");
            String::from_utf8(tty.stdout)?.trim_end().to_owned()
        };
        #[cfg(windows)]
        let slave = "ConPTY";
        write!(out, "\r\nOWN:{} {slave}!\r\n", std::process::id())?;
        out.flush()?;
        ensure!(
            io::stdin().read_line(&mut String::new())? > 0,
            "missing release"
        );
        for n in 0..12 {
            write!(out, "\r\ntick-{n:02}")?;
        }
    }
    write!(out, "\r\nheadless-result")?;
    out.flush()?;
    std::process::exit(19);
}

async fn ownership(pane: &Pane) -> Result<(u32, String)> {
    let mut changed = pane.subscribe();
    loop {
        if let Some(row) = pane.with_terminal(|t| {
            (0..t.size().rows())
                .filter_map(|y| t.row_text(y))
                .find(|s| s.starts_with("OWN:") && s.ends_with('!'))
        }) {
            let (pid, slave) = row[4..row.len() - 1]
                .split_once(' ')
                .context("malformed ownership report")?;
            return Ok((pid.parse()?, slave.to_owned()));
        }
        tokio::select! {
            r = changed.changed() => r?,
            status = pane.wait() => anyhow::bail!("child exited before ownership report: {}", status?),
        }
    }
}

#[tokio::test]
async fn output_and_history_advance_after_the_only_view_drops() -> Result<()> {
    timeout(DEADLINE, async {
        let mut sessions = Sessions::default();
        let id = sessions.create(command("gate"), Size::new(60, 4)?).await?;
        let session = sessions.get(id).unwrap();
        let root = session.focused();
        let pane = session.pane(root).unwrap();
        ownership(pane).await?; // Its revision receiver is now gone.
        pane.write(b"\r").await?;
        assert_eq!(pane.wait().await?.exit_code(), 19);
        // No observer drove that output, not even during child exit.
        pane.with_terminal(|t| {
            assert_eq!(t.row_text(3).as_deref(), Some("headless-result"));
            assert_eq!(
                t.history_row_text(t.history_len() - 1).as_deref(),
                Some("tick-08")
            );
        });
        // An already reaped primary can still be split/resized. Its retained
        // screen must reflow even though its process owner has closed the PTY.
        let session = sessions.get_mut(id).unwrap();
        let second = session
            .split(root, Axis::Horizontal, command("exit"))
            .await?;
        session.pane(second).unwrap().wait().await?;
        session.resize(Size::new(20, 4)?)?;
        session.pane(root).unwrap().with_terminal(|t| {
            assert_eq!(t.size().cols(), 10);
            assert_eq!(t.row_text(2).as_deref(), Some("headless-r"));
            assert_eq!(t.row_text(3).as_deref(), Some("esult"));
            assert_eq!(t.cursor(), (5, 3));
        });
        sessions.kill(id).await
    })
    .await
    .context("headless session timed out")?
}

#[tokio::test]
async fn refused_edits_and_close_never_leave_a_missing_focus_or_a_sliver() -> Result<()> {
    timeout(DEADLINE, async {
        let mut sessions = Sessions::default();
        assert!(
            sessions
                .create(command("exit"), Size::new(9, 3)?)
                .await
                .is_err()
        );
        assert_eq!(sessions.list().len(), 0);
        let size = Size::new(40, 9)?;
        let id = sessions.create(command("exit"), size).await?;
        let other = sessions.create(command("exit"), size).await?;
        let foreign = sessions.get(other).unwrap().focused();
        let session = sessions.get_mut(id).unwrap();
        let a = session.focused();
        let b = session.split(a, Axis::Horizontal, command("exit")).await?;
        let c = session.split(b, Axis::Vertical, command("exit")).await?;
        assert_eq!(session.focused(), c);
        assert_eq!(session.move_focus(Direction::Up), b);
        assert_eq!(session.move_focus(Direction::Left), a);
        assert_eq!(session.move_focus(Direction::Right), c); // 5 shared rows vs 4
        assert_eq!(session.move_focus(Direction::Down), c); // no wrap
        assert!(session.focus(foreign).is_err());
        let before = session.rectangles().to_vec();
        let missing = || CommandBuilder::new("astynomux-deliberately-no-such-test-executable");
        assert!(
            session
                .split(c, Axis::Vertical, missing())
                .await
                .unwrap_err()
                .to_string()
                .contains("10x3")
        );
        assert!(session.split(a, Axis::Vertical, missing()).await.is_err()); // valid geometry, failed exec
        assert!(session.resize(Size::new(19, 6)?).is_err());
        assert_eq!(session.size(), size);
        assert_eq!(session.rectangles(), before);
        assert_eq!(session.focused(), c);
        for &(id, rect) in &before {
            assert_eq!(
                session.pane(id).unwrap().with_terminal(Terminal::size),
                rect.size
            );
        }
        sessions.close_pane(id, b).await?;
        let s = sessions.get_mut(id).unwrap();
        assert!(s.focus(b).is_err());
        assert_eq!(s.focused(), c); // closing an unfocused pane keeps focus
        assert_eq!(
            s.pane(c).unwrap().with_terminal(Terminal::size),
            Size::new(20, 9)?
        );
        sessions.close_pane(id, c).await?;
        let s = sessions.get(id).unwrap();
        assert_eq!(s.focused(), a);
        assert_eq!(s.pane(a).unwrap().with_terminal(Terminal::size), size);
        assert!(sessions.close_pane(id, c).await.is_err());
        assert!(sessions.close_pane(id, foreign).await.is_err());
        assert!(sessions.list().eq([id, other]));
        sessions.close_pane(id, a).await?;
        assert!(sessions.kill(id).await.is_err());
        assert!(sessions.list().eq([other]));
        sessions.kill(other).await?;
        assert_eq!(sessions.list().len(), 0);
        Ok(())
    })
    .await
    .context("session tree edits timed out")?
}

#[cfg(unix)]
mod os {
    use super::*;
    use nix::{errno::Errno, libc, sys::signal::kill, unistd::Pid};
    use std::fs::{File, OpenOptions};
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    pub struct Probe(Pid, File);
    impl Probe {
        pub fn open(pid: u32, slave: &str) -> Result<Self> {
            let pid = Pid::from_raw(pid.try_into()?);
            kill(pid, None)?;
            // Keep the slave open ourselves. A kill implementation waiting
            // for EOF would deadlock; closing only the child wouldn't hang up
            // this slave while even one of the master's descriptors remained.
            let mut fd = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                .open(slave)?;
            assert_eq!(
                fd.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            Ok(Self(pid, fd))
        }
        pub fn assert_released(mut self) {
            assert_eq!(kill(self.0, None), Err(Errno::ESRCH), "primary not reaped");
            match self.1.read(&mut [0]) {
                Ok(0) => (),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => (),
                result => panic!("slave did not observe master hangup: {result:?}"),
            }
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    pub struct Probe(OwnedHandle);
    impl Probe {
        pub fn open(pid: u32, _: &str) -> Result<Self> {
            let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if raw.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
            assert_eq!(
                unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) },
                WAIT_TIMEOUT
            );
            Ok(Self(handle))
        }
        pub fn assert_released(self) {
            assert_eq!(
                unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) },
                WAIT_OBJECT_0
            );
        }
    }
}

#[tokio::test]
async fn close_and_kill_join_all_owned_primaries_and_pty_workers() -> Result<()> {
    timeout(DEADLINE, async {
        let mut sessions = Sessions::default();
        let id = sessions
            .create(command("gate"), Size::new(120, 16)?)
            .await?;
        let s = sessions.get_mut(id).unwrap();
        let first = s.focused();
        let second = s.split(first, Axis::Horizontal, command("gate")).await?;
        let third = s.split(second, Axis::Vertical, command("gate")).await?;
        let mut probes = Vec::new();
        for id in [first, second, third] {
            let pane = s.pane(id).unwrap();
            let (pid, slave) = ownership(pane).await?;
            probes.push((os::Probe::open(pid, &slave)?, pane.subscribe()));
        }
        sessions.close_pane(id, third).await?;
        let (probe, view) = probes.pop().unwrap();
        probe.assert_released();
        assert!(
            view.has_changed().is_err(),
            "closed pane still owns a screen"
        );
        assert_eq!(sessions.get(id).unwrap().focused(), second);
        sessions.kill(id).await?;
        for (probe, view) in probes {
            probe.assert_released();
            assert!(
                view.has_changed().is_err(),
                "killed pane still owns a screen"
            );
        }
        assert!(sessions.get(id).is_none());
        Ok(())
    })
    .await
    .context("explicit close/kill did not release PTYs")?
}

#[tokio::test]
async fn a_leaf_resize_preserves_half_splits_and_publishes_the_actual_grids() -> Result<()> {
    timeout(DEADLINE, async {
        let mut sessions = Sessions::with_scrollback_limit(2)?;
        let id = sessions
            .create(command("gate"), Size::for_pane(161, 7)?)
            .await?;
        let s = sessions.get_mut(id).unwrap();
        let a = s.focused();
        let b = s.split(a, Axis::Horizontal, command("gate")).await?;
        ownership(s.pane(a).unwrap()).await?;
        ownership(s.pane(b).unwrap()).await?;

        let mut view = s.pane(b).unwrap().view();
        let (before, old) = view.inspect(|rev, t| (rev, t.size())).unwrap();
        assert_eq!(old, Size::for_pane(81, 7)?);
        let size = Size::for_pane(74, 4)?;
        s.resize_pane(b, size)?;
        assert_eq!(s.size(), Size::for_pane(147, 4)?);
        assert_eq!(
            s.pane(a).unwrap().with_terminal(Terminal::size),
            Size::for_pane(73, 4)?
        );
        // Resize committed *between* snapshot and wait.
        assert!(view.changed_after(before).await);
        assert_eq!(view.inspect(|_, t| t.size()), Some(size));
        for pane in [a, b] {
            let pane = s.pane(pane).unwrap();
            pane.write_owned(b"\r".to_vec()).await?;
            assert_eq!(pane.wait().await?.exit_code(), 19);
            pane.with_terminal(|t| {
                assert_eq!(t.history_len(), 2);
                assert_eq!(t.history_row_text(1).as_deref(), Some("tick-08"));
                assert_eq!(t.row_text(3).as_deref(), Some("headless-result"));
            });
        }
        let last = view.inspect(|rev, _| rev).unwrap();
        sessions.kill(id).await?;
        assert!(!view.changed_after(last).await);
        assert!(view.inspect(|_, _| ()).is_none());
        Ok(())
    })
    .await
    .context("leaf resize / non-owning view timed out")?
}
