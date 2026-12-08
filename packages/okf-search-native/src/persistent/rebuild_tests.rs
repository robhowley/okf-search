use super::*;
use fs4::fs_std::FileExt;

fn rebuild_child(path: &Path, mode: &str, pause: &str) -> Process {
    Process(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "persistent::tests::rebuild::process_child",
                "--ignored",
                "--nocapture",
            ])
            .env("OKF_REBUILD_ROOT", path)
            .env("OKF_REBUILD_MODE", mode)
            .env("OKF_REBUILD_PAUSE", pause)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn initialized(path: &Path) {
    PersistentWriter::create(path, vec![input("a", "original")])
        .unwrap()
        .close()
        .unwrap();
}

#[test]
fn replacement_keeps_mmaps_and_invalid_input_keeps_old_writer_then_reclaims_on_retry() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
    let mut reader = PersistentReader::open(temp.path()).unwrap();
    let old = reader.view();
    let mut invalid = input("invalid", "bad");
    invalid.fingerprint.clear();
    assert!(matches!(
        writer.rebuild(vec![invalid]),
        Err(PersistentError::Invalid(_))
    ));
    assert_eq!(
        root::read_current(temp.path()).unwrap().as_deref(),
        Some(old.directory.as_str())
    );
    writer.apply_batch(vec![upsert("b", "accepted")]).unwrap();
    let outcome = writer.rebuild(vec![input("c", "replacement")]).unwrap();
    assert!(outcome.opstamp > 0);
    assert_eq!(
        outcome.opstamp,
        writer.view().index.load_metas().unwrap().opstamp
    );
    assert!(outcome.retirement_error.is_none());
    assert_ne!(writer.view().directory, old.directory);
    assert_eq!(ids(&old, "original"), ["a"]);
    assert_eq!(ids(&reader.view(), "original"), ["a"]);
    assert_eq!(ids(&writer.view(), "replacement"), ["c"]);
    let retained = writer.reclaim_retired().unwrap();
    assert_eq!((retained.removed, retained.retained), (0, 1));
    reader.refresh().unwrap();
    assert_eq!(ids(&reader.view(), "replacement"), ["c"]);
    drop(old);
    let removed = writer.reclaim_retired().unwrap();
    assert_eq!((removed.removed, removed.retained), (1, 0));
    let empty = writer.reclaim_retired().unwrap();
    assert_eq!((empty.removed, empty.retained), (0, 0));
    writer.apply_batch(vec![upsert("d", "later")]).unwrap();
    writer.rebuild(vec![]).unwrap();
    assert_eq!(writer.view().section_count(), 0);
    writer.close().unwrap();
}

#[cfg(unix)]
#[test]
fn retargeting_root_symlink_does_not_redirect_rebuild_or_reclaim() {
    use std::os::unix::fs::symlink;
    for mode in ["create", "open", "recover"] {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        let link = temp.path().join("live");
        fs::create_dir(&a).unwrap();
        symlink(&a, &link).unwrap();
        let mut writer = match mode {
            "create" => PersistentWriter::create(&link, vec![input("a", "original")]),
            "open" => {
                initialized(&a);
                PersistentWriter::open(&link)
            }
            "recover" => {
                initialized(&a);
                fs::write(a.join("CURRENT"), b"broken").unwrap();
                PersistentWriter::recover(&link, vec![input("a", "original")])
            }
            _ => unreachable!(),
        }
        .unwrap();
        let old = writer.view().directory.clone();
        let mut other = PersistentWriter::create(&b, vec![input("b", "independent")]).unwrap();
        let other_current = fs::read(b.join("CURRENT")).unwrap();
        let abandoned = root::allocate_index(&b).unwrap();
        let other_entries = fs::read_dir(&b).unwrap().count();
        fs::remove_file(&link).unwrap();
        symlink(&b, &link).unwrap();
        assert!(matches!(
            PersistentWriter::open(&a),
            Err(PersistentError::WriterBusy)
        ));
        writer.rebuild(vec![input("c", "replacement")]).unwrap();
        assert_eq!(
            root::read_current(&a).unwrap().unwrap(),
            writer.view().directory
        );
        assert_eq!(ids(&writer.view(), "replacement"), ["c"]);
        assert!(writer.reclaim_retired().unwrap().removed >= 1);
        assert!(!root::index_path(&a, &old).exists());
        assert_eq!(fs::read(b.join("CURRENT")).unwrap(), other_current);
        assert_eq!(fs::read_dir(&b).unwrap().count(), other_entries);
        assert!(root::index_path(&b, &abandoned).is_dir());
        other.apply_batch(vec![upsert("d", "independent")]).unwrap();
        writer.close().unwrap();
        other.close().unwrap();
    }
}

