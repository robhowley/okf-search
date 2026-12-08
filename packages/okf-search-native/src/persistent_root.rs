//! Local-filesystem namespace for live indexes. No reclamation or power-loss guarantee.
//! Writers retain the root lock before resolving CURRENT. Readers retain only a
//! shared directory lease, until all mappings and in-flight uses have gone away.
use super::persistent::PersistentError;
use fs4::fs_std::FileExt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

// Independent of the portable snapshot format. Bump the relevant revision when
// the persistent schema, analyzer, or preparation semantics change.
const FORMAT: &str = "okf-native\nformat=1\nschema=1\nanalyzer=1\npreparation=1\ntantivy=0.26.1\n";
const LEASE: &str = "LEASE";

#[derive(Debug, Default)]
pub(super) struct WriterRelease {
    released: std::sync::Mutex<bool>,
    changed: std::sync::Condvar,
}

impl WriterRelease {
    pub(super) fn wait(&self) {
        let released = self.released.lock().unwrap();
        drop(
            self.changed
                .wait_while(released, |released| !*released)
                .unwrap(),
        );
    }
}

#[derive(Debug)]
pub(super) struct WriterGuard {
    file: File,
    pub(super) release: std::sync::Arc<WriterRelease>,
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        // Only the final Arc owner releases writer exclusivity.
        let _ = FileExt::unlock(&self.file);
        *self.release.released.lock().unwrap() = true;
        self.release.changed.notify_all();
    }
}

pub(super) fn lock_writer(root: &Path) -> Result<WriterGuard, PersistentError> {
    fs::create_dir_all(root)?;
    // Never truncate or remove lock files: every process must lock the same inode.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("WRITER_LOCK"))?;
    if !FileExt::try_lock_exclusive(&lock)? {
        return Err(PersistentError::WriterBusy);
    }
    Ok(WriterGuard {
        file: lock,
        release: std::sync::Arc::default(),
    })
}

fn validate_name(name: &str) -> Result<(), PersistentError> {
    // A portable single path component, never an absolute path, dot, or traversal.
    if !name.starts_with("index-")
        || name.len() <= "index-".len()
        || name.len() > 128
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(PersistentError::Invalid(
            "invalid CURRENT index name".into(),
        ));
    }
    Ok(())
}

pub(super) fn read_current(root: &Path) -> Result<Option<String>, PersistentError> {
    let file = match super::persistence::open_regular(&root.join("CURRENT")) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    // Bound malformed metadata rather than reading arbitrary file sizes.
    file.take(130).read_to_end(&mut bytes)?;
    let value = std::str::from_utf8(&bytes)
        .map_err(|_| PersistentError::Invalid("CURRENT is not UTF-8".into()))?;
    let name = value.strip_suffix('\n').unwrap_or(value);
    validate_name(name)?;
    Ok(Some(name.into()))
}

/// Caller must retain the root writer lock. Allocation never publishes CURRENT.
/// Even incomplete allocations are retained; names are not recycled.
pub(super) fn allocate_index(root: &Path) -> Result<String, PersistentError> {
    let path = tempfile::Builder::new()
        .prefix("index-")
        .rand_bytes(32)
        .tempdir_in(root)?
        .keep();
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let lease = File::create(path.join(LEASE))?;
    lease.sync_all()?;
    let mut format = File::create(path.join("FORMAT"))?;
    format.write_all(FORMAT.as_bytes())?;
    format.sync_all()?;
    Ok(name)
}

pub(super) fn index_path(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

pub(super) fn check_format(path: &Path) -> Result<(), PersistentError> {
    let file = match super::persistence::open_regular(&path.join("FORMAT")) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(PersistentError::Invalid("missing index FORMAT".into()));
        }
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(FORMAT.len() as u64 + 1).read_to_end(&mut bytes)?;
    if bytes != FORMAT.as_bytes() {
        return Err(PersistentError::Invalid("incompatible index FORMAT".into()));
    }
    Ok(())
}

/// Caller retains the writer lock and validates a complete initial Tantivy commit
/// before calling. This helper checks compatibility, not Tantivy contents.
/// Replacement is atomic on supported local filesystems. No fallible operation
/// follows replacement, so an error never reports a known successful publication.
pub(super) fn publish_current(root: &Path, name: &str) -> Result<(), PersistentError> {
    validate_name(name)?;
    check_format(&index_path(root, name))?;
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    writeln!(temporary, "{name}")?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(root.join("CURRENT"))
        .map_err(|e| e.error)?;
    Ok(())
}

