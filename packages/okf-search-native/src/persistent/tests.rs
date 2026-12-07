use super::*;

#[path = "rebuild_tests.rs"]
mod rebuild;
use std::fs;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn input(id: &str, text: &str) -> WriteDocument {
    WriteDocument {
        fingerprint: format!("fixture-v1:{text}"),
        document: PreparedDocument {
            document_id: id.into(),
            path: format!("{id}.md"),
            document_type: "Note".into(),
            conformance: "strict".into(),
            diagnostics: vec![],
            title: format!("Title {id}"),
            tags: vec!["persistent".into()],
            status: Some("stable".into()),
            stale_after_epoch: None,
            staleness_classified: true,
            trust_tier: Some("human-reviewed".into()),
            resource: id.into(),
            description: "description".into(),
            source_text: String::new(),
            sections: vec![PreparedSection {
                section_id: format!("{id}#root"),
                heading_path: "Overview".into(),
                text: text.into(),
                start_line: 1.0,
                end_line: 3.0,
            }],
        },
    }
}

fn upsert(id: &str, text: &str) -> BatchOperation {
    BatchOperation::Upsert(Box::new(input(id, text)))
}

fn ids(view: &PersistentView, query: &str) -> Vec<String> {
    view.search(query, None)
        .unwrap()
        .into_iter()
        .map(|hit| hit.document_id)
        .collect()
}

fn fingerprint(view: &PersistentView, id: &str) -> Option<String> {
    view.lookup(id).unwrap().map(|entry| entry.fingerprint)
}

#[test]
fn complete_mixed_commit_is_visible_only_after_refresh_and_old_views_stay_pinned() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path();
    let mut first = input("a", "old searchable");
    first.document.sections.push(PreparedSection {
        section_id: "a#second".into(),
        heading_path: "Second".into(),
        text: "old second".into(),
        start_line: 4.0,
        end_line: 6.0,
    });
    let mut writer =
        PersistentWriter::create(path, vec![first, input("b", "old searchable")]).unwrap();
    let mut reader = PersistentReader::open(path).unwrap();
    let old = reader.view();
    assert_eq!(old.section_count(), 3); // Marker is attached to a real row.
    assert_eq!(old.logical_stats().unwrap().documents.total, 2.0);
    writer
        .apply_batch(vec![
            upsert("a", "new searchable"),
            BatchOperation::Remove("b".into()),
            upsert("c", "new searchable"),
        ])
        .unwrap();
    assert_eq!(reader.view().section_count(), 3);
    assert_eq!(ids(&old, "old").len(), 2);
    reader.refresh().unwrap();
    let current = reader.view();
    assert_eq!(current.section_count(), 2);
    assert!(ids(&current, "old").is_empty());
    assert_eq!(ids(&current, "new").len(), 2);
    assert_eq!(
        fingerprint(&current, "a").as_deref(),
        Some("fixture-v1:new searchable")
    );
    assert!(current.lookup("b").unwrap().is_none());
    assert_eq!(current.logical_stats().unwrap().statuses.stable, 2.0);
    assert_eq!(
        fingerprint(&old, "a").as_deref(),
        Some("fixture-v1:old searchable")
    );
    writer.close().unwrap();
    drop(reader);
    // Closing both handles cannot invalidate an in-flight/pinned operation.
    assert_eq!(ids(&old, "old").len(), 2);
    assert_eq!(ids(&current, "new").len(), 2);
    assert_eq!(
        PersistentReader::open(path).unwrap().view().section_count(),
        2
    );
}

#[test]
fn lease_stays_locked_until_the_last_pinned_view_is_dropped() {
    let temp = tempfile::tempdir().unwrap();
    PersistentWriter::create(temp.path(), vec![input("a", "original")])
        .unwrap()
        .close()
        .unwrap();
    let reader = PersistentReader::open(temp.path()).unwrap();
    let pinned = reader.view();
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root::index_path(temp.path(), &pinned.directory).join("LEASE"))
        .unwrap();
    assert!(!fs4::fs_std::FileExt::try_lock_exclusive(&lease).unwrap());
    drop(reader);
    assert!(!fs4::fs_std::FileExt::try_lock_exclusive(&lease).unwrap());
    assert_eq!(ids(&pinned, "original"), ["a"]);
    drop(pinned);
    assert!(fs4::fs_std::FileExt::try_lock_exclusive(&lease).unwrap());
}