#[test]
fn directory_current_requires_filesystem_repair_without_allocating_a_candidate() {
    let temp = tempfile::tempdir().unwrap();
    let current = temp.path().join("CURRENT");
    fs::create_dir(&current).unwrap();
    fs::write(current.join("inspect-me"), b"preserve").unwrap();
    let lock = root::lock_writer(temp.path()).unwrap();
    // Writer exclusivity still precedes CURRENT inspection.
    assert!(matches!(
        PersistentWriter::open(temp.path()),
        Err(PersistentError::WriterBusy)
    ));
    assert!(matches!(
        PersistentWriter::recover(temp.path(), vec![]),
        Err(PersistentError::WriterBusy)
    ));
    drop(lock);
    for error in [
        PersistentReader::open(temp.path()).err().unwrap(),
        PersistentWriter::open(temp.path()).err().unwrap(),
        PersistentWriter::recover(temp.path(), vec![input("c", "replacement")])
            .err()
            .unwrap(),
    ] {
        assert!(matches!(error, PersistentError::Invalid(_)));
        let message = error.to_string();
        assert!(message.contains("CURRENT is a directory"), "{message}");
        assert!(message.contains("inspect"), "{message}");
        assert!(message.contains("move or remove"), "{message}");
    }
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    assert_eq!(fs::read(current.join("inspect-me")).unwrap(), b"preserve");
}

#[cfg(unix)]
#[test]
fn recovery_replaces_current_symlink_without_mutating_its_directory_target() {
    let temp = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    fs::write(target.path().join("inspect-me"), b"preserve").unwrap();
    std::os::unix::fs::symlink(target.path(), temp.path().join("CURRENT")).unwrap();
    let writer = PersistentWriter::recover(temp.path(), vec![input("c", "replacement")]).unwrap();
    assert_eq!(ids(&writer.view(), "replacement"), ["c"]);
    assert!(
        fs::symlink_metadata(temp.path().join("CURRENT"))
            .unwrap()
            .is_file()
    );
    assert_eq!(
        fs::read(target.path().join("inspect-me")).unwrap(),
        b"preserve"
    );
    writer.close().unwrap();
}

#[test]
fn missing_root_open_and_create_keep_their_existing_initialization_behavior() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("missing").join("root");
    assert!(matches!(
        PersistentReader::open(&path),
        Err(PersistentError::NotInitialized)
    ));
    assert!(!path.exists());
    assert!(matches!(
        PersistentWriter::open(&path),
        Err(PersistentError::NotInitialized)
    ));
    assert!(path.join("WRITER_LOCK").is_file());
    let writer = PersistentWriter::create(&path, vec![]).unwrap();
    writer.close().unwrap();
    let new_path = temp.path().join("new").join("root");
    PersistentWriter::create(&new_path, vec![])
        .unwrap()
        .close()
        .unwrap();
    assert!(new_path.join("CURRENT").is_file());
}

#[test]
fn candidate_format_failure_does_not_reclassify_live_corruption() {
    let temp = tempfile::tempdir().unwrap();
    initialized(temp.path());
    let current = root::read_current(temp.path()).unwrap();
    let _lock = root::lock_writer(temp.path()).unwrap();
    let candidate = root::allocate_index(temp.path()).unwrap();
    fs::write(
        root::index_path(temp.path(), &candidate).join("FORMAT"),
        b"broken",
    )
    .unwrap();
    assert!(matches!(
        root::publish_current(temp.path(), &candidate),
        Err(PersistentError::BuildFailed(_))
    ));
    assert!(matches!(
        root::check_format(&root::index_path(temp.path(), &candidate)),
        Err(PersistentError::RebuildRequired(_))
    ));
    assert_eq!(root::read_current(temp.path()).unwrap(), current);
}