pub(super) fn open_leased(root: &Path) -> Result<(String, PathBuf, File), PersistentError> {
    loop {
        let name = read_current(root)?.ok_or(PersistentError::NotInitialized)?;
        let path = index_path(root, &name);
        // Open only an existing lease. Creating one could lock a different inode
        // from the directory's owner or a future reclaimer.
        let lease = match super::persistence::open_regular(&path.join(LEASE)) {
            Ok(lease) => lease,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if read_current(root)?.as_deref() != Some(&name) {
                    continue;
                }
                return Err(PersistentError::Invalid(
                    "CURRENT target has no lease".into(),
                ));
            }
            Err(error) => return Err(error.into()),
        };
        FileExt::lock_shared(&lease)?;
        if read_current(root)?.as_deref() != Some(&name) {
            continue;
        }
        check_format(&path)?;
        return Ok((name, path, lease));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_does_not_create_root_or_missing_lease() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("absent");
        assert!(read_current(&root).unwrap().is_none());
        assert!(matches!(
            open_leased(&root),
            Err(PersistentError::NotInitialized)
        ));
        assert!(!root.exists());
        let _writer = lock_writer(&root).unwrap();
        let name = allocate_index(&root).unwrap();
        publish_current(&root, &name).unwrap();
        let lease = index_path(&root, &name).join(LEASE);
        fs::remove_file(&lease).unwrap();
        assert!(matches!(
            open_leased(&root),
            Err(PersistentError::Invalid(_))
        ));
        assert!(!lease.exists());
    }

    #[test]
    fn writer_is_exclusive_and_released_on_close() {
        let temp = tempfile::tempdir().unwrap();
        let writer = lock_writer(temp.path()).unwrap();
        assert!(matches!(
            lock_writer(temp.path()),
            Err(PersistentError::WriterBusy)
        ));
        drop(writer);
        assert!(lock_writer(temp.path()).is_ok());
    }

    #[test]
    fn allocation_is_unique_and_unpublished() {
        let temp = tempfile::tempdir().unwrap();
        let _writer = lock_writer(temp.path()).unwrap();
        let first = allocate_index(temp.path()).unwrap();
        let second = allocate_index(temp.path()).unwrap();
        assert_ne!(first, second);
        assert!(read_current(temp.path()).unwrap().is_none());
        for name in [first, second] {
            let path = index_path(temp.path(), &name);
            check_format(&path).unwrap();
            assert!(path.join(LEASE).is_file());
        }
    }

    #[test]
    fn readers_coexist_with_writer_and_survive_publication() {
        let temp = tempfile::tempdir().unwrap();
        let writer = lock_writer(temp.path()).unwrap();
        let first = allocate_index(temp.path()).unwrap();
        publish_current(temp.path(), &first).unwrap();
        let (name, path, lease1) = open_leased(temp.path()).unwrap();
        let (_, _, lease2) = open_leased(temp.path()).unwrap();
        assert_eq!(name, first);
        let exclusive = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.join(LEASE))
            .unwrap();
        assert!(!FileExt::try_lock_exclusive(&exclusive).unwrap());
        let second = allocate_index(temp.path()).unwrap();
        publish_current(temp.path(), &second).unwrap();
        assert_eq!(open_leased(temp.path()).unwrap().0, second);
        check_format(&path).unwrap();
        drop(lease1);
        assert!(!FileExt::try_lock_exclusive(&exclusive).unwrap());
        drop(lease2);
        assert!(FileExt::try_lock_exclusive(&exclusive).unwrap());
        drop(writer);
        assert_eq!(open_leased(temp.path()).unwrap().0, second);
    }

    #[test]
    fn concurrent_publication_keeps_each_open_on_one_leased_directory() {
        let temp = tempfile::tempdir().unwrap();
        let _writer = lock_writer(temp.path()).unwrap();
        let first = allocate_index(temp.path()).unwrap();
        publish_current(temp.path(), &first).unwrap();
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                for _ in 0..200 {
                    let (name, path, lease) = open_leased(temp.path()).unwrap();
                    assert_eq!(path, index_path(temp.path(), &name));
                    check_format(&path).unwrap();
                    let exclusive = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(path.join(LEASE))
                        .unwrap();
                    assert!(!FileExt::try_lock_exclusive(&exclusive).unwrap());
                    drop(lease);
                }
            });
            for _ in 0..50 {
                let name = allocate_index(temp.path()).unwrap();
                publish_current(temp.path(), &name).unwrap();
            }
            reader.join().unwrap();
        });
    }

    // Invoked in a separate test process by process_exit_releases_os_locks.
    #[test]
    fn process_lock_holder() {
        let Some(root) = std::env::var_os("OKF_ROOT_LOCK_TEST") else {
            return;
        };
        let root = Path::new(&root);
        let (_writer, _lease) = if std::env::var_os("OKF_ROOT_WRITER_TEST").is_some() {
            (Some(lock_writer(root).unwrap()), None)
        } else {
            (None, Some(open_leased(root).unwrap().2))
        };
        fs::write(root.join("ready"), b"ready").unwrap();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }

    #[test]
    fn process_exit_releases_os_locks() {
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};
        struct Holder(Child);
        impl Drop for Holder {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let writer = lock_writer(temp.path()).unwrap();
        let name = allocate_index(temp.path()).unwrap();
        publish_current(temp.path(), &name).unwrap();
        drop(writer);
        for is_writer in [true, false] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "persistent_root::tests::process_lock_holder",
                    "--nocapture",
                ])
                .env("OKF_ROOT_LOCK_TEST", temp.path())
                .env_remove("OKF_ROOT_WRITER_TEST")
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if is_writer {
                command.env("OKF_ROOT_WRITER_TEST", "1");
            }
            let mut holder = Holder(command.spawn().unwrap());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !temp.path().join("ready").exists() {
                assert!(
                    holder.0.try_wait().unwrap().is_none(),
                    "lock holder exited early"
                );
                assert!(Instant::now() < deadline, "lock holder did not start");
                std::thread::sleep(Duration::from_millis(10));
            }
            if is_writer {
                assert!(matches!(
                    lock_writer(temp.path()),
                    Err(PersistentError::WriterBusy)
                ));
                // A separate reader process need not wait for the live writer.
                assert_eq!(open_leased(temp.path()).unwrap().0, name);
            } else {
                let exclusive = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(index_path(temp.path(), &name).join(LEASE))
                    .unwrap();
                assert!(!FileExt::try_lock_exclusive(&exclusive).unwrap());
                assert!(lock_writer(temp.path()).is_ok());
            }
            drop(holder); // Abrupt termination, not a cooperative unlock.
            assert!(lock_writer(temp.path()).is_ok());
            let exclusive = OpenOptions::new()
                .read(true)
                .write(true)
                .open(index_path(temp.path(), &name).join(LEASE))
                .unwrap();
            assert!(FileExt::try_lock_exclusive(&exclusive).unwrap());
            fs::remove_file(temp.path().join("ready")).unwrap();
        }
    }

    #[test]
    fn malformed_current_and_incompatible_formats_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let _writer = lock_writer(temp.path()).unwrap();
        for name in [
            "",
            "index-",
            "../index-a",
            "/index-a",
            "index-a/b",
            "index-a\\b",
            "index-a\nindex-b",
            "index-a\n\n",
        ] {
            fs::write(temp.path().join("CURRENT"), name).unwrap();
            assert!(matches!(
                read_current(temp.path()),
                Err(PersistentError::Invalid(_))
            ));
        }
        let name = allocate_index(temp.path()).unwrap();
        publish_current(temp.path(), &name).unwrap();
        let path = index_path(temp.path(), &name);
        for field in [
            "format=1",
            "schema=1",
            "analyzer=1",
            "preparation=1",
            "tantivy=0.26.1",
        ] {
            fs::write(path.join("FORMAT"), FORMAT.replace(field, "unsupported")).unwrap();
            assert!(matches!(
                check_format(&path),
                Err(PersistentError::Invalid(_))
            ));
            assert!(matches!(
                open_leased(temp.path()),
                Err(PersistentError::Invalid(_))
            ));
        }
        assert!(publish_current(temp.path(), "../escape").is_err());
        assert_eq!(read_current(temp.path()).unwrap().unwrap(), name);
    }
}