#[test]
fn rejects_committed_and_batch_local_conflicts_before_staging() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
    let mut changed_path = input("a", "changed");
    changed_path.document.path = "elsewhere.md".into();
    let mut stolen_path = input("b", "changed");
    stolen_path.document.path = "a.md".into();
    let mut stolen_section = input("b", "changed");
    stolen_section.document.sections[0].section_id = "a#root".into();
    let mut batch_path = input("c", "changed");
    batch_path.document.path = "b.md".into();
    let mut batch_section = input("c", "changed");
    batch_section.document.sections[0].section_id = "b#root".into();
    let mut invalid = input("b", "changed");
    invalid.document.sections.clear();
    let cases = vec![
        vec![BatchOperation::Upsert(Box::new(changed_path))],
        vec![BatchOperation::Upsert(Box::new(stolen_path.clone()))],
        vec![BatchOperation::Upsert(Box::new(stolen_section))],
        vec![
            upsert("b", "changed"),
            BatchOperation::Upsert(Box::new(batch_path)),
        ],
        vec![
            upsert("b", "changed"),
            BatchOperation::Upsert(Box::new(batch_section)),
        ],
        vec![upsert("a", "changed"), BatchOperation::Remove("a".into())],
        vec![
            BatchOperation::Remove("a".into()),
            BatchOperation::Upsert(Box::new(stolen_path)),
        ],
        vec![
            upsert("c", "changed"),
            BatchOperation::Upsert(Box::new(invalid)),
        ],
    ];
    for operations in cases {
        assert!(matches!(
            writer.apply_batch(operations),
            Err(PersistentError::Invalid(_))
        ));
        assert_eq!(
            fingerprint(&writer.view(), "a").as_deref(),
            Some("fixture-v1:original")
        );
        assert_eq!(writer.view().section_count(), 1);
    }
    writer
        .apply_batch(vec![BatchOperation::Remove("a".into())])
        .unwrap();
    // Deleted postings no longer own a path or section ID.
    let mut successor = input("b", "successor");
    successor.document.path = "a.md".into();
    successor.document.sections[0].section_id = "a#root".into();
    writer
        .apply_batch(vec![BatchOperation::Upsert(Box::new(successor))])
        .unwrap();
    assert_eq!(writer.view().lookup("b").unwrap().unwrap().path, "a.md");
}

#[test]
fn ownership_terms_that_tantivy_would_silently_drop_are_rejected_before_staging() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
    let oversized = "é".repeat(MAX_TOKEN_LEN / 2 + 1);
    for field in ["documentId", "path", "sectionId"] {
        let mut invalid = input("b", "rejected");
        match field {
            "documentId" => invalid.document.document_id = oversized.clone(),
            "path" => invalid.document.path = oversized.clone(),
            _ => invalid.document.sections[0].section_id = oversized.clone(),
        }
        assert!(matches!(
            writer.apply_batch(vec![BatchOperation::Upsert(Box::new(invalid))]),
            Err(PersistentError::Invalid(_))
        ));
        assert_eq!(writer.view().section_count(), 1);
    }
    assert!(matches!(
        writer.apply_batch(vec![BatchOperation::Remove(oversized)]),
        Err(PersistentError::Invalid(_))
    ));
    let mut boundary = input("b", "accepted");
    boundary.document.path = "p".repeat(MAX_TOKEN_LEN);
    writer
        .apply_batch(vec![BatchOperation::Upsert(Box::new(boundary))])
        .unwrap();
    let mut conflict = input("c", "rejected");
    conflict.document.path = "p".repeat(MAX_TOKEN_LEN);
    assert!(matches!(
        writer.apply_batch(vec![BatchOperation::Upsert(Box::new(conflict))]),
        Err(PersistentError::Invalid(_))
    ));
    assert_eq!(writer.view().section_count(), 2);
}

#[test]
fn ownership_queries_are_exact_and_fingerprint_is_separate_from_prepared_projection() {
    let temp = tempfile::tempdir().unwrap();
    let mut first = input("Case", "same projection");
    first.fingerprint = "sha256-v1:source-one".into();
    let mut writer = PersistentWriter::create(temp.path(), vec![first]).unwrap();
    writer.apply_batch(vec![upsert("case", "other")]).unwrap();
    let mut replacement = input("Case", "same projection");
    replacement.fingerprint = "sha256-v1:source-two".into();
    writer
        .apply_batch(vec![BatchOperation::Upsert(Box::new(replacement))])
        .unwrap();
    assert_eq!(
        fingerprint(&writer.view(), "Case").as_deref(),
        Some("sha256-v1:source-two")
    );
    assert_eq!(writer.view().section_count(), 2);
    assert!(writer.view().lookup("CASE").unwrap().is_none());
}