#[test]
fn detected_corruption_requires_explicit_recovery_without_reading_broken_current() {
    let absent = tempfile::tempdir().unwrap();
    let missing = absent.path().join("missing");
    assert!(matches!(
        PersistentWriter::recover(&missing, vec![]),
        Err(PersistentError::NotInitialized)
    ));
    assert!(!missing.exists());
    assert!(matches!(
        PersistentWriter::recover(absent.path(), vec![]),
        Err(PersistentError::NotInitialized)
    ));
    assert!(fs::read_dir(absent.path()).unwrap().next().is_none());
    for broken in [
        "current",
        "format",
        "meta",
        "meta-directory",
        "missing-meta",
        "missing-target",
        "segment",
    ] {
        let temp = tempfile::tempdir().unwrap();
        initialized(temp.path());
        let name = root::read_current(temp.path()).unwrap().unwrap();
        let target = root::index_path(temp.path(), &name);
        match broken {
            "current" => fs::write(temp.path().join("CURRENT"), b"\xff../broken").unwrap(),
            "format" => fs::write(target.join("FORMAT"), b"unsupported").unwrap(),
            "meta" => fs::write(target.join("meta.json"), b"{broken").unwrap(),
            "meta-directory" => {
                fs::remove_file(target.join("meta.json")).unwrap();
                fs::create_dir(target.join("meta.json")).unwrap();
            }
            "missing-meta" => fs::remove_file(target.join("meta.json")).unwrap(),
            "missing-target" => fs::remove_dir_all(&target).unwrap(),
            "segment" => {
                let file = fs::read_dir(&target)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|path| {
                        path.extension()
                            .is_some_and(|extension| extension == "term")
                    })
                    .unwrap();
                fs::remove_file(file).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            matches!(
                PersistentReader::open(temp.path()),
                Err(PersistentError::RebuildRequired(_))
            ),
            "reader {broken}"
        );
        assert!(
            matches!(
                PersistentWriter::open(temp.path()),
                Err(PersistentError::RebuildRequired(_))
            ),
            "writer {broken}"
        );
        let mut recovered =
            PersistentWriter::recover(temp.path(), vec![input("c", "replacement")]).unwrap();
        assert_ne!(recovered.view().directory, name);
        assert_eq!(ids(&recovered.view(), "replacement"), ["c"]);
        recovered.apply_batch(vec![upsert("d", "later")]).unwrap();
        recovered.close().unwrap();
    }
}

#[cfg(unix)]
#[test]
fn permissions_are_not_reported_as_corruption_and_nonremovable_targets_are_retryable() {
    use std::os::unix::fs::PermissionsExt;
    // Permission probes cannot prove denial when the test user is privileged.
    // SAFETY: geteuid has no preconditions and does not modify process state.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    initialized(temp.path());
    let name = root::read_current(temp.path()).unwrap().unwrap();
    let meta = root::index_path(temp.path(), &name).join("meta.json");
    let permissions = fs::metadata(&meta).unwrap().permissions();
    fs::set_permissions(&meta, fs::Permissions::from_mode(0o0)).unwrap();
    let error = PersistentReader::open(temp.path()).err().unwrap();
    assert!(
        !matches!(error, PersistentError::RebuildRequired(_)),
        "{error}"
    );
    fs::set_permissions(meta, permissions).unwrap();
    let mut writer = PersistentWriter::open(temp.path()).unwrap();
    let abandoned = root::allocate_index(temp.path()).unwrap();
    let target = root::index_path(temp.path(), &abandoned);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o500)).unwrap();
    let outcome = writer.reclaim_retired().unwrap();
    assert_eq!((outcome.removed, outcome.retained), (0, 1));
    let quarantine = temp.path().join(format!("retired-{abandoned}"));
    assert!(quarantine.join("LEASE").is_file());
    fs::set_permissions(quarantine, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(writer.reclaim_retired().unwrap().removed, 1);
}

