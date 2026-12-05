use std::collections::BTreeMap;
use std::io::{self, Write};
use std::time::Duration;

use anyhow::{Context, Result};
use astynomux_core::{
    Axis, CommandBuilder, Layout, Pane, PaneId, PaneLaunch, SessionId, Sessions, Signal, Size,
    Terminal,
};
use serde_json::json;
use tokio::time::timeout;

fn fixture() -> Result<CommandBuilder> {
    let mut cmd = CommandBuilder::new(std::env::current_exe()?);
    cmd.args(["--exact", "gated_child", "--nocapture", "--test-threads=1"]);
    cmd.env("ASTYNOMUX_RESTORE_TEST_CHILD", "1");
    cmd.cwd(std::env::current_dir()?);
    Ok(cmd)
}

#[test]
fn gated_child() -> Result<()> {
    if std::env::var_os("ASTYNOMUX_RESTORE_TEST_CHILD").is_some() {
        print!("\r\nnew-child-ready\r\n");
        io::stdout().flush()?;
        anyhow::ensure!(
            io::stdin().read_line(&mut String::new())? > 0,
            "missing release"
        );
        print!("\r\nnew-child-finished");
        io::stdout().flush()?;
        std::process::exit(31);
    }
    Ok(())
}

fn launch() -> PaneLaunch {
    let original = fixture().unwrap();
    PaneLaunch {
        command: original.get_argv().clone(),
        cwd: original.get_cwd().map(Into::into),
        default_shell: false,
        tsp: false,
    }
}

fn pane(size: Size) -> Pane {
    let mut t = Terminal::with_scrollback(size);
    t.feed(b"first\r\nsecond\r\nthird\r\nsaved-grid");
    Pane::restored(launch(), 1234, t)
}

fn single(sessions: &mut Sessions, id: u64, p: u64, size: Size) -> Result<()> {
    let p = PaneId(p);
    sessions.restore_session(
        SessionId(id),
        size,
        Layout::new(p),
        p,
        BTreeMap::from([(p, pane(size))]),
    )
}

#[tokio::test]
async fn offline_screen_publishes_reflow_and_scroll_but_never_a_child_status() -> Result<()> {
    let size = Size::for_pane(20, 3)?;
    let mut sessions = Sessions::default();
    let (id, p) = (SessionId(1), PaneId(2));
    single(&mut sessions, id.0, p.0, size)?;
    let session = sessions.get_mut(id).unwrap();
    let pane = session.pane(p).unwrap();
    assert!(!pane.is_running());
    assert!(pane.write(b"nothing").await.is_err());
    assert!(pane.write_owned(vec![13]).await.is_err());
    assert!(pane.signal(Signal::Kill).await.is_err());
    assert!(pane.exited().await.is_err());
    assert!(pane.wait().await.is_err());
    let mut view = pane.view();
    let original = pane.revision();
    pane.scroll_up(1);
    assert!(timeout(Duration::from_secs(2), view.changed_after(original)).await?);
    assert_eq!(
        view.inspect(|_, t| t.view_row_text(0)).flatten().as_deref(),
        Some("first")
    );
    pane.scroll_down(1);
    assert_eq!(
        pane.with_terminal(|t| t.view_row_text(0)).as_deref(),
        Some("second")
    );
    let before_resize = pane.revision();
    let wider = Size::for_pane(24, 3)?;
    session.resize(wider)?;
    let (last, actual) = view.inspect(|rev, t| (rev, t.size())).unwrap();
    assert!(last > before_resize);
    assert_eq!(actual, wider);
    let closed = sessions.close_pane(id, p);
    assert!(sessions.get(id).is_none());
    closed.await?;
    assert!(!timeout(Duration::from_secs(2), view.changed_after(last)).await?);
    assert!(view.inspect(|_, _| ()).is_none());
    Ok(())
}

