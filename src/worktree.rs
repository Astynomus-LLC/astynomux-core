//! Create linked Git worktrees, or remove an unused clean checkout without deleting its branch.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, bail, ensure};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::transport::{create_private_dir, ensure_private_dir};

pub fn validate_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    ensure!(
        (1..=64).contains(&bytes.len())
            && bytes[0].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "name must be 1..=64 ASCII letters, digits, hyphens or underscores and start with a letter or digit"
    );
    Ok(())
}

fn local_git(repo: &Path) -> Command {
    let mut git = Command::new("git");
    // The daemon can itself have been launched from a Git hook.
    for (key, _) in std::env::vars_os() {
        if key
            .as_encoded_bytes()
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"GIT_"))
        {
            git.env_remove(key);
        }
    }
    if let Some(parent) = repo.parent() {
        git.env("GIT_CEILING_DIRECTORIES", parent);
    }
    git.current_dir(repo)
        .args([
            "-c",
            if cfg!(windows) {
                "core.hooksPath=NUL"
            } else {
                "core.hooksPath=/dev/null"
            },
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .kill_on_drop(true)
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    git
}

/// Start the new branch at the requested repository's HEAD, not another local or remote branch.
/// A failed creation (or failed subsequent PTY spawn) never triggers destructive recovery.
pub(crate) async fn create(data_dir: &Path, name: &str, repo: &Path) -> Result<(PathBuf, String)> {
    let path = create_at(data_dir, name, repo, "HEAD", true).await?;
    let base = head_commit(&path).await?;
    Ok((path, base))
}

async fn create_at(
    data_dir: &Path,
    name: &str,
    repo: &Path,
    start: &str,
    checkout: bool,
) -> Result<PathBuf> {
    validate_name(name)?;
    let repo = repo
        .canonicalize()
        .with_context(|| format!("repository {}", repo.display()))?;
    ensure!(
        repo.is_dir(),
        "repository {} is not a directory",
        repo.display()
    );
    let root = std::path::absolute(data_dir)?.join("worktrees");
    // Session metadata returns this path in JSON; reject an unrepresentable OS
    // prefix before making a directory or branch that the client cannot address.
    ensure!(
        root.to_str().is_some(),
        "worktree destination is not valid UTF-8"
    );
    ensure_private_dir(&root).with_context(|| format!("worktree directory {}", root.display()))?;
    let path = root.join(name);

    // git worktree add accepts existing *empty* directories. Reserve this path exclusively,
    // including in the presence of concurrent creates and dangling symlinks.
    create_private_dir(&path)
        .with_context(|| format!("cannot reserve new worktree {}", path.display()))?;

    let mut git = local_git(&repo);
    git.args(["worktree", "add"]);
    if !checkout {
        git.arg("--no-checkout");
    }
    let output = git
        .args(["-b", name, "--"])
        .arg(&path)
        .arg(start)
        .output()
        .await
        .with_context(|| format!("cannot run git worktree add in {}", repo.display()))?;
    if !output.status.success() {
        bail!(
            "git worktree add in {} ({}) for {}: {}",
            repo.display(),
            output.status,
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(path)
}

/// Use the recorded checkout, or fail without touching it. In particular,
/// do not let portable-pty fall back to HOME for a missing worktree.
pub(crate) async fn configure_child(
    path: &Path,
    branch: &str,
    mut remove_env: impl FnMut(&str),
) -> Result<()> {
    let head = local_git(path)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .output()
        .await
        .with_context(|| format!("open worktree {}", path.display()))?;
    ensure!(
        head.status.success()
            && std::str::from_utf8(&head.stdout)?.trim_end() == format!("refs/heads/{branch}"),
        "worktree {} is not on recorded branch {branch}; it was not modified",
        path.display()
    );
    // Changing cwd alone does not isolate Git. GIT_INDEX_FILE or GIT_DIR can
    // redirect every child's Git commands back into the daemon's own checkout.
    // Ask this Git which variables are repo-local; preserve user identity,
    // transport policy and other process settings that are not repo-local.
    let vars = local_git(path)
        .args(["rev-parse", "--local-env-vars"])
        .output()
        .await
        .with_context(|| format!("query Git environment for {}", path.display()))?;
    ensure!(
        vars.status.success(),
        "git rev-parse --local-env-vars: {}",
        String::from_utf8_lossy(&vars.stderr).trim()
    );
    for key in std::str::from_utf8(&vars.stdout)?.lines() {
        remove_env(key);
    }
    Ok(())
}

/// The caller has excluded daemon-owned processes and new launches. Git's own
/// non-forced remove is the final dirt/lock guard against external changes.
pub(crate) async fn remove_clean(data_dir: &Path, path: &Path, branch: &str) -> Result<bool> {
    validate_name(branch)?;
    let root = data_dir.join("worktrees");
    if path != root.join(branch)
        || !path.symlink_metadata()?.is_dir()
        || !path.join(".git").symlink_metadata()?.is_file()
        || path.canonicalize()? != root.canonicalize()?.join(branch)
    {
        return Ok(false);
    }
    let cwd = path.canonicalize()?;
    let top = git_output(
        local_git(path).args(["rev-parse", "--show-toplevel"]),
        "worktree root",
    )
    .await?;
    if Path::new(std::str::from_utf8(&top)?.trim_end_matches(['\r', '\n'])).canonicalize()? != cwd {
        return Ok(false);
    }
    let dirs = git_output(
        local_git(path).args([
            "rev-parse",
            "--absolute-git-dir",
            "--path-format=absolute",
            "--git-common-dir",
        ]),
        "worktree Git directories",
    )
    .await?;
    let mut dirs = std::str::from_utf8(&dirs)?.lines();
    let (Some(admin), Some(common), None) = (dirs.next(), dirs.next(), dirs.next()) else {
        return Ok(false);
    };
    let (admin, common) = (Path::new(admin), Path::new(common));
    if !admin.is_absolute() || !common.is_absolute() || common.canonicalize()?.starts_with(&cwd) {
        return Ok(false);
    }
    let status = git_output(
        local_git(path).args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "--ignored=matching",
        ]),
        "worktree status",
    )
    .await?;
    if !status.is_empty() {
        return Ok(false);
    }
    let head = local_git(path)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .output()
        .await?;
    if !head.status.success()
        || std::str::from_utf8(&head.stdout)?.trim_end_matches(['\r', '\n'])
            != format!("refs/heads/{branch}")
    {
        return Ok(false);
    }
    // A clean porcelain status does not imply a completed Git operation.
    for name in [
        "HEAD.lock",
        "index.lock",
        "MERGE_HEAD",
        "MERGE_AUTOSTASH",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ] {
        match admin.join(name).symlink_metadata() {
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    // Run from outside the checkout (notably, Windows cannot remove a
    // directory used as the deleting Git process's cwd).
    let output = local_git(&root)
        .arg("--git-dir")
        .arg(common)
        .args(["worktree", "remove", "--"])
        .arg(path)
        .output()
        .await?;
    Ok(output.status.success() && !path.exists())
}

/// Snapshot a quiescent, ordinary checkout. The index records modes/blob IDs;
/// the working files are read later. No claim of an atomic filesystem snapshot.
/// We never walk the repo recursively, stage source changes, or follow file symlinks.
pub(crate) struct Snapshot {
    source: PathBuf,
    head: String,
    index: Vec<u8>,
    working: BTreeSet<PathBuf>,
    changed: BTreeSet<PathBuf>,
}

async fn git_output(command: &mut Command, operation: &str) -> Result<Vec<u8>> {
    let output = command
        .output()
        .await
        .with_context(|| format!("run git {operation}"))?;
    ensure!(
        output.status.success(),
        "git {operation}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn git_path(bytes: &[u8]) -> Result<&Path> {
    let path = Path::new(std::str::from_utf8(bytes).context("non-Unicode Git path in handoff")?);
    crate::handoff::validate_relative(path)?;
    Ok(path)
}

async fn head_commit(repo: &Path) -> Result<String> {
    let head = git_output(
        local_git(repo).args(["rev-parse", "--verify", "HEAD^{commit}"]),
        "rev-parse",
    )
    .await?;
    let mut oid = String::from_utf8(head)?;
    oid.truncate(oid.trim_end().len());
    Ok(oid)
}

impl Snapshot {
    pub(crate) async fn capture(source: &Path, branch: &str, base: Option<&str>) -> Result<Self> {
        let actual = git_output(
            local_git(source).args(["symbolic-ref", "--quiet", "HEAD"]),
            "symbolic-ref",
        )
        .await?;
        ensure!(
            std::str::from_utf8(&actual)?.trim_end() == format!("refs/heads/{branch}"),
            "source is not on its recorded branch {branch}"
        );
        let head = head_commit(source).await?;

        let entries = git_output(
            local_git(source).args(["ls-files", "-v", "--stage", "-z"]),
            "ls-files",
        )
        .await?;
        let mut index = Vec::with_capacity(entries.len());
        let mut working = BTreeSet::new();
        for line in entries.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let tab = line
                .iter()
                .position(|&b| b == b'\t')
                .context("invalid Git index entry")?;
            let path = git_path(&line[tab + 1..])?;
            ensure!(
                line.starts_with(b"H ") && line[..tab].ends_with(b" 0"),
                "handoff does not support unmerged, sparse or assume-unchanged entries: {path:?}"
            );
            ensure!(
                !line.starts_with(b"H 160000 "),
                "handoff does not copy submodules: {path:?}"
            );
            // ls-files --stage output is exactly update-index --index-info format.
            index.extend_from_slice(&line[2..]);
            index.push(0);
            working.insert(path.to_owned());
        }
        drop(entries);

        // Status may run a clean/process filter just to inspect a modified file.
        // Never invoke repository/user shell commands. The transfer itself uses
        // literal working bytes and shared Git blobs, not checkout/smudge.
        let filters = local_git(source)
            .args([
                "config",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\..*\.(clean|process|required)$",
            ])
            .output()
            .await?;
        ensure!(
            filters.status.success() || filters.status.code() == Some(1),
            "git config: {}",
            String::from_utf8_lossy(&filters.stderr)
        );
        let mut status = local_git(source);
        for key in filters.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let key = std::str::from_utf8(key)?;
            let value = if key.ends_with(".required") {
                "false"
            } else {
                ""
            };
            status.arg("-c").arg(format!("{key}={value}"));
        }
        let listing = git_output(
            status.args([
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ]),
            "status",
        )
        .await?;
        let mut changed = BTreeSet::new();
        if let Some(base) = base.filter(|base| *base != head) {
            let committed = git_output(
                local_git(source).args([
                    "diff-tree",
                    "-r",
                    "--no-commit-id",
                    "--no-renames",
                    "--name-only",
                    "-z",
                    base,
                    &head,
                    "--",
                ]),
                "diff-tree from task fork",
            )
            .await?;
            for file in committed.split(|&b| b == 0).filter(|s| !s.is_empty()) {
                changed.insert(git_path(file)?.to_owned());
            }
        }
        for entry in listing.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            ensure!(entry.get(2) == Some(&b' '), "invalid Git status entry");
            ensure!(
                !entry.ends_with(b"/"),
                "handoff cannot copy a nested repository"
            );
            let path = git_path(&entry[3..])?;
            match &entry[..2] {
                b" A" => bail!("stage or unstage the intent-to-add entry before handoff: {path:?}"),
                b"??" => {
                    working.insert(path.to_owned());
                }
                [_, b'D'] => {
                    working.remove(path);
                }
                _ => {}
            }
            changed.insert(path.to_owned());
        }
        Ok(Self {
            source: source.to_owned(),
            head,
            index,
            working,
            changed,
        })
    }

    pub(crate) fn files_changed(&self) -> impl Iterator<Item = &PathBuf> {
        self.changed.iter()
    }

    pub(crate) async fn materialize(self, data_dir: &Path, name: &str) -> Result<PathBuf> {
        let path = create_at(data_dir, name, &self.source, &self.head, false).await?;
        let result: Result<()> = async {
            let mut child = local_git(&path)
                .args([
                    "-c",
                    "core.splitIndex=false",
                    "update-index",
                    "-z",
                    "--index-info",
                ])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let mut stdin = child
                .stdin
                .take()
                .context("opening git update-index stdin")?;
            let (_, output) = tokio::try_join!(
                async move { stdin.write_all(&self.index).await },
                child.wait_with_output()
            )?;
            ensure!(
                output.status.success(),
                "git update-index: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let dest = path.clone();
            tokio::task::spawn_blocking(move || copy_manifest(&self.source, &dest, self.working))
                .await??;
            Ok(())
        }
        .await;
        result.with_context(|| format!("handoff worktree retained at {}", path.display()))?;
        Ok(path)
    }
}

fn copy_manifest(source: &Path, dest: &Path, paths: BTreeSet<PathBuf>) -> Result<()> {
    // Directories exist only to contain a Git-enumerated leaf. No empty dirs,
    // ignored files, hardlink topology, ACLs or extended attributes are copied.
    let mut previous_parent = PathBuf::new();
    for path in paths {
        let parent = path.parent().context("Git path missing parent")?;
        if parent != previous_parent {
            let mut from = source.to_owned();
            let mut to = dest.to_owned();
            for component in parent.components() {
                from.push(component.as_os_str());
                to.push(component.as_os_str());
                ensure!(
                    fs::symlink_metadata(&from)?.is_dir(),
                    "not a source directory: {from:?}"
                );
                match fs::create_dir(&to) {
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        ensure!(
                            fs::symlink_metadata(&to)?.is_dir(),
                            "not a destination directory: {to:?}"
                        );
                    }
                    r => r?,
                }
            }
            previous_parent = parent.to_owned();
        }
        let from = source.join(&path);
        let to = dest.join(&path);
        let metadata = fs::symlink_metadata(&from)
            .with_context(|| format!("inspect handoff file {path:?}"))?;
        if metadata.is_file() {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                options.mode(0o666 | (metadata.permissions().mode() & 0o111));
            }
            let mut dst = options.open(&to)?;
            std::io::copy(&mut fs::File::open(&from)?, &mut dst)?;
        } else if metadata.is_symlink() {
            let target = fs::read_link(&from)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &to)?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::{FileTypeExt, symlink_dir, symlink_file};
                if metadata.file_type().is_symlink_dir() {
                    symlink_dir(target, &to)?;
                } else {
                    symlink_file(target, &to)?;
                }
            }
        } else {
            bail!("cannot copy non-regular handoff file {path:?}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejects_paths_options_and_invalid_git_ref_characters() {
        for name in [
            "",
            "../x",
            "a/b",
            "a\\b",
            "-f",
            "x.lock",
            "a b",
            "x\n",
            "é",
            &"a".repeat(65),
        ] {
            assert!(validate_name(name).is_err(), "{name:?}");
        }
        validate_name("feature-1_local").unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_unicode_destination_is_rejected_without_creating_state() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join(OsStr::from_bytes(b"tree-\xff"));
        let error = create(&data, "branch", dir.path()).await.unwrap_err();
        assert!(error.to_string().contains("UTF-8"));
        assert!(!data.exists());
    }

    #[tokio::test]
    async fn existing_empty_or_user_populated_directory_is_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("worktrees");
        ensure_private_dir(&root).unwrap();
        let path = root.join("occupied");
        fs::create_dir(&path).unwrap();
        for with_file in [false, true] {
            if with_file {
                fs::write(path.join("dirty"), b"keep").unwrap();
            }
            let error = create(dir.path(), "occupied", dir.path())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("cannot reserve new worktree"));
            if with_file {
                assert_eq!(fs::read(path.join("dirty")).unwrap(), b"keep");
            }
        }
    }
}