#[test]
fn interrupted_builds_and_real_current_replace_restart_on_the_correct_complete_target() {
    for point in ["allocated", "build", "switch-before", "switch-after"] {
        let temp = tempfile::tempdir().unwrap();
        initialized(temp.path());
        let old = root::read_current(temp.path()).unwrap().unwrap();
        let mut child = rebuild_child(temp.path(), "rebuild", point);
        wait_for(&temp.path().join("rebuild-ready"));
        assert!(matches!(
            PersistentWriter::open(temp.path()),
            Err(PersistentError::WriterBusy)
        ));
        let switched = point == "switch-after";
        assert_eq!(
            root::read_current(temp.path()).unwrap().as_deref() != Some(old.as_str()),
            switched
        );
        assert_eq!(
            ids(
                &PersistentReader::open(temp.path()).unwrap().view(),
                if switched { "replacement" } else { "original" }
            ),
            if switched { ["c"] } else { ["a"] }
        );
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        let mut writer = PersistentWriter::open(temp.path()).unwrap();
        assert_eq!(writer.view().section_count(), 1);
        let cleanup = writer.reclaim_retired().unwrap();
        assert_eq!((cleanup.removed, cleanup.retained), (1, 0), "{point}");
        writer.apply_batch(vec![upsert("d", "restart")]).unwrap();
        assert!(writer.view().lookup("d").unwrap().is_some());
    }
}

#[test]
fn failed_candidate_validation_preserves_old_publication_and_writer() {
    for file in ["meta.json", "FORMAT"] {
        let temp = tempfile::tempdir().unwrap();
        initialized(temp.path());
        let old = root::read_current(temp.path()).unwrap().unwrap();
        let mut child = rebuild_child(temp.path(), "invalid-build", "build");
        wait_for(&temp.path().join("rebuild-ready"));
        let candidate = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir() && path.file_name().unwrap() != old.as_str())
            .unwrap();
        fs::write(candidate.join(file), b"not json").unwrap();
        signal(temp.path(), "rebuild-release");
        assert!(child.0.wait().unwrap().success());
        assert_eq!(
            root::read_current(temp.path()).unwrap().as_deref(),
            Some(old.as_str())
        );
        assert!(
            PersistentReader::open(temp.path())
                .unwrap()
                .view()
                .lookup("d")
                .unwrap()
                .is_some()
        );
        let mut writer = PersistentWriter::open(temp.path()).unwrap();
        assert_eq!(writer.reclaim_retired().unwrap().removed, 1);
    }
}

#[test]
fn real_current_rename_failure_preserves_the_old_writer() {
    let temp = tempfile::tempdir().unwrap();
    initialized(temp.path());
    let old = root::read_current(temp.path()).unwrap().unwrap();
    let mut child = rebuild_child(temp.path(), "switch-failure", "switch-before");
    wait_for(&temp.path().join("rebuild-ready"));
    // Unlink the actual NamedTempFile before persist, forcing rename ENOENT,
    // without damaging CURRENT or changing the old target.
    let temporary = fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".tmp")
        })
        .unwrap();
    fs::remove_file(temporary).unwrap();
    signal(temp.path(), "rebuild-release");
    assert!(child.0.wait().unwrap().success());
    assert_eq!(
        root::read_current(temp.path()).unwrap().as_deref(),
        Some(old.as_str())
    );
    assert!(
        PersistentReader::open(temp.path())
            .unwrap()
            .view()
            .lookup("d")
            .unwrap()
            .is_some()
    );
}

#[test]
fn reader_open_rechecks_current_if_retired_target_is_reclaimed_before_lease_lock() {
    for point in ["reader-before-lease", "reader-after-lease-open"] {
        let temp = tempfile::tempdir().unwrap();
        let mut writer =
            PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
        let mut child = rebuild_child(temp.path(), "reader", point);
        wait_for(&temp.path().join("rebuild-ready"));
        writer.rebuild(vec![input("c", "replacement")]).unwrap();
        let reclaimed = writer.reclaim_retired().unwrap();
        assert_eq!(reclaimed.removed + reclaimed.retained, 1);
        #[cfg(unix)]
        assert_eq!(reclaimed.removed, 1);
        signal(temp.path(), "rebuild-release");
        assert!(child.0.wait().unwrap().success(), "{point}");
        if reclaimed.retained != 0 {
            assert_eq!(writer.reclaim_retired().unwrap().removed, 1);
        }
    }
}

