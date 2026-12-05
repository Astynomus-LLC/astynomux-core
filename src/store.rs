//! The OS lock covers recovery, restore and every save, even when two daemons
//! with different socket names select the same data directory.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Seek, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeOwned, DeserializeSeed, IgnoredAny, MapAccess, Visitor},
};

use crate::transport::{ensure_private_dir, lock_file, open_regular};

const STATE: &str = "state.json";
const TEMP: &str = "state.json.tmp";
const VERSION: Version = Version { major: 1, minor: 6 };

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Version {
    major: u64,
    minor: u64,
}

#[derive(Deserialize)]
struct Header {
    version: Version,
}

#[derive(Serialize)]
struct Snapshot<'a, T> {
    version: Version,
    #[serde(flatten)]
    payload: &'a T,
}

// Deserialize directly into T rather than serde's #[flatten] content buffer.
// This also lets T reject unknown fields without seeing the envelope's version.
struct Payload<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Payload<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields<A>(A);
        impl<'de, A: MapAccess<'de>> MapAccess<'de> for Fields<A> {
            type Error = A::Error;
            fn next_key_seed<K: DeserializeSeed<'de>>(
                &mut self,
                seed: K,
            ) -> Result<Option<K::Value>, A::Error> {
                while let Some(key) = self.0.next_key::<String>()? {
                    if key != "version" {
                        return seed
                            .deserialize(de::value::StringDeserializer::new(key))
                            .map(Some);
                    }
                    self.0.next_value::<IgnoredAny>()?;
                }
                Ok(None)
            }
            fn next_value_seed<V: DeserializeSeed<'de>>(
                &mut self,
                seed: V,
            ) -> Result<V::Value, A::Error> {
                self.0.next_value_seed(seed)
            }
        }
        struct Object<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
            type Value = Payload<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a snapshot object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(Fields(map))).map(Payload)
            }
        }
        deserializer.deserialize_map(Object(std::marker::PhantomData))
    }
}

pub(crate) struct Store {
    dir: PathBuf,
    _lease: File,
}

