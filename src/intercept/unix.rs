use std::{
    collections::hash_map::DefaultHasher,
    ffi::{OsStr, OsString},
    fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::Result;
use portable_pty::CommandBuilder;

use crate::transport;

use super::{DEFAULT_HARNESS, ROUTES, ROUTES_ENV, allows};

#[derive(Clone, Copy)]
pub(super) enum Shell {
    Bash,
    Zsh,
    Fish,
}

pub(super) fn shell(program: &OsStr, args: &[OsString]) -> Option<Shell> {
    let shell = match Path::new(program).file_name()?.to_str()? {
        "bash" => Shell::Bash,
        "zsh" => Shell::Zsh,
        "fish" => Shell::Fish,
        _ => return None,
    };
    args.iter()
        .all(|arg| match (shell, arg.to_str()) {
            (_, Some("-i" | "-l" | "-il" | "-li" | "--login" | "--interactive")) => true,
            (Shell::Bash, Some("--noprofile" | "--norc")) => true,
            (Shell::Fish, Some("--no-config" | "-N")) => true,
            _ => false,
        })
        .then_some(shell)
}

// Publish an immutable version of each startup file. A shell still starting
// during daemon replacement must not observe a partial rewrite. Serialize
// only the short installation step (the store has one daemon writer).
fn startup(dir: &Path, shell: Shell, routes: &str) -> Result<PathBuf> {
    static LOCK: Mutex<()> = Mutex::new(());
    let (template, filename, separator) = match shell {
        Shell::Bash => (include_str!("bash.bash"), "bashrc", "|"),
        Shell::Zsh => (include_str!("zsh.zsh"), ".zshenv", "|"),
        Shell::Fish => (include_str!("fish.fish"), "init.fish", " "),
    };
    let mut hash = DefaultHasher::new();
    (template, routes).hash(&mut hash);
    let root = dir.join(format!("shell-integration-{:016x}", hash.finish()));
    let file = root.join(filename);
    if !file.exists() {
        let _lock = LOCK.lock().unwrap();
        if !file.exists() {
            match transport::create_private_dir(&root) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    transport::ensure_private_dir(&root)?;
                }
                Err(e) => return Err(e.into()),
            }
            // Only registered literal identifiers may become shell source.
            let names = ROUTES
                .iter()
                .filter(|r| allows(routes, r.name))
                .map(|r| r.name)
                .collect::<Vec<_>>()
                .join(separator);
            // An empty policy still installs idle prompt evidence, without
            // installing any native foreground launch bindings.
            let (names, intercept) = if names.is_empty() {
                ("''", "0")
            } else {
                (names.as_str(), "1")
            };
            let script = template
                .replace("@ROUTES@", names)
                .replace("@INTERCEPT@", intercept);
            let tmp = root.join("installing");
            fs::write(&tmp, script)?;
            fs::rename(tmp, &file)?;
        }
    }
    Ok(file)
}

pub(super) fn configure(command: &mut CommandBuilder, shell: Shell, dir: &Path) -> Result<()> {
    let routes = command
        .get_env(ROUTES_ENV)
        .and_then(OsStr::to_str)
        .unwrap_or(DEFAULT_HARNESS);
    let file = startup(dir, shell, routes)?;
    // The hook supplies just the matched name to its helper; ordinary shell
    // children do not inherit any launch policy.
    command.env_remove(ROUTES_ENV);
    match shell {
        Shell::Bash => {
            let login = command.is_default_prog()
                || command
                    .get_argv()
                    .iter()
                    .skip(1)
                    .any(|s| matches!(s.to_str(), Some("-l" | "-il" | "-li" | "--login")));
            if login || command.get_argv().iter().any(|s| s == "--norc") {
                // Do not reimplement the login/profile selection rules. Install
                // on the first prompt; a profile that deliberately replaces the
                // prompt hook instead of chaining it retains control.
                command.env("ASTYNOMUX_BASH_INIT", &file);
                let mut hook = command
                    .get_env("PROMPT_COMMAND")
                    .unwrap_or_default()
                    .to_owned();
                if command.get_env("PROMPT_COMMAND").is_none() {
                    command.env("ASTYNOMUX_BASH_UNEXPORT", "1");
                }
                if !hook.is_empty() {
                    hook.push("\n");
                }
                hook.push("builtin source \"$ASTYNOMUX_BASH_INIT\";");
                command.env("PROMPT_COMMAND", hook);
            } else {
                command.env("ASTYNOMUX_BASH_RC", "1");
                command
                    .get_argv_mut()
                    .splice(1..1, [OsString::from("--rcfile"), file.into_os_string()]);
            }
        }
        Shell::Zsh => {
            if let Some(original) = command.get_env("ZDOTDIR").map(OsStr::to_owned) {
                command.env("ASTYNOMUX_ZDOTDIR", original);
            }
            command.env("ZDOTDIR", file.parent().unwrap());
        }
        Shell::Fish => {
            if command.is_default_prog() {
                let program = command.get_shell();
                command
                    .get_argv_mut()
                    .extend([OsString::from(program), OsString::from("--login")]);
            }
            command.env("ASTYNOMUX_FISH_INIT", file);
            command.args(["--init-command", "source \"$ASTYNOMUX_FISH_INIT\""]);
        }
    }
    Ok(())
}