#[test]
fn interrupted_quarantine_and_partial_deletion_retry_without_replacing_the_lease() {
    for point in [
        "reclaim-quarantined",
        "reclaim-partial",
        "reclaim-unlinked-lease",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut writer =
            PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
        let old = writer.view().directory.clone();
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(root::index_path(temp.path(), &old).join("LEASE"))
                .unwrap()
                .ino()
        };
        writer.rebuild(vec![input("c", "replacement")]).unwrap();
        writer.close().unwrap();
        let mut child = rebuild_child(temp.path(), "reclaim", point);
        wait_for(&temp.path().join("rebuild-ready"));
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        let quarantine = temp.path().join(format!("retired-{old}"));
        assert!(quarantine.is_dir());
        assert!(!root::index_path(temp.path(), &old).exists());
        if point != "reclaim-unlinked-lease" {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(fs::metadata(quarantine.join("LEASE")).unwrap().ino(), inode);
            }
        } else {
            assert!(!quarantine.join("LEASE").exists());
        }
        let mut writer = PersistentWriter::open(temp.path()).unwrap();
        let retry = writer.reclaim_retired().unwrap();
        assert_eq!((retry.removed, retry.retained), (1, 0), "{point}");
        assert_eq!(ids(&writer.view(), "replacement"), ["c"]);
    }
}

#[test]
fn reclaim_skips_unrelated_names_and_retries_busy_and_partial_directories() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![]).unwrap();
    for name in ["notes", "index-user-files", "retired-index-user-files"] {
        fs::create_dir(temp.path().join(name)).unwrap();
        fs::write(temp.path().join(name).join("keep"), b"keep").unwrap();
    }
    let abandoned = root::allocate_index(temp.path()).unwrap();
    let target = root::index_path(temp.path(), &abandoned);
    let lease = root::open_regular(&target.join("LEASE")).unwrap();
    FileExt::lock_shared(&lease).unwrap();
    let result = writer.reclaim_retired().unwrap();
    assert_eq!((result.removed, result.retained), (0, 1));
    drop(lease);
    // Unexpected nested entries are never recursively removed. Any partial
    // removal retains the original lease for an explicit retry.
    fs::create_dir(target.join("unexpected")).unwrap();
    let result = writer.reclaim_retired().unwrap();
    assert_eq!((result.removed, result.retained), (0, 1));
    let quarantine = temp.path().join(format!("retired-{abandoned}"));
    assert!(quarantine.join("LEASE").is_file());
    fs::remove_dir(quarantine.join("unexpected")).unwrap();
    assert_eq!(writer.reclaim_retired().unwrap().removed, 1);
    // Missing leases on nonempty generations are not repaired or guessed safe.
    let missing = root::allocate_index(temp.path()).unwrap();
    let missing = root::index_path(temp.path(), &missing);
    fs::remove_file(missing.join("LEASE")).unwrap();
    let retained = writer.reclaim_retired().unwrap();
    assert_eq!((retained.removed, retained.retained), (0, 1));
    assert!(!missing.join("LEASE").exists());
    fs::remove_file(missing.join("FORMAT")).unwrap();
    assert_eq!(writer.reclaim_retired().unwrap().removed, 1);
    for name in ["notes", "index-user-files", "retired-index-user-files"] {
        assert_eq!(
            fs::read(temp.path().join(name).join("keep")).unwrap(),
            b"keep"
        );
    }
}

#[cfg(unix)]
#[test]
fn reclaim_never_follows_directory_or_lease_symlinks() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    fs::write(elsewhere.path().join("keep"), b"keep").unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![]).unwrap();
    let link_name = format!("index-{}", "a".repeat(32));
    symlink(elsewhere.path(), temp.path().join(link_name)).unwrap();
    let abandoned = root::allocate_index(temp.path()).unwrap();
    let target = root::index_path(temp.path(), &abandoned);
    fs::remove_file(target.join("LEASE")).unwrap();
    symlink(elsewhere.path().join("keep"), target.join("LEASE")).unwrap();
    let result = writer.reclaim_retired().unwrap();
    assert_eq!((result.removed, result.retained), (0, 1));
    assert_eq!(fs::read(elsewhere.path().join("keep")).unwrap(), b"keep");
}