#[test]
fn staging_failure_invalidates_without_publishing_and_reopen_can_accept_a_later_batch() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
    writer.fault = Some(Fault::StageAfter(1));
    assert!(matches!(
        writer.apply_batch(vec![upsert("a", "rejected"), upsert("b", "rejected")]),
        Err(PersistentError::Unusable(_))
    ));
    assert!(matches!(
        writer.apply_batch(vec![upsert("c", "accepted")]),
        Err(PersistentError::Unusable(_))
    ));
    writer.close().unwrap();
    let mut writer = PersistentWriter::open(temp.path()).unwrap();
    writer.apply_batch(vec![upsert("c", "accepted")]).unwrap();
    writer.close().unwrap();
    let reader = PersistentReader::open(temp.path()).unwrap();
    assert_eq!(
        fingerprint(&reader.view(), "a").as_deref(),
        Some("fixture-v1:original")
    );
    assert!(reader.view().lookup("b").unwrap().is_none());
    assert!(reader.view().lookup("c").unwrap().is_some());
    // Even deliberately staged internal work is discarded rather than committed.
    let mut writer = PersistentWriter::open(temp.path()).unwrap();
    writer.stage(&[upsert("a", "uncommitted")]).unwrap();
    writer.close().unwrap();
    assert_eq!(
        fingerprint(&PersistentReader::open(temp.path()).unwrap().view(), "a").as_deref(),
        Some("fixture-v1:original")
    );
}

#[test]
fn commit_errors_are_uncertain_and_require_reopen_whether_publication_happened_or_not() {
    for (fault, expected) in [
        (Fault::CommitBefore, "original"),
        (Fault::CommitAfter, "replacement"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut writer =
            PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
        writer.fault = Some(fault);
        assert!(matches!(
            writer.apply_batch(vec![upsert("a", "replacement")]),
            Err(PersistentError::Uncertain(_))
        ));
        assert!(matches!(
            writer.apply_batch(vec![upsert("b", "forbidden")]),
            Err(PersistentError::Unusable(_))
        ));
        writer.close().unwrap();
        let reopened = PersistentWriter::open(temp.path()).unwrap();
        assert_eq!(
            fingerprint(&reopened.view(), "a"),
            Some(format!("fixture-v1:{expected}"))
        );
        assert!(reopened.view().lookup("b").unwrap().is_none());
    }
}

#[test]
fn confirmed_commit_survives_refresh_fault_and_failed_reader_refresh_keeps_old_view() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
    let mut reader = PersistentReader::open(temp.path()).unwrap();
    writer.fault = Some(Fault::Refresh);
    let outcome = writer
        .apply_batch(vec![upsert("a", "replacement")])
        .unwrap();
    assert!(outcome.opstamp > 0);
    assert!(outcome.refresh_error.is_some());
    assert!(matches!(
        writer.apply_batch(vec![upsert("b", "forbidden")]),
        Err(PersistentError::Unusable(_))
    ));
    let current = fs::read(temp.path().join("CURRENT")).unwrap();
    fs::write(temp.path().join("CURRENT"), "invalid target").unwrap();
    assert!(reader.refresh().is_err());
    assert_eq!(
        fingerprint(&reader.view(), "a").as_deref(),
        Some("fixture-v1:original")
    );
    fs::write(temp.path().join("CURRENT"), current).unwrap();
    reader.refresh().unwrap();
    assert_eq!(
        fingerprint(&reader.view(), "a").as_deref(),
        Some("fixture-v1:replacement")
    );
}