#[tokio::test]
async fn respawn_swaps_only_after_exec_and_retires_each_old_grid() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let size = Size::for_pane(40, 3)?;
        let (id, p) = (SessionId(71), PaneId(72));
        let mut sessions = Sessions::default();
        single(&mut sessions, id.0, p.0, size)?;
        // A valid recipe may stop being executable after a restart. Failure
        // to exec must not discard the inspected screen or report a child.
        let missing = CommandBuilder::new("astynomux-restore-no-such-test-executable");
        let mut terminal = Terminal::new(size);
        terminal.feed(b"still here");
        let missing_pane = PaneId(82);
        let missing_launch = PaneLaunch {
            command: missing.get_argv().clone(),
            cwd: None,
            default_shell: false,
            tsp: false,
        };
        sessions.restore_session(
            SessionId(81),
            size,
            Layout::new(missing_pane),
            missing_pane,
            BTreeMap::from([(missing_pane, Pane::restored(missing_launch, 1234, terminal))]),
        )?;
        let unavailable = sessions.get_mut(SessionId(81)).unwrap();
        assert!(unavailable.respawn(missing_pane, missing).await.is_err());
        assert_eq!(
            unavailable
                .pane(missing_pane)
                .unwrap()
                .with_terminal(|t| t.row_text(0))
                .as_deref(),
            Some("still here")
        );
        let s = sessions.get_mut(id).unwrap();
        let old = s.pane(p).unwrap().view();
        let other = CommandBuilder::new_default_prog();
        assert!(s.respawn(p, other).await.is_err());
        assert_eq!(
            old.inspect(|_, t| t.row_text(2)).flatten().as_deref(),
            Some("saved-grid")
        );
        for _ in 0..2 {
            let previous = s.pane(p).unwrap().view();
            s.respawn(p, fixture()?).await?;
            assert!(previous.inspect(|_, _| ()).is_none());
            let pane = s.pane(p).unwrap();
            assert!(pane.is_running());
            assert_eq!(pane.created_at_ms(), 1234);
            assert_eq!(pane.launch(), &launch());
            assert_eq!(s.focused(), p);
            assert!(s.respawn(p, fixture()?).await.is_err());
            let pane = s.pane(p).unwrap();
            let mut revisions = pane.subscribe();
            while !pane.with_terminal(|t| {
                (0..t.size().rows()).any(|y| t.row_text(y).as_deref() == Some("new-child-ready"))
            }) {
                revisions.changed().await?;
            }
            assert!(pane.with_terminal(|t| {
                (0..t.history_len()).all(|n| t.history_row_text(n).as_deref() != Some("first"))
            }));
            pane.write(b"\r").await?;
            assert_eq!(pane.wait().await?.exit_code(), 31);
            assert!(!pane.is_running());
        }
        sessions.kill(id).await
    })
    .await
    .context("respawn lifecycle timed out")?
}

#[tokio::test]
async fn launch_metadata_tracks_default_shell_and_literal_split_argv() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let mut sessions = Sessions::default();
        let mut shell = CommandBuilder::new_default_prog();
        #[cfg(unix)]
        let expected = {
            shell.env("SHELL", "/bin/sh");
            std::ffi::OsString::from(shell.get_shell())
        };
        #[cfg(windows)]
        let expected = shell
            .get_env("ComSpec")
            .unwrap_or_else(|| std::ffi::OsStr::new("cmd.exe"))
            .to_owned();
        let cwd = std::env::current_dir()?;
        shell.cwd(&cwd);
        let id = sessions.create(shell, Size::for_pane(80, 6)?).await?;
        let s = sessions.get_mut(id).unwrap();
        let root = s.focused();
        let pane = s.pane(root).unwrap();
        assert_eq!(
            pane.launch(),
            &PaneLaunch {
                command: vec![expected],
                cwd: Some(cwd.clone()),
                tsp: false,
                default_shell: true
            }
        );
        assert_ne!(pane.created_at_ms(), 0);
        #[cfg(unix)]
        let command = {
            use std::os::unix::ffi::OsStrExt;

            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args(["-c", "exit 0", "literal arguments", ""]);
            cmd.arg(std::ffi::OsStr::from_bytes(b"not-utf8:\xff"));
            cmd.cwd(&cwd);
            cmd
        };
        #[cfg(windows)]
        let command = fixture()?;
        let argv = command.get_argv().clone();
        let second = s.split(root, Axis::Horizontal, command).await?;
        assert_eq!(
            s.pane(second).unwrap().launch(),
            &PaneLaunch {
                command: argv,
                cwd: Some(cwd),
                tsp: false,
                default_shell: false
            }
        );
        sessions.kill(id).await
    })
    .await
    .context("launch metadata fixture timed out")?
}