#[test]
fn old_merge_drains_after_switch_without_unlocking_root_or_writing_the_new_target() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
    writer
        .writer
        .as_mut()
        .unwrap()
        .set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    writer.apply_batch(vec![upsert("b", "original")]).unwrap();
    let old = writer.view();
    let segments = writer
        .writer
        .as_ref()
        .unwrap()
        .index()
        .searchable_segment_ids()
        .unwrap();
    *writer.gate.lock().unwrap() = Some(PublicationGate {
        path: temp.path().to_owned(),
        after: false,
    });
    let merge = writer.writer.as_mut().unwrap().merge(&segments);
    wait_for(&temp.path().join("crash-ready"));
    let handle = std::thread::spawn(move || {
        let result = writer.rebuild(vec![input("c", "replacement")]).unwrap();
        assert!(result.retirement_error.is_none());
        writer
    });
    let started = Instant::now();
    while root::read_current(temp.path()).unwrap().as_deref() == Some(&old.directory) {
        assert!(started.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!handle.is_finished());
    assert!(matches!(
        PersistentWriter::open(temp.path()),
        Err(PersistentError::WriterBusy)
    ));
    assert!(matches!(
        PersistentWriter::recover(temp.path(), vec![]),
        Err(PersistentError::WriterBusy)
    ));
    let exclusive =
        root::open_regular(&root::index_path(temp.path(), &old.directory).join("LEASE")).unwrap();
    assert!(!FileExt::try_lock_exclusive(&exclusive).unwrap());
    assert_eq!(
        ids(
            &PersistentReader::open(temp.path()).unwrap().view(),
            "replacement"
        ),
        ["c"]
    );
    assert_eq!(ids(&old, "original").len(), 2);
    signal(temp.path(), "publication-release");
    merge.wait().unwrap();
    let mut writer = handle.join().unwrap();
    assert_eq!(ids(&writer.view(), "replacement"), ["c"]);
    assert!(writer.view().lookup("a").unwrap().is_none());
    writer.apply_batch(vec![upsert("d", "later")]).unwrap();
    drop(old);
    drop(exclusive);
    assert_eq!(writer.reclaim_retired().unwrap().removed, 1);
    writer.close().unwrap();
}

#[test]
fn confirmed_switch_is_success_even_when_retiring_the_old_writer_fails() {
    use std::sync::atomic::Ordering;
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
    writer.fail_write.store(true, Ordering::SeqCst);
    writer.stage(&[upsert("uncommitted", "discard")]).unwrap();
    let result = writer.rebuild(vec![input("c", "replacement")]).unwrap();
    assert!(result.retirement_error.is_some());
    assert!(result.opstamp > 0);
    assert_eq!(ids(&writer.view(), "replacement"), ["c"]);
    writer.apply_batch(vec![upsert("d", "later")]).unwrap();
    writer.close().unwrap();
    assert!(
        PersistentReader::open(temp.path())
            .unwrap()
            .view()
            .lookup("d")
            .unwrap()
            .is_some()
    );
}

#[test]
#[ignore = "subprocess entry point"]
fn process_child() {
    let Some(path) = std::env::var_os("OKF_REBUILD_ROOT") else {
        return;
    };
    let path = PathBuf::from(path);
    match std::env::var("OKF_REBUILD_MODE").unwrap().as_str() {
        "rebuild" => {
            let mut writer = PersistentWriter::open(&path).unwrap();
            writer.rebuild(vec![input("c", "replacement")]).unwrap();
        }
        "invalid-build" => {
            let mut writer = PersistentWriter::open(&path).unwrap();
            assert!(matches!(
                writer.rebuild(vec![input("c", "replacement")]),
                Err(PersistentError::BuildFailed(cause)) if !cause.is_empty()
            ));
            writer.apply_batch(vec![upsert("d", "preserved")]).unwrap();
            writer.close().unwrap();
        }
        "switch-failure" => {
            let mut writer = PersistentWriter::open(&path).unwrap();
            assert!(matches!(
                writer.rebuild(vec![input("c", "replacement")]),
                Err(PersistentError::Io(_))
            ));
            writer.apply_batch(vec![upsert("d", "preserved")]).unwrap();
            writer.close().unwrap();
        }
        "reader" => {
            let reader = PersistentReader::open(&path).unwrap();
            assert_eq!(ids(&reader.view(), "replacement"), ["c"]);
        }
        "reclaim" => {
            let mut writer = PersistentWriter::open(&path).unwrap();
            writer.reclaim_retired().unwrap();
        }
        _ => unreachable!(),
    }
}
