//! The session launch directory is the only ambient authority acquired here.
//! Agent paths never go back through an ambient filesystem API.

use std::{
    io::{self, Read, Seek, Write},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use serde::Deserialize;

const MAX_FILE_BYTES: usize = 1024 * 1024;

pub(super) struct Root {
    dir: Dir,
    cwd: PathBuf,
    canonical: PathBuf,
}

#[derive(Deserialize)]
pub(super) struct ReadText {
    path: String,
    line: Option<u64>,
    limit: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct WriteText {
    path: String,
    content: String,
}

pub(super) enum Request {
    Read(ReadText),
    Write(WriteText),
}

pub(super) enum Reply {
    Content(String),
    Written {
        path: String,
        before: Option<String>,
        after: String,
    },
}

impl Root {
    pub(super) fn open(cwd: PathBuf) -> Result<Self> {
        ensure!(cwd.is_absolute(), "ACP workspace must be absolute");
        let canonical = std::fs::canonicalize(&cwd)?;
        let dir = Dir::open_ambient_dir(&canonical, cap_std::ambient_authority())?;
        Ok(Self {
            dir,
            cwd,
            canonical,
        })
    }

    fn relative<'a>(&self, path: &'a str, write: bool) -> Result<&'a Path> {
        let path = Path::new(path);
        let relative = path
            .strip_prefix(&self.cwd)
            .or_else(|_| path.strip_prefix(&self.canonical))
            .context("path is outside the ACP workspace")?;
        ensure!(relative.file_name().is_some(), "expected a file path");
        for part in relative.components() {
            let Component::Normal(name) = part else {
                anyhow::bail!("invalid workspace path")
            };
            let name = name.to_str().context("expected a UTF-8 path")?;
            // Without a human approval channel, never write through a hidden
            // directory or to dotfiles (VCS hooks/config, editor/agent policy).
            ensure!(
                !(write && name.starts_with('.')),
                "protected workspace path"
            );
            #[cfg(windows)]
            {
                // Don't accept alternate data streams, DOS devices, or 8.3
                // aliases which could hide a protected component.
                let stem = name
                    .split('.')
                    .next()
                    .unwrap()
                    .trim_end_matches(' ')
                    .to_ascii_uppercase();
                let device = matches!(
                    stem.as_str(),
                    "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
                ) || ["COM", "LPT"].into_iter().any(|prefix| {
                    stem.strip_prefix(prefix).is_some_and(|n| {
                        matches!(
                            n,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        )
                    })
                });
                ensure!(
                    !device
                        && !name.contains(':')
                        && !name.ends_with(['.', ' '])
                        && !(write && name.contains('~')),
                    "unsafe Windows file name"
                );
            }
        }
        Ok(relative)
    }

    fn read_file(&self, relative: &Path) -> Result<String> {
        ensure!(self.dir.metadata(relative)?.is_file(), "not a regular file");
        read_text(&mut self.dir.open_with(relative, &open_options())?)
    }

    /// Some native edit records carry a patch rather than whole file images.
    /// Give translators only the same bounded, capability-scoped text read as ACP.
    pub(super) fn snapshot(&self, path: &str) -> Result<Option<String>> {
        let absolute = self.cwd.join(path);
        let relative = self.relative(absolute.to_str().context("invalid file path")?, false)?;
        match self.read_file(relative) {
            Ok(text) => Ok(Some(text)),
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub(super) fn handle(&self, request: Request) -> Result<Reply> {
        match request {
            Request::Read(ReadText { path, line, limit }) => {
                let line = line.unwrap_or(1);
                ensure!(line != 0, "line numbers start at 1");
                let relative = self.relative(&path, false)?;
                let mut text = self.read_file(relative)?;
                if line != 1 || limit.is_some() {
                    let start = after_lines(&text, line - 1);
                    let end = limit.map_or(text.len(), |n| start + after_lines(&text[start..], n));
                    text.truncate(end);
                    text.drain(..start);
                }
                Ok(Reply::Content(text))
            }
            Request::Write(WriteText { path, content }) => {
                ensure!(content.len() <= MAX_FILE_BYTES, "file exceeds 1 MiB");
                ensure!(!content.contains('\0'), "not a text file");
                let relative = self.relative(&path, true)?;
                // No intermediate symlink may redirect a write into a protected
                // directory. Walk *open directories*, not checked path strings.
                let mut parent = None;
                for name in relative.parent().unwrap().iter() {
                    parent = Some(
                        parent
                            .as_ref()
                            .unwrap_or(&self.dir)
                            .open_dir_nofollow(name)?,
                    );
                }
                let dir = parent.as_ref().unwrap_or(&self.dir);
                let name = relative.file_name().unwrap();
                let mut options = open_options();
                options.write(true).follow(FollowSymlinks::No);
                let (mut file, before) = match dir.symlink_metadata(name) {
                    Ok(metadata) => {
                        ensure!(metadata.is_file(), "not a regular file");
                        // Validate and read the exact descriptor that will be
                        // written. In particular never open with O_TRUNC.
                        let mut file = dir.open_with(name, &options)?;
                        ensure!(
                            file.metadata()?.nlink() == 1,
                            "refusing to write a hard link"
                        );
                        let before = read_text(&mut file)?;
                        file.rewind()?;
                        (file, Some(before))
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        (dir.open_with(name, options.create_new(true))?, None)
                    }
                    Err(err) => return Err(err.into()),
                };
                if before.as_ref() != Some(&content) {
                    file.write_all(content.as_bytes())?;
                    file.set_len(content.len() as u64)?;
                }
                Ok(Reply::Written {
                    path,
                    before,
                    after: content,
                })
            }
        }
    }
}

fn open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY);
    }
    options
}

