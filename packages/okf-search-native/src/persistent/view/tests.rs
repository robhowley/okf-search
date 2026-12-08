use super::*;
use std::fs;
use tantivy::merge_policy::NoMergePolicy;

fn input(id: &str, text: &str) -> WriteDocument {
    WriteDocument {
        fingerprint: format!("fixture-v1:{text}"),
        document: PreparedDocument {
            document_id: id.into(),
            path: format!("{id}.md"),
            document_type: "Note".into(),
            conformance: "strict".into(),
            diagnostics: vec![],
            title: id.into(),
            tags: vec![],
            status: Some("stable".into()),
            stale_after_epoch: None,
            staleness_classified: true,
            trust_tier: Some("human-reviewed".into()),
            resource: id.into(),
            description: String::new(),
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

fn collect(view: &PersistentView, limit: usize) -> Vec<InventoryEntry> {
    let mut all = Vec::new();
    let mut cursor = None;
    loop {
        let (entries, next) = view.inventory_page(limit, cursor.as_deref()).unwrap();
        assert!(entries.len() <= limit);
        if next.is_some() {
            assert_eq!(entries.len(), limit);
        }
        all.extend(entries);
        cursor = next;
        if cursor.is_none() {
            return all;
        }
    }
}

#[test]
fn search_reports_stored_corruption_without_poisoning_or_relabeling_query_errors() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = PersistentWriter::create(temp.path(), vec![input("a", "healthy")]).unwrap();
    let mut corrupt = TantivyDocument::default();
    corrupt.add_text(writer.fields.search.body, "corruptneedle");
    writer
        .writer
        .as_ref()
        .unwrap()
        .add_document(corrupt)
        .unwrap();
    writer.writer.as_mut().unwrap().commit().unwrap();
    writer.reader.refresh().unwrap();
    let view = writer.view();
    let error = view.search("corruptneedle", None).unwrap_err();
    assert!(
        error.reason.starts_with("[ERR_OKF_REBUILD_REQUIRED]"),
        "{error}"
    );
    assert!(error.reason.contains("source documents"));
    assert_eq!(view.search("healthy", None).unwrap().len(), 1);
    let options = SearchOptions {
        limit: Some(-1.0),
        snippet_length: None,
        where_filter: None,
        as_of: None,
        match_mode: None,
        fields: None,
        boost: None,
        fuzzy: None,
    };
    let error = view.search("healthy", Some(options)).unwrap_err();
    assert!(
        error.reason.starts_with("[ERR_OKF_INVALID_SEARCH_OPTIONS]"),
        "{error}"
    );
    writer.apply_batch(vec![upsert("b", "accepted")]).unwrap();
    writer.close().unwrap();
}

#[test]
fn search_maps_only_known_typed_storage_corruption() {
    let temp = tempfile::tempdir().unwrap();
    let writer = PersistentWriter::create(temp.path(), vec![input("a", "healthy")]).unwrap();
    let view = writer.view();
    for error in [
        tantivy::TantivyError::DataCorruption(tantivy::error::DataCorruption::comment_only(
            "damaged postings",
        )),
        tantivy::TantivyError::InvalidArgument("invalid query".into()),
        tantivy::TantivyError::SchemaError("query field mismatch".into()),
    ] {
        let corrupt = matches!(error, tantivy::TantivyError::DataCorruption(_));
        let error = search_committed_impl(
            &view.searcher,
            &view.fields.search,
            None,
            "healthy",
            None,
            || Err(error),
        )
        .map_err(search_error)
        .unwrap_err();
        assert_eq!(
            error.reason.starts_with("[ERR_OKF_REBUILD_REQUIRED]"),
            corrupt,
            "{error}"
        );
    }
    writer.close().unwrap();
}

#[test]
fn pages_exact_live_markers_across_segments_replacements_and_deletes() {
    let root = tempfile::tempdir().unwrap();
    let mut multi = input("multi", "first");
    let mut second = multi.document.sections[0].clone();
    second.section_id = "multi#second".into();
    multi.document.sections.push(second);
    let mut writer =
        PersistentWriter::create(root.path(), vec![multi, input("gone", "gone")]).unwrap();
    writer
        .writer
        .as_ref()
        .unwrap()
        .set_merge_policy(Box::new(NoMergePolicy));
    writer.apply_batch(vec![upsert("new", "second")]).unwrap();
    writer
        .apply_batch(vec![
            BatchOperation::Remove("gone".into()),
            upsert("new", "replacement"),
        ])
        .unwrap();
    let view = writer.view();
    assert!(view.searcher.segment_readers().len() >= 2);
    let mut streamed = Vec::new();
    view.visit_inventory(|entry| {
        streamed.push(entry);
        Ok(())
    })
    .unwrap();
    for limit in [1, 2, 3, 10_000] {
        let entries = collect(&view, limit);
        assert_eq!(
            serde_json::to_value(&entries).unwrap(),
            serde_json::to_value(&streamed).unwrap()
        );
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.document_id != "gone"));
        assert_eq!(
            entries
                .iter()
                .find(|entry| entry.document_id == "multi")
                .unwrap()
                .section_count,
            2
        );
        assert_eq!(
            entries
                .iter()
                .find(|entry| entry.document_id == "new")
                .unwrap()
                .fingerprint,
            "fixture-v1:replacement"
        );
    }
    writer.close().unwrap();
}