#[test]
fn streaming_inventory_and_logical_stats_follow_the_same_view() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(
        temp.path(),
        vec![input("a", "one"), input("b", "two"), input("c", "three")],
    )
    .unwrap();
    let old = writer.view();
    let collect = |view: &PersistentView| {
        let mut seen = Vec::new();
        view.visit_inventory(|entry| {
            seen.push(entry.document_id);
            Ok(())
        })
        .unwrap();
        seen.sort();
        seen
    };
    assert_eq!(collect(&old), ["a", "b", "c"]);
    writer
        .apply_batch(vec![BatchOperation::Remove("b".into())])
        .unwrap();
    assert_eq!(collect(&writer.view()), ["a", "c"]);
    assert_eq!(collect(&old), ["a", "b", "c"]);
    assert_eq!(old.logical_stats().unwrap().documents.total, 3.0);
    assert_eq!(writer.view().logical_stats().unwrap().documents.total, 2.0);
}

#[test]
fn search_matches_ram_without_synthetic_rows_or_heap_forward_table() {
    let temp = tempfile::tempdir().unwrap();
    let documents = vec![
        input("a", "search searchable phrase"),
        input("b", "searchable other phrase"),
    ];
    let ram = Engine::new(
        documents
            .iter()
            .map(|input| input.document.clone())
            .collect(),
    )
    .unwrap();
    let writer = PersistentWriter::create(temp.path(), documents).unwrap();
    for query in ["search", "searchable", "phrase", "Title", "missing"] {
        let expected = ram.search(query, None).unwrap();
        let actual = writer.view().search(query, None).unwrap();
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected.iter()) {
            assert_eq!(actual.document_id, expected.document_id);
            assert_eq!(actual.score.to_bits(), expected.score.to_bits());
            assert_eq!(actual.matched_fields, expected.matched_fields);
            assert_eq!(actual.snippet, expected.snippet);
        }
    }
}

#[test]
fn missing_initialization_invalid_input_and_schema_are_rejected_without_republishing() {
    let temp = tempfile::tempdir().unwrap();
    assert!(matches!(
        PersistentReader::open(temp.path()),
        Err(PersistentError::NotInitialized)
    ));
    let mut invalid = input("a", "invalid");
    invalid.fingerprint = "unversioned".into();
    assert!(PersistentWriter::create(temp.path(), vec![invalid]).is_err());
    assert!(root::read_current(temp.path()).unwrap().is_none());
    let writer = PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
    assert!(matches!(
        PersistentWriter::open(temp.path()),
        Err(PersistentError::WriterBusy)
    ));
    writer.close().unwrap();
    assert!(PersistentWriter::create(temp.path(), vec![]).is_err());
    let name = root::read_current(temp.path()).unwrap().unwrap();
    let directory = root::index_path(temp.path(), &name);
    fs::write(directory.join("FORMAT"), "incompatible").unwrap();
    assert!(PersistentReader::open(temp.path()).is_err());

    // A valid FORMAT is insufficient if Tantivy carries the archive schema.
    let wrong = tempfile::tempdir().unwrap();
    let _lock = root::lock_writer(wrong.path()).unwrap();
    let name = root::allocate_index(wrong.path()).unwrap();
    let index = Index::create_in_dir(root::index_path(wrong.path(), &name), schema().0).unwrap();
    let mut writer: IndexWriter = index.writer(WRITER_HEAP_BYTES).unwrap();
    writer.commit().unwrap();
    root::publish_current(wrong.path(), &name).unwrap();
    assert!(matches!(
        PersistentReader::open(wrong.path()),
        Err(PersistentError::RebuildRequired(_))
    ));
}

// Real subprocesses exercise OS lock release and mmap views. These tests prove
// process-crash recovery on local filesystems, not power-loss durability.
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn child(path: &Path, mode: &str) -> Process {
    Process(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "persistent::tests::process_child",
                "--ignored",
                "--nocapture",
            ])
            .env("OKF_PERSISTENT_CHILD_ROOT", path)
            .env("OKF_PERSISTENT_CHILD_MODE", mode)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}
