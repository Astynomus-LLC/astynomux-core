//! Console aliases expand only on interactive ReadConsole lines, not while cmd
//! reads a batch file or executes /C. The console retains the unexpanded input;
//! consult that, not argv (which has already lost redirections and operators).

use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use portable_pty::CommandBuilder;
use windows_sys::Win32::System::Console::{
    AddConsoleAliasW, GetConsoleAliasesLengthW, GetConsoleAliasesW,
    GetConsoleCommandHistoryLengthW, GetConsoleCommandHistoryW,
};

use super::{
    DEFAULT_HARNESS, HELPER_ENV, ROUTES, ROUTES_ENV, allows, attached, request, supported,
};

pub(super) struct Shell;

pub(super) fn shell(program: &OsStr, args: &[OsString]) -> Option<Shell> {
    let program = Path::new(program).file_name()?.to_str()?;
    (matches!(program.to_ascii_lowercase().as_str(), "cmd" | "cmd.exe")
        && args.iter().all(|a| {
            a.to_str().is_some_and(|a| {
                matches!(a.to_ascii_lowercase().as_str(), "/d" | "/q" | "/a" | "/u")
            })
        }))
    .then_some(Shell)
}

pub(super) fn configure(command: &mut CommandBuilder, _: Shell, _: &Path) -> Result<()> {
    if command.is_default_prog() {
        let program = command.get_shell();
        command.get_argv_mut().push(program.into());
    }
    // Expand the quoted path *inside* cmd. CommandBuilder otherwise applies
    // CRT-style escaping to /K's command string, which cmd does not parse.
    let mut init = OsString::from("\"");
    init.push(command.get_env(HELPER_ENV).unwrap());
    init.push("\" --cmd-init");
    command.env("ASTYNOMUX_CMD_INIT", init);
    command.args(["/K", "%ASTYNOMUX_CMD_INIT%"]);
    Ok(())
}

fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value).encode_wide().chain([0]).collect()
}

// The *W history and alias functions report byte counts. Keep one spare
// terminator so every returned MULTI_SZ, including an empty one, is bounded.
fn multi_sz(cmd: &[u16], aliases: bool) -> io::Result<Vec<u16>> {
    // SAFETY: cmd is NUL-terminated; allocate at least the advertised number
    // of bytes before supplying a mutable destination to the console API.
    unsafe {
        let bytes = if aliases {
            GetConsoleAliasesLengthW(cmd.as_ptr())
        } else {
            GetConsoleCommandHistoryLengthW(cmd.as_ptr())
        };
        if bytes == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u16; bytes as usize + 1];
        let written = if aliases {
            GetConsoleAliasesW(buf.as_mut_ptr(), bytes, cmd.as_ptr())
        } else {
            GetConsoleCommandHistoryW(buf.as_mut_ptr(), bytes, cmd.as_ptr())
        };
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(buf)
    }
}

#[doc(hidden)]
pub fn install_cmd_aliases() -> Result<()> {
    let cmd = wide("cmd.exe");
    let aliases = multi_sz(&cmd, true)?;
    let routes = env::var(ROUTES_ENV);
    for route in ROUTES
        .iter()
        .filter(|r| allows(routes.as_deref().unwrap_or(DEFAULT_HARNESS), r.name))
    {
        let name = route.name;
        if aliases.split(|&c| c == 0).any(|s| {
            let key = s
                .split(|&c| c == u16::from(b'='))
                .next()
                .unwrap_or_default();
            key.len() == name.len()
                && key
                    .iter()
                    .zip(name.bytes())
                    .all(|(&a, b)| u8::try_from(a).is_ok_and(|a| a.eq_ignore_ascii_case(&b)))
        }) {
            continue;
        }
        // $* is the unquoted original
        // tail, parsed only by cmd itself. Keep this a single logical line:
        // ordinary %variables% in the tail expand before the probe runs.
        // Success of a native lease is 201; clear its status for the prompt.
        // An abnormal exit (including a negative Ctrl-C status) never replays.
        let expansion = wide(&format!(
            "\"%{HELPER_ENV}%\" --cmd-probe {name} & if errorlevel 201 (ver >nul) else if errorlevel 0 if not errorlevel 1 {name} $*"
        ));
        let name = wide(name);
        // SAFETY: all three arguments remain valid terminated UTF-16 strings.
        if unsafe { AddConsoleAliasW(name.as_ptr(), expansion.as_ptr(), cmd.as_ptr()) } == 0 {
            return Err(io::Error::last_os_error()).context("install interactive console alias");
        }
    }
    Ok(())
}

fn resolve(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let exts = env::var_os("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
    let names: Vec<_> = env::split_paths(&exts)
        .map(|ext| {
            let mut file = OsString::from(name);
            file.push(ext);
            file
        })
        .collect();
    let cwd = env::current_dir().ok()?;
    let local = env::var_os("NoDefaultCurrentDirectoryInExePath")
        .is_none()
        .then(|| cwd.clone());
    for dir in local.into_iter().chain(env::split_paths(&path)) {
        for file in &names {
            let candidate = cwd.join(&dir).join(file);
            if candidate.is_file() {
                // Other PATHEXT handlers rely on shell file associations.
                return candidate
                    .extension()
                    .and_then(OsStr::to_str)
                    .is_some_and(|e| {
                        matches!(
                            e.to_ascii_lowercase().as_str(),
                            "exe" | "com" | "bat" | "cmd"
                        )
                    })
                    .then_some(candidate);
            }
        }
    }
    None
}

#[doc(hidden)]
pub fn cmd_probe(harness: OsString) -> Result<()> {
    let name = harness.to_str().context("invalid console alias")?;
    ensure!(supported(name), "unknown console alias");
    if !attached() {
        return Ok(());
    }
    let history = multi_sz(&wide("cmd.exe"), false).unwrap_or_default();
    let line = history.rsplit(|&c| c == 0).find(|s| !s.is_empty());
    if !line
        .and_then(|s| String::from_utf16(s).ok())
        .is_some_and(|s| s.trim_matches([' ', '\t']).eq_ignore_ascii_case(name))
    {
        return Ok(());
    }
    let Some(executable) = resolve(name) else {
        return Ok(());
    };
    if !request(name, &executable)? {
        std::process::exit(201);
    }
    Ok(())
}