fn read_text(file: &mut File) -> Result<String> {
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "not a regular file");
    ensure!(
        metadata.len() <= MAX_FILE_BYTES as u64,
        "file exceeds 1 MiB"
    );
    let mut text = String::with_capacity(metadata.len() as usize);
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() <= MAX_FILE_BYTES, "file exceeds 1 MiB");
    ensure!(!text.contains('\0'), "not a text file");
    Ok(text)
}

/// Byte offset immediately after n complete lines, capped at EOF. Keeping
/// terminators preserves LF/CRLF and a final unterminated line exactly.
fn after_lines(text: &str, n: u64) -> usize {
    if n == 0 {
        return 0;
    }
    usize::try_from(n - 1)
        .ok()
        .and_then(|n| text.match_indices('\n').nth(n))
        .map_or(text.len(), |(offset, _)| offset + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn read(root: &Root, path: &Path, line: Option<u64>, limit: Option<u64>) -> Result<String> {
        let Reply::Content(text) = root.handle(Request::Read(ReadText {
            path: path.to_str().unwrap().into(),
            line,
            limit,
        }))?
        else {
            unreachable!()
        };
        Ok(text)
    }

    fn write(root: &Root, path: &Path, text: &str) -> Result<Option<String>> {
        let Reply::Written { before, .. } = root.handle(Request::Write(WriteText {
            path: path.to_str().unwrap().into(),
            content: text.into(),
        }))?
        else {
            unreachable!()
        };
        Ok(before)
    }

    #[test]
    fn line_windows_preserve_exact_text() -> Result<()> {
        let temp = tempdir()?;
        let root = Root::open(temp.path().into())?;
        let file = temp.path().join("example");
        fs::write(&file, "α\r\n\nβ\nlast")?;
        assert_eq!(read(&root, &file, Some(2), Some(2))?, "\nβ\n");
        assert_eq!(read(&root, &file, Some(4), None)?, "last");
        assert_eq!(read(&root, &file, Some(u64::MAX), None)?, "");
        assert_eq!(read(&root, &file, None, Some(0))?, "");
        assert!(read(&root, &file, Some(0), None).is_err());
        Ok(())
    }

    #[test]
    fn writes_observe_exact_preimage_and_do_not_destroy_unreadable_text() -> Result<()> {
        let temp = tempdir()?;
        let root = Root::open(temp.path().into())?;
        let path = temp.path().join("story");
        assert_eq!(write(&root, &path, "")?, None);
        assert_eq!(write(&root, &path, "longer")?.as_deref(), Some(""));
        assert_eq!(write(&root, &path, "短")?.as_deref(), Some("longer"));
        assert_eq!(fs::read_to_string(&path)?, "短");
        for bytes in [vec![0xff], vec![0], vec![b'x'; MAX_FILE_BYTES + 1]] {
            fs::write(&path, &bytes)?;
            assert!(write(&root, &path, "replace").is_err());
            assert_eq!(fs::read(&path)?, bytes);
        }
        Ok(())
    }

    #[test]
    fn writes_reject_protected_paths_and_hard_links() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(workspace.join(".git"))?;
        let root = Root::open(workspace.clone())?;
        let other = temp.path().join("outside");
        fs::write(&other, "original")?;
        fs::hard_link(&other, workspace.join("alias"))?;
        for path in [
            workspace.join("alias"),
            workspace.join(".git/config"),
            other.clone(),
            workspace.join("../outside"),
            PathBuf::from("relative"),
        ] {
            assert!(write(&root, &path, "modified").is_err());
        }
        assert_eq!(fs::read_to_string(other)?, "original");
        assert!(!workspace.join(".git/config").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_fifos_cannot_redirect_or_block_io() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir(&workspace)?;
        let root = Root::open(workspace.clone())?;
        let outer_file = temp.path().join("outside");
        fs::write(&outer_file, "untouched")?;
        symlink("../outside", workspace.join("leaf"))?;
        symlink("..", workspace.join("parent"))?;
        nix::unistd::mkfifo(&workspace.join("pipe"), nix::sys::stat::Mode::S_IRWXU)?;
        for path in ["leaf", "parent/outside", "pipe"] {
            let path = workspace.join(path);
            assert!(read(&root, &path, None, None).is_err());
            assert!(write(&root, &path, "bad").is_err());
        }
        assert_eq!(fs::read_to_string(&outer_file)?, "untouched");
        Ok(())
    }
}