fn wait_for(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timeout waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
fn signal(path: &Path, name: &str) {
    fs::write(path.join(name), b"ready").unwrap();
}

/// Pauses on one side of the real MmapDirectory meta.json atomic replacement.
#[derive(Debug)]
pub(super) struct PublicationGate {
    path: PathBuf,
    after: bool,
}

impl PublicationGate {
    pub(super) fn pause(&self, after: bool) {
        if self.after == after {
            signal(&self.path, "crash-ready");
            wait_for(&self.path.join("publication-release"));
        }
    }
}

#[test]
fn independent_reader_opens_with_live_and_absent_writer_and_refreshes_atomically() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(
        temp.path(),
        vec![input("a", "original"), input("b", "original")],
    )
    .unwrap();
    let mut process = child(temp.path(), "reader");
    wait_for(&temp.path().join("reader-ready"));
    writer
        .apply_batch(vec![
            upsert("a", "replacement"),
            BatchOperation::Remove("b".into()),
            upsert("c", "replacement"),
        ])
        .unwrap();
    signal(temp.path(), "refresh");
    assert!(process.0.wait().unwrap().success());
    writer.close().unwrap();
    let mut process = child(temp.path(), "reader-no-writer");
    assert!(process.0.wait().unwrap().success());
    let mut process = child(temp.path(), "writer-live");
    wait_for(&temp.path().join("writer-ready"));
    assert!(matches!(
        PersistentWriter::open(temp.path()),
        Err(PersistentError::WriterBusy)
    ));
    assert_eq!(
        PersistentReader::open(temp.path())
            .unwrap()
            .view()
            .section_count(),
        2
    );
    process.0.kill().unwrap();
    process.0.wait().unwrap();
    PersistentWriter::open(temp.path())
        .unwrap()
        .close()
        .unwrap();
}

#[test]
fn interrupted_staging_prepared_commit_and_commit_reacquire_writer_without_partial_batches() {
    for mode in [
        "staging",
        "prepared",
        "publication-before",
        "publication-after",
        "committed",
    ] {
        let temp = tempfile::tempdir().unwrap();
        PersistentWriter::create(
            temp.path(),
            vec![input("a", "original"), input("b", "original")],
        )
        .unwrap()
        .close()
        .unwrap();
        let mut process = child(temp.path(), mode);
        wait_for(&temp.path().join("crash-ready"));
        process.0.kill().unwrap();
        process.0.wait().unwrap();
        let mut writer = PersistentWriter::open(temp.path()).unwrap();
        let view = writer.view();
        let original = fingerprint(&view, "a").as_deref() == Some("fixture-v1:original");
        if original {
            assert!(view.lookup("b").unwrap().is_some());
            assert!(view.lookup("c").unwrap().is_none());
        } else {
            assert_eq!(
                fingerprint(&view, "a").as_deref(),
                Some("fixture-v1:replacement")
            );
            assert!(view.lookup("b").unwrap().is_none());
            assert!(view.lookup("c").unwrap().is_some());
        }
        assert_eq!(view.section_count(), 2);
        assert_eq!(view.logical_stats().unwrap().documents.total, 2.0);
        assert_eq!(
            ids(&view, if original { "original" } else { "replacement" }),
            if original {
                vec!["a".to_owned(), "b".to_owned()]
            } else {
                vec!["a".to_owned(), "c".to_owned()]
            }
        );
        if matches!(mode, "staging" | "prepared" | "publication-before") {
            assert!(original);
        }
        if matches!(mode, "committed" | "publication-after") {
            assert!(!original);
        }
        writer.apply_batch(vec![upsert("d", "recovery")]).unwrap();
        assert!(writer.view().lookup("d").unwrap().is_some());
    }
}

#[test]
fn relative_roots_stay_on_the_original_corpus_after_cwd_changes() {
    for mode in ["relative-create", "relative-open"] {
        let temp = tempfile::tempdir().unwrap();
        let mut process = child(temp.path(), mode);
        wait_for(&temp.path().join("finished"));
        assert!(process.0.wait().unwrap().success());
    }
}

#[cfg(unix)]
#[test]
fn nonregular_live_metadata_is_rejected_without_blocking() {
    use std::os::unix::ffi::OsStrExt;
    for name in ["CURRENT", "FORMAT", "LEASE"] {
        for fifo in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            PersistentWriter::create(temp.path(), vec![])
                .unwrap()
                .close()
                .unwrap();
            let target = if name == "CURRENT" {
                temp.path().join(name)
            } else {
                let directory = root::read_current(temp.path()).unwrap().unwrap();
                root::index_path(temp.path(), &directory).join(name)
            };
            fs::remove_file(&target).unwrap();
            if fifo {
                let target = std::ffi::CString::new(target.as_os_str().as_bytes()).unwrap();
                // SAFETY: target is a valid, NUL-terminated pathname.
                assert_eq!(unsafe { libc::mkfifo(target.as_ptr(), 0o600) }, 0);
            } else {
                fs::create_dir(&target).unwrap();
            }
            let mut process = child(temp.path(), "metadata-reject");
            wait_for(&temp.path().join("finished"));
            assert!(process.0.wait().unwrap().success());
        }
    }
}