#[test]
fn paging_resumes_deep_postings_without_gaps_or_duplicate_markers() {
    let root = tempfile::tempdir().unwrap();
    let documents = (0..350)
        .map(|number| input(&format!("doc-{number}"), "body"))
        .collect();
    let writer = PersistentWriter::create(root.path(), documents).unwrap();
    let view = writer.view();
    let mut expected = Vec::new();
    view.visit_inventory(|entry| {
        expected.push(entry.document_id);
        Ok(())
    })
    .unwrap();
    assert_eq!(expected.len(), 350);
    for limit in [1, 7, 128] {
        let actual: Vec<_> = collect(&view, limit)
            .into_iter()
            .map(|entry| entry.document_id)
            .collect();
        assert_eq!(actual, expected);
    }
    writer.close().unwrap();
}

#[test]
fn live_marker_walk_stops_resumes_at_exact_cursor_and_propagates_errors() {
    let root = tempfile::tempdir().unwrap();
    let writer =
        PersistentWriter::create(root.path(), vec![input("a", "a"), input("b", "b")]).unwrap();
    let view = writer.view();
    let mut addresses = Vec::new();
    view.visit_live_markers(None, |address| {
        addresses.push(address);
        Ok(ControlFlow::Continue(()))
    })
    .unwrap();
    assert_eq!(addresses.len(), 2);
    let (_, cursor) = view.inventory_page(1, None).unwrap();
    let start = view.decode_cursor(cursor.as_deref().unwrap()).unwrap();
    assert_eq!(start, addresses[1]);
    let mut visited = Vec::new();
    view.visit_live_markers(None, |address| {
        visited.push(address);
        Ok(ControlFlow::Break(()))
    })
    .unwrap();
    assert_eq!(visited, addresses[..1]);
    visited.clear();
    let result = view.visit_live_markers(Some(start), |address| {
        visited.push(address);
        Err(PersistentError::Invalid("visitor failed".into()))
    });
    assert!(
        matches!(result, Err(PersistentError::Invalid(message)) if message == "visitor failed")
    );
    assert_eq!(visited, addresses[1..]);
    writer.close().unwrap();
}

#[test]
fn cursors_reject_foreign_refreshed_malformed_and_invalid_limits() {
    let root = tempfile::tempdir().unwrap();
    let writer =
        PersistentWriter::create(root.path(), vec![input("a", "a"), input("b", "b")]).unwrap();
    let view = writer.view();
    let cursor = view.inventory_page(1, None).unwrap().1.unwrap();
    assert_eq!(
        Arc::clone(&view)
            .inventory_page(1, Some(&cursor))
            .unwrap()
            .0
            .len(),
        1
    );
    let mut reader = PersistentReader::open(root.path()).unwrap();
    assert!(reader.view().inventory_page(1, Some(&cursor)).is_err());
    let before = reader.view();
    let own_cursor = before.inventory_page(1, None).unwrap().1.unwrap();
    reader.refresh().unwrap();
    assert!(reader.view().inventory_page(1, Some(&own_cursor)).is_err());
    assert!(before.inventory_page(1, Some(&own_cursor)).is_ok());
    let tampered = format!("{}0", &cursor[..cursor.len() - 1]);
    let tampered = if tampered == cursor {
        format!("{}1", &cursor[..cursor.len() - 1])
    } else {
        tampered
    };
    for invalid in [
        "",
        "v1",
        "v1:0:0",
        "v1:x:1:bad",
        &tampered,
        &"x".repeat(101),
    ] {
        assert!(matches!(
            view.inventory_page(1, Some(invalid)),
            Err(PersistentError::Invalid(_))
        ));
    }
    for limit in [0, 10_001, usize::MAX] {
        assert!(matches!(
            view.inventory_page(limit, None),
            Err(PersistentError::Invalid(_))
        ));
    }
    writer.close().unwrap();
}

#[test]
fn empty_inventory_has_no_continuation() {
    let root = tempfile::tempdir().unwrap();
    let writer = PersistentWriter::create(root.path(), vec![]).unwrap();
    let view = writer.view();
    let (entries, cursor) = view.inventory_page(1, None).unwrap();
    assert!(entries.is_empty());
    assert!(cursor.is_none());
    assert_eq!(view.storage_bytes().unwrap(), 0);
    writer.close().unwrap();
}

fn committed_bytes(view: &PersistentView) -> u64 {
    view.index
        .searchable_segment_metas()
        .unwrap()
        .iter()
        .flat_map(|meta| meta.list_files())
        .filter_map(|path| fs::metadata(view.target.join(path)).ok())
        .map(|metadata| metadata.len())
        .sum()
}