#[test]
fn persisted_layout_has_binary_children_and_unambiguous_object_keys() -> Result<()> {
    let size = Size::for_pane(41, 9)?;
    let (a, b, c) = (PaneId(11), PaneId(12), PaneId(13));
    let tree = Layout::new(a)
        .split(a, Axis::Horizontal, b)?
        .split(b, Axis::Vertical, c)?;
    let expected = json!({"axis":"horizontal","children":[{"pane":11},{"axis":"vertical","children":[{"pane":12},{"pane":13}]}]});
    assert_eq!(serde_json::to_value(&tree)?, expected);
    assert_eq!(
        serde_json::from_value::<Layout>(expected)?.rectangles(size)?,
        tree.rectangles(size)?
    );
    for malformed in [
        json!({"axis":"horizontal","children":[{"pane":2}]}),
        json!({"pane":1,"axis":"vertical","children":[{"pane":2},{"pane":3}]}),
        json!({"axis":"diagonal","children":[{"pane":2},{"pane":3}]}),
    ] {
        assert!(serde_json::from_value::<Layout>(malformed).is_err());
    }
    Ok(())
}

#[test]
fn rejected_records_cannot_replace_an_owner_or_poison_future_ids() -> Result<()> {
    let mut s = Sessions::default();
    let size = Size::for_pane(40, 6)?;
    let half = Size::for_pane(20, 6)?;
    single(&mut s, 51, 52, size)?;
    let kept = s
        .get(SessionId(51))
        .unwrap()
        .pane(PaneId(52))
        .unwrap()
        .view();
    for (id, p) in [
        (51, 62),
        (61, 52),
        (52, 62),
        (61, 51),
        (61, 61),
        (0, 62),
        (61, 0),
        (u64::MAX, 62),
    ] {
        assert!(single(&mut s, id, p, size).is_err());
    }
    let (id, a, b) = (SessionId(61), PaneId(62), PaneId(63));
    let tree = Layout::new(a).split(a, Axis::Horizontal, b)?;
    let duplicate =
        serde_json::from_value(json!({"axis":"horizontal","children":[{"pane":62},{"pane":62}]}))?;
    for (layout, focus, panes) in [
        (
            duplicate,
            a,
            BTreeMap::from([(a, pane(half)), (b, pane(half))]),
        ),
        (tree.clone(), a, BTreeMap::from([(a, pane(half))])),
        (
            tree.clone(),
            a,
            BTreeMap::from([(a, pane(half)), (b, pane(size))]),
        ),
        (
            tree.clone(),
            PaneId(99),
            BTreeMap::from([(a, pane(half)), (b, pane(half))]),
        ),
        (
            Layout::new(a),
            a,
            BTreeMap::from([(a, pane(size)), (b, pane(size))]),
        ),
    ] {
        assert!(s.restore_session(id, size, layout, focus, panes).is_err());
    }
    assert!(
        s.restore_session(
            id,
            Size::for_pane(19, 6)?,
            tree,
            a,
            BTreeMap::from([(a, pane(half)), (b, pane(half))])
        )
        .is_err()
    );
    assert!(s.list().eq([SessionId(51)]));
    assert_eq!(
        kept.inspect(|_, t| t.row_text(3)).flatten().as_deref(),
        Some("saved-grid")
    );
    for invalid in [0, 52, u64::MAX] {
        assert!(s.reserve_ids(invalid).is_err());
    }
    // A later corrupt record may discard the entire staging registry. Even
    // previously accepted high IDs there must not exhaust future creations.
    let mut staging = Sessions::default();
    single(&mut staging, u64::MAX - 2, u64::MAX - 3, size)?;
    drop(staging);
    assert!(s.next_id_hint() < u64::MAX - 2);
    s.reserve_ids(1_000)?;
    assert!(s.next_id_hint() >= 1_000);
    Ok(())
}
