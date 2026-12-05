use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, BorrowedHandle};

use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{INFINITE, TerminateProcess, WaitForSingleObject};

use super::*;

// Do not abort the output reader on drop. ClosePseudoConsole (on the owner
// thread) can block until the read pipe consumes the console's final data.
pub(super) struct Reader {
    input: thread::JoinHandle<()>,
    output: thread::JoinHandle<()>,
}

impl Reader {
    pub(super) async fn stop(self) -> Result<()> {
        tokio::task::spawn_blocking(move || {
            let input = self.input.join();
            let output = self.output.join();
            ensure!(
                input.is_ok() && output.is_ok(),
                "ConPTY I/O worker panicked"
            );
            Ok(())
        })
        .await?
    }
}

pub(super) struct Notification;

impl Notification {
    pub(super) fn new(events: std_mpsc::Sender<Control>, child: &dyn Child) -> Result<Self> {
        let raw = child
            .as_raw_handle()
            .context("missing child process handle")?;
        // The child owns raw. Give the wait thread its own process reference.
        let handle = unsafe { BorrowedHandle::borrow_raw(raw) }.try_clone_to_owned()?;
        thread::Builder::new()
            .name("conpty-exit".into())
            .spawn(move || {
                let result = unsafe { WaitForSingleObject(handle.as_raw_handle(), INFINITE) };
                let _ = events.send(Control::ChildEvent(if result == WAIT_OBJECT_0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }));
            })?;
        Ok(Self)
    }
}

pub(super) fn check_exit(child: &mut dyn Child) -> io::Result<Option<ExitStatus>> {
    // The process object is signaled. Don't use try_wait: Win32 allows 259
    // as a real exit code and portable-pty mistakes it for STILL_ACTIVE.
    child.wait().map(Some)
}

pub(super) fn shell_controls_terminal(_: &dyn MasterPty, _: u32) -> bool {
    // Console aliases do not expose a trusted idle/job-control cut.
    false
}

pub(super) fn signal(child: &dyn Child, _: &dyn MasterPty, signal: Signal) -> Result<()> {
    if signal != Signal::Kill {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ConPTY has no POSIX termination signal",
        )
        .into());
    }
    let handle = child
        .as_raw_handle()
        .context("missing child process handle")?;
    // Use the live child handle, never a pid lookup or portable-pty 0.9's
    // WinChildKiller (which inverts the BOOL returned by TerminateProcess).
    if unsafe { TerminateProcess(handle, 1) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub(super) fn start_io(
    master: &dyn MasterPty,
    output: Output,
    mut writes: mpsc::Receiver<Input>,
) -> Result<Reader> {
    let mut reader = master.try_clone_reader()?;
    let mut writer = master.take_writer()?;
    let screen = output.screen.clone();
    let input_thread = thread::Builder::new()
        .name("conpty-input".into())
        .spawn(move || {
            while let Some(msg) = writes.blocking_recv() {
                let result = writer.write_all(&msg.bytes);
                msg.finish(result, &screen);
            }
        })?;
    let output_thread = thread::Builder::new()
        .name("conpty-output".into())
        .spawn(move || {
            let mut buf = [0; 8192];
            let result = loop {
                match reader.read(&mut buf) {
                    Ok(0) => break Ok(()),
                    Ok(n) => output.feed(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e)
                        if matches!(
                            e.raw_os_error().map(|n| n as u32),
                            Some(ERROR_BROKEN_PIPE | ERROR_HANDLE_EOF)
                        ) =>
                    {
                        break Ok(());
                    }
                    Err(e) => break Err(e),
                }
            };
            drop(reader);
            output.finish(result);
        })?;
    Ok(Reader {
        input: input_thread,
        output: output_thread,
    })
}