impl Store {
    pub(crate) fn open(data_dir: &Path) -> Result<Self> {
        ensure_private_dir(data_dir)
            .with_context(|| format!("private data directory {}", data_dir.display()))?;
        let lease = data_dir.join("state.lock");
        let lease = lock_file(&lease).with_context(|| {
            format!(
                "lock {} (another daemon may own this directory)",
                lease.display()
            )
        })?;
        let orphan = data_dir.join(TEMP);
        match open_regular(&orphan, OpenOptions::new().read(true)) {
            Ok(file) => {
                drop(file);
                fs::remove_file(&orphan)
                    .with_context(|| format!("remove abandoned {}", orphan.display()))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("inspect abandoned {}", orphan.display()));
            }
        }
        Ok(Self {
            dir: data_dir.into(),
            _lease: lease,
        })
    }

    pub(crate) fn check_socket_path(&self, path: &Path) -> Result<()> {
        let name = path
            .file_name()
            .context("socket path needs a filename")?
            .as_encoded_bytes();
        // Case-insensitive APFS and NTFS are common. On Windows a non-verbatim
        // pathname may also lose trailing dots/spaces or address a named stream.
        #[cfg(windows)]
        let name = name.split(|&b| b == b':').next().unwrap().trim_ascii_end();
        #[cfg(windows)]
        let name = &name[..name
            .iter()
            .rposition(|b| !matches!(b, b'.' | b' '))
            .map_or(0, |i| i + 1)];
        let archive = b"state.json.corrupt.";
        let reserved = [STATE, TEMP, "state.lock"]
            .iter()
            .any(|s| name.eq_ignore_ascii_case(s.as_bytes()))
            || name
                .get(..archive.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(archive));
        if reserved {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            ensure_private_dir(parent)?;
            ensure!(
                !crate::transport::same_directory(&self.dir, parent)?,
                "socket path {} collides with a reserved snapshot name",
                path.display()
            );
        }
        Ok(())
    }

    pub(crate) fn save<T: Serialize>(&self, payload: &T) -> Result<()> {
        let state = self.dir.join(STATE);
        let tmp = self.dir.join(TEMP);
        let file = open_regular(&tmp, OpenOptions::new().write(true).create_new(true))
            .with_context(|| format!("create {}", tmp.display()))?;
        let save = || -> Result<()> {
            let mut out = BufWriter::new(file);
            serde_json::to_writer(
                &mut out,
                &Snapshot {
                    version: VERSION,
                    payload,
                },
            )?;
            out.flush()?;
            out.get_ref().sync_all()?;
            drop(out);
            // Besides config validation, check the filesystem itself: aliases
            // (e.g. a case-insensitive mount) must never let a checkpoint
            // replace a socket, symlink, or other unexpected object.
            match fs::symlink_metadata(&state) {
                Ok(m) => crate::transport::require_regular(&state, &m)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            move_file(&tmp, &state, true)?;
            Ok(())
        };
        let result = save();
        if result.is_err() {
            // Never roll back or truncate the last committed snapshot. A crash
            // here can leave only the reserved TEMP, cleaned under the next lease.
            let _ = fs::remove_file(&tmp);
        }
        result.with_context(|| format!("save {}", state.display()))?;
        #[cfg(unix)]
        sync_directory(&self.dir)
            .with_context(|| format!("sync directory {}", self.dir.display()))?;
        Ok(())
    }

    pub(crate) fn load<T: DeserializeOwned, R>(
        &self,
        restore: impl FnOnce(T) -> Result<R>,
    ) -> Result<Option<R>> {
        let state = self.dir.join(STATE);
        let file = match open_regular(&state, OpenOptions::new().read(true)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("open {}", state.display())),
        };
        let mut input = BufReader::new(file);
        // Unknown versions need not share *any* payload fields with v1.1.
        // Ignoring their values on the first pass also accepts arbitrary key order.
        let header = match serde_json::from_reader::<_, Header>(&mut input) {
            Ok(h) => h,
            Err(e) => {
                drop(input);
                return self.decode_error(&state, e);
            }
        };
        ensure!(
            header.version.major == VERSION.major
                && (1..=VERSION.minor).contains(&header.version.minor),
            "unsupported state version {}.{} in {} (expected 1.1 through {}.{}); file unchanged",
            header.version.major,
            header.version.minor,
            state.display(),
            VERSION.major,
            VERSION.minor
        );
        input
            .rewind()
            .with_context(|| format!("rewind {}", state.display()))?;
        let saved = match serde_json::from_reader::<_, Payload<T>>(input) {
            Ok(Payload(t)) => t,
            Err(e) => return self.decode_error(&state, e),
        };
        match restore(saved) {
            Ok(r) => Ok(Some(r)),
            Err(e)
                if e.downcast_ref::<io::Error>().is_some_and(|io| {
                    !matches!(
                        io.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
                    )
                }) =>
            {
                Err(e).with_context(|| format!("restore {}", state.display()))
            }
            Err(e) => self.quarantine(&state, e),
        }
    }

    fn decode_error<R>(&self, state: &Path, error: serde_json::Error) -> Result<Option<R>> {
        if error.is_io() {
            return Err(error).with_context(|| format!("read {}", state.display()));
        }
        self.quarantine(state, error.into())
    }

    fn quarantine<R>(&self, state: &Path, problem: anyhow::Error) -> Result<Option<R>> {
        for n in 1_u64.. {
            let dest = self.dir.join(format!("{STATE}.corrupt.{n}"));
            match move_file(state, &dest, false) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                other => other.with_context(|| {
                    format!(
                        "cannot preserve corrupt {} as {} ({problem:#})",
                        state.display(),
                        dest.display()
                    )
                })?,
            }
            #[cfg(unix)]
            sync_directory(&self.dir)
                .with_context(|| format!("sync quarantine {}", dest.display()))?;
            eprintln!(
                "corrupt {}: {problem:#}; preserved as {}; starting empty",
                state.display(),
                dest.display()
            );
            return Ok(None);
        }
        anyhow::bail!(
            "no quarantine name available for {}: {problem:#}",
            state.display()
        )
    }
}

#[cfg(unix)]
fn sync_directory(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(unix)]
fn move_file(src: &Path, dst: &Path, replace: bool) -> io::Result<()> {
    if replace {
        return fs::rename(src, dst);
    }
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, src, CWD, dst, RenameFlags::NOREPLACE).map_err(Into::into)
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        // Both names are in the locked directory. Do not overwrite an archive
        // on hosts without a no-replace rename primitive.
        fs::hard_link(src, dst)?;
        sync_directory(dst.parent().unwrap())?;
        fs::remove_file(src)
    }
}