#[test]
fn original_merge_publication_retains_writer_ownership_through_disposal() {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    for mode in ["close", "stage", "uncertain", "drop", "join-error"] {
        let temp = tempfile::tempdir().unwrap();
        let mut writer =
            PersistentWriter::create(temp.path(), vec![input("a", "original")]).unwrap();
        writer
            .writer
            .as_mut()
            .unwrap()
            .set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        writer.apply_batch(vec![upsert("b", "original")]).unwrap();
        let pinned = writer.view();
        let release = Arc::clone(&writer.release);
        let index = writer.writer.as_ref().unwrap().index();
        let segments = index.searchable_segment_ids().unwrap();
        assert_eq!(segments.len(), 2);
        *writer.gate.lock().unwrap() = Some(PublicationGate {
            path: temp.path().to_owned(),
            after: false,
        });
        let merge = writer.writer.as_mut().unwrap().merge(&segments);
        wait_for(&temp.path().join("crash-ready"));
        // The real committed merge has passed Tantivy's liveness check and is
        // stopped immediately before publishing meta.json.
        if mode == "join-error" {
            writer.fail_write.store(true, Ordering::SeqCst);
            writer.stage(&[upsert("uncommitted", "discarded")]).unwrap();
        }
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let mut handle = Some(std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = match mode {
                "close" | "join-error" => writer.close(),
                "stage" => {
                    writer.fault = Some(Fault::StageAfter(1));
                    let result = writer.apply_batch(vec![upsert("a", "discarded")]);
                    assert!(matches!(result, Err(PersistentError::Unusable(_))));
                    assert!(matches!(
                        writer.apply_batch(vec![]),
                        Err(PersistentError::Unusable(_))
                    ));
                    writer.close()
                }
                "uncertain" => {
                    writer.fault = Some(Fault::CommitBefore);
                    assert!(matches!(
                        writer.apply_batch(vec![upsert("a", "discarded")]),
                        Err(PersistentError::Uncertain(_))
                    ));
                    assert!(matches!(
                        writer.apply_batch(vec![]),
                        Err(PersistentError::Unusable(_))
                    ));
                    writer.close()
                }
                "drop" => {
                    drop(writer);
                    Ok(())
                }
                _ => unreachable!(),
            };
            done_tx.send(result).unwrap();
        }));
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        if mode == "join-error" {
            // A genuine indexing-worker error returns before the merge wait.
            assert!(
                done_rx
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap()
                    .is_err()
            );
            handle.take().unwrap().join().unwrap();
        } else {
            assert!(done_rx.try_recv().is_err());
        }
        assert!(matches!(
            PersistentWriter::open(temp.path()),
            Err(PersistentError::WriterBusy)
        ));
        assert_eq!(pinned.section_count(), 2);
        signal(temp.path(), "publication-release");
        merge.wait().unwrap();
        if mode != "join-error" {
            done_rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap()
                .unwrap();
            handle.take().unwrap().join().unwrap();
        }
        release.wait();
        // Pinned read views remain alive and must not retain writer ownership.
        let mut reopened = PersistentWriter::open(temp.path()).unwrap();
        assert_eq!(
            fingerprint(&reopened.view(), "a").as_deref(),
            Some("fixture-v1:original")
        );
        assert!(reopened.view().lookup("uncommitted").unwrap().is_none());
        reopened.apply_batch(vec![upsert("c", "later")]).unwrap();
        reopened.close().unwrap();
        assert!(
            PersistentReader::open(temp.path())
                .unwrap()
                .view()
                .lookup("c")
                .unwrap()
                .is_some()
        );
        assert_eq!(pinned.section_count(), 2);
    }
}