#[test]
fn storage_counts_only_pinned_committed_components_not_staged_or_control_files() {
    let root = tempfile::tempdir().unwrap();
    let mut writer =
        PersistentWriter::create(root.path(), vec![input("a", "a"), input("b", "b")]).unwrap();
    writer
        .writer
        .as_ref()
        .unwrap()
        .set_merge_policy(Box::new(NoMergePolicy));
    writer
        .apply_batch(vec![BatchOperation::Remove("b".into())])
        .unwrap();
    let view = writer.view();
    let expected = committed_bytes(&view);
    assert!(expected > 0);
    assert_eq!(view.storage_bytes().unwrap(), expected);
    fs::write(root.path().join("root-uncommitted"), vec![0; 123]).unwrap();
    let retired = root.path().join("index-retired");
    fs::create_dir(&retired).unwrap();
    fs::write(retired.join("retired.idx"), vec![0; 345]).unwrap();
    fs::write(view.target.join("uncommitted.idx"), vec![0; 567]).unwrap();
    let segment = &view.searcher.segment_readers()[0];
    let other_delete_generation = view
        .index
        .new_segment_meta(segment.segment_id(), segment.max_doc())
        .with_delete_meta(0, u64::MAX)
        .relative_path(SegmentComponent::Delete);
    fs::write(view.target.join(other_delete_generation), vec![0; 789]).unwrap();
    writer.stage(&[upsert("staged", "not committed")]).unwrap();
    let prepared = writer.writer.as_mut().unwrap().prepare_commit().unwrap();
    assert_eq!(view.storage_bytes().unwrap(), expected);
    assert!(view.lookup("staged").unwrap().is_none());
    prepared.abort().unwrap();
    writer.close().unwrap();
}

#[test]
fn storage_reports_invalid_component_instead_of_a_partial_sum() {
    let root = tempfile::tempdir().unwrap();
    let writer = PersistentWriter::create(root.path(), vec![input("a", "a")]).unwrap();
    let view = writer.view();
    let segment = &view.searcher.segment_readers()[0];
    let path = view.target.join(
        view.index
            .new_segment_meta(segment.segment_id(), segment.max_doc())
            .relative_path(SegmentComponent::Postings),
    );
    // The view already maps this component. A directory is not a missing file.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(matches!(
        view.storage_bytes(),
        Err(PersistentError::RebuildRequired(_))
    ));
    fs::remove_dir(path).unwrap();
    writer.close().unwrap();
}

#[test]
fn pinned_pages_survive_commit_merge_and_unlink_while_disk_bytes_drop() {
    let root = tempfile::tempdir().unwrap();
    let mut writer =
        PersistentWriter::create(root.path(), vec![input("a", "a"), input("b", "b")]).unwrap();
    writer
        .writer
        .as_ref()
        .unwrap()
        .set_merge_policy(Box::new(NoMergePolicy));
    let old = writer.view();
    let old_bytes = old.storage_bytes().unwrap();
    let (first, cursor) = old.inventory_page(1, None).unwrap();
    let cursor = cursor.unwrap();
    writer.apply_batch(vec![upsert("c", "c")]).unwrap();
    let current = writer.view();
    assert!(current.inventory_page(1, Some(&cursor)).is_err());
    assert_eq!(old.storage_bytes().unwrap(), old_bytes);
    assert!(current.storage_bytes().unwrap() > old_bytes);
    let segments = writer
        .writer
        .as_ref()
        .unwrap()
        .index()
        .searchable_segment_ids()
        .unwrap();
    assert!(segments.len() >= 2);
    writer
        .writer
        .as_mut()
        .unwrap()
        .merge(&segments)
        .wait()
        .unwrap();
    writer
        .writer
        .as_ref()
        .unwrap()
        .garbage_collect_files()
        .wait()
        .unwrap();
    let (last, next) = old.inventory_page(1, Some(&cursor)).unwrap();
    assert_eq!(first.len() + last.len(), 2);
    assert!(next.is_none());
    assert_eq!(
        old.lookup("a").unwrap().unwrap().fingerprint,
        "fixture-v1:a"
    );
    // Independently opened directories do not share Tantivy GC inventories.
    // Force any remaining linked old components away to prove the missing-path
    // contract even on platforms where GC retains mapped files.
    for segment in old.searcher.segment_readers() {
        let meta = old
            .index
            .new_segment_meta(segment.segment_id(), segment.max_doc());
        for path in meta.list_files() {
            match fs::remove_file(old.target.join(path)) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => panic!("unlink old component: {error}"),
            }
        }
    }
    assert_eq!(old.storage_bytes().unwrap(), 0);
    assert_eq!(collect(&old, 1).len(), 2);
    assert!(old.lookup("b").unwrap().is_some());
    writer.close().unwrap();
}