#[cfg(windows)]
fn move_file(src: &Path, dst: &Path, replace: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    // SAFETY: Both paths are NUL-terminated and live for the call. No copy
    // fallback: this is a same-directory filesystem rename.
    if unsafe { MoveFileExW(wide(src).as_ptr(), wide(dst).as_ptr(), flags) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::ser::{Error as _, SerializeMap};

    #[derive(Debug, Deserialize, Serialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Data {
        sequence: u32,
    }

    fn case() -> (tempfile::TempDir, PathBuf, Store) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("data");
        let store = Store::open(&dir).unwrap();
        (root, dir, store)
    }

    #[test]
    fn failed_serialization_cannot_publish_a_partial_replacement() {
        struct Fault;
        impl Serialize for Fault {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(None)?;
                // Force BufWriter to send data to the actual file before failing.
                map.serialize_entry("sequence", &"x".repeat(65536))?;
                Err(S::Error::custom("injected serializer failure"))
            }
        }
        let (_root, dir, store) = case();
        store.save(&Data { sequence: 9 }).unwrap();
        let before = fs::read(dir.join(STATE)).unwrap();
        assert!(store.save(&Fault).is_err());
        assert_eq!(fs::read(dir.join(STATE)).unwrap(), before);
        assert_eq!(
            store.load(Ok::<Data, _>).unwrap(),
            Some(Data { sequence: 9 })
        );
        assert!(!dir.join(TEMP).exists());
    }

    #[test]
    fn abrupt_exit_during_temp_write_releases_lock_without_publishing() {
        const CHILD: &str = "ASTYNOMUX_TEST_STORE_ABORT";
        if let Some(dir) = std::env::var_os(CHILD) {
            struct Halt;
            impl Serialize for Halt {
                fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                    let mut map = s.serialize_map(None)?;
                    map.serialize_entry("sequence", &"x".repeat(65536))?;
                    #[cfg(unix)]
                    {
                        use rustix::process::{Signal, getpid, kill_process};
                        kill_process(getpid(), Signal::KILL).unwrap();
                        unreachable!("SIGKILL returned");
                    }
                    #[cfg(windows)]
                    std::process::exit(71) // no Rust destructors run
                }
            }
            Store::open(Path::new(&dir)).unwrap().save(&Halt).unwrap();
            panic!("fault injector did not exit");
        }
        let (_root, dir, store) = case();
        store.save(&Data { sequence: 17 }).unwrap();
        assert!(Store::open(&dir).is_err());
        drop(store);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::abrupt_exit_during_temp_write_releases_lock_without_publishing",
            ])
            .env(CHILD, &dir)
            .status()
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                status.signal(),
                Some(rustix::process::Signal::KILL.as_raw())
            );
        }
        #[cfg(windows)]
        assert_eq!(status.code(), Some(71));
        assert!(dir.join(TEMP).metadata().unwrap().len() > 0);
        let store = Store::open(&dir).unwrap();
        assert_eq!(
            store.load(Ok::<Data, _>).unwrap(),
            Some(Data { sequence: 17 })
        );
        store.save(&Data { sequence: 18 }).unwrap();
        assert_eq!(
            store.load(Ok::<Data, _>).unwrap(),
            Some(Data { sequence: 18 })
        );
    }

    #[test]
    fn semantic_failure_archives_exact_bytes_without_clobber() {
        let (_root, dir, store) = case();
        let old = dir.join("state.json.corrupt.1");
        fs::write(&old, "first failure").unwrap();
        let json = br#"{ "sequence":0, "version":{"major":1,"minor":1} }"#;
        fs::write(dir.join(STATE), json).unwrap();
        let result = store.load::<Data, ()>(|_| anyhow::bail!("invalid sequence"));
        assert!(result.unwrap().is_none());
        assert_eq!(fs::read(&old).unwrap(), b"first failure");
        assert_eq!(fs::read(dir.join("state.json.corrupt.2")).unwrap(), json);
        assert!(!dir.join(STATE).exists());
    }

    #[test]
    fn unfamiliar_payload_with_different_version_is_not_quarantined() {
        let (_root, dir, store) = case();
        for (major, minor) in [(1, 0), (1, VERSION.minor + 1), (2, 0)] {
            let json =
                format!(r#"{{"sequence":false,"version":{{"major":{major},"minor":{minor}}}}}"#);
            fs::write(dir.join(STATE), &json).unwrap();
            let error = store.load(Ok::<Data, _>).unwrap_err().to_string();
            assert!(error.contains(&format!("{major}.{minor}")));
            assert_eq!(fs::read(dir.join(STATE)).unwrap(), json.as_bytes());
        }
    }

    #[test]
    fn system_read_failure_is_not_empty_or_corruption() {
        let (_root, dir, store) = case();
        // Reading a directory fails deterministically even for root.
        fs::create_dir(dir.join(STATE)).unwrap();
        assert!(store.load(Ok::<Data, _>).is_err());
        assert!(dir.join(STATE).is_dir());
        assert!(!dir.join("state.json.corrupt.1").exists());
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_refuses_to_replace_a_socket() {
        let (_root, dir, store) = case();
        let path = dir.join(STATE);
        let _serving = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(store.save(&Data { sequence: 1 }).is_err());
        std::os::unix::net::UnixStream::connect(path).unwrap();
    }

    #[test]
    fn reserved_socket_names_are_rejected_even_via_parent_alias() {
        let (_root, dir, store) = case();
        ensure_private_dir(&dir.join("nested")).unwrap();
        let alias = dir.join("nested").join("..");
        for name in [
            "state.json",
            "state.json.tmp",
            "state.lock",
            "state.json.corrupt.1",
        ] {
            assert!(store.check_socket_path(&alias.join(name)).is_err());
        }
        assert!(
            store
                .check_socket_path(&dir.join("nested/state.json"))
                .is_ok()
        );
        assert!(store.check_socket_path(&dir.join("sock")).is_ok());
    }
}