#[test]
#[ignore = "subprocess entry point"]
fn process_child() {
    let Some(path) = std::env::var_os("OKF_PERSISTENT_CHILD_ROOT") else {
        return;
    };
    let path = PathBuf::from(path);
    let mode = std::env::var("OKF_PERSISTENT_CHILD_MODE").unwrap();
    match mode.as_str() {
        "metadata-reject" => {
            assert!(PersistentReader::open(&path).is_err());
            assert!(PersistentWriter::open(&path).is_err());
            signal(&path, "finished");
        }
        "relative-create" | "relative-open" => {
            let a = path.join("a");
            let b = path.join("b");
            fs::create_dir_all(&a).unwrap();
            fs::create_dir_all(&b).unwrap();
            PersistentWriter::create(&b.join("corpus"), vec![input("b", "other")])
                .unwrap()
                .close()
                .unwrap();
            std::env::set_current_dir(&a).unwrap();
            if mode == "relative-open" {
                PersistentWriter::create(Path::new("corpus"), vec![input("a", "original")])
                    .unwrap()
                    .close()
                    .unwrap();
            }
            let mut writer = if mode == "relative-create" {
                PersistentWriter::create(Path::new("corpus"), vec![input("a", "original")]).unwrap()
            } else {
                PersistentWriter::open(Path::new("corpus")).unwrap()
            };
            let mut reader = PersistentReader::open(Path::new("corpus")).unwrap();
            std::env::set_current_dir(&b).unwrap();
            writer
                .apply_batch(vec![upsert("a", "replacement")])
                .unwrap();
            reader.refresh().unwrap();
            assert_eq!(
                fingerprint(&reader.view(), "a").as_deref(),
                Some("fixture-v1:replacement")
            );
            assert!(reader.view().lookup("b").unwrap().is_none());
            writer.apply_batch(vec![upsert("c", "later")]).unwrap();
            writer.close().unwrap();
            assert!(
                PersistentReader::open(&a.join("corpus"))
                    .unwrap()
                    .view()
                    .lookup("c")
                    .unwrap()
                    .is_some()
            );
            assert!(
                PersistentReader::open(&b.join("corpus"))
                    .unwrap()
                    .view()
                    .lookup("c")
                    .unwrap()
                    .is_none()
            );
            signal(&path, "finished");
        }
        "reader" => {
            let mut reader = PersistentReader::open(&path).unwrap();
            let pinned = reader.view();
            assert!(matches!(
                PersistentWriter::open(&path),
                Err(PersistentError::WriterBusy)
            ));
            assert_eq!(
                fingerprint(&pinned, "a").as_deref(),
                Some("fixture-v1:original")
            );
            signal(&path, "reader-ready");
            wait_for(&path.join("refresh"));
            assert_eq!(
                fingerprint(&reader.view(), "a").as_deref(),
                Some("fixture-v1:original")
            );
            reader.refresh().unwrap();
            assert_eq!(
                fingerprint(&reader.view(), "a").as_deref(),
                Some("fixture-v1:replacement")
            );
            assert!(reader.view().lookup("b").unwrap().is_none());
            assert!(reader.view().lookup("c").unwrap().is_some());
            assert_eq!(
                fingerprint(&pinned, "a").as_deref(),
                Some("fixture-v1:original")
            );
        }
        "reader-no-writer" => {
            assert_eq!(
                PersistentReader::open(&path)
                    .unwrap()
                    .view()
                    .section_count(),
                2
            );
        }
        "writer-live" => {
            let _writer = PersistentWriter::open(&path).unwrap();
            signal(&path, "writer-ready");
            wait_for(&path.join("never"));
        }
        _ => {
            let mut writer = PersistentWriter::open(&path).unwrap();
            writer
                .stage(&[
                    upsert("a", "replacement"),
                    BatchOperation::Remove("b".into()),
                    upsert("c", "replacement"),
                ])
                .unwrap();
            match mode.as_str() {
                "prepared" => {
                    let _prepared = writer.writer.as_mut().unwrap().prepare_commit().unwrap();
                    signal(&path, "crash-ready");
                    wait_for(&path.join("never"));
                }
                "committed" => {
                    writer.writer.as_mut().unwrap().commit().unwrap();
                    signal(&path, "crash-ready");
                }
                "publication-before" | "publication-after" => {
                    writer
                        .writer
                        .as_mut()
                        .unwrap()
                        .set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
                    *writer.gate.lock().unwrap() = Some(PublicationGate {
                        path: path.clone(),
                        after: mode == "publication-after",
                    });
                    writer.writer.as_mut().unwrap().commit().unwrap();
                    panic!("publication gate must block until killed");
                }
                "staging" => signal(&path, "crash-ready"),
                _ => panic!("unknown process mode"),
            }
            wait_for(&path.join("never"));
        }
    }
}
