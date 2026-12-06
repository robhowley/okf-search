//! Snapshot-bound indexed membership for selected-hit annotations.
//!
//! Build after commit/reload, or restore. A failed optional build must replace
//! the engine's previous view with `None`; callers then use the batched fallback.
//! This module deliberately uses the original annotation policy, not retrieval.

use std::collections::HashMap;
use std::sync::Arc;

use levenshtein_automata::{DFA, Distance};
use tantivy::index::SegmentId;
use tantivy::query::{EnableScoring, Query};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocAddress, DocSet, IndexReader, Searcher, SegmentReader, TERMINATED, TantivyError};

use super::{
    Candidate, EngineError, Fields, QueryPlan, SearchField, field_probe, fuzzy_builder,
    term_match_options,
};

const FIELD_COUNT: usize = SearchField::ALL.len();

struct SegmentTerms {
    id: SegmentId,
    vocabulary: Box<[String]>,
    // Document-major field ranges, including deleted slots. Postings membership
    // is immutable; liveness belongs to the selected searcher's reader instead.
    offsets: Box<[usize]>,
    term_ids: Box<[u32]>,
}

impl SegmentTerms {
    fn build(reader: &SegmentReader, fields: &Fields) -> tantivy::Result<Self> {
        let mut offsets = vec![0usize; reader.max_doc() as usize * FIELD_COUNT + 1];
        // Count then fill flat ranges. Two postings passes avoid a temporary Vec
        // per document/field and keep each field's dictionary traversal order.
        for field in SearchField::ALL {
            let inverted = reader.inverted_index(fields.searchable(field))?;
            let mut stream = inverted.terms().stream()?;
            while stream.advance() {
                let mut postings = inverted
                    .read_postings_from_terminfo(stream.value(), IndexRecordOption::Basic)?;
                while postings.doc() != TERMINATED {
                    let slot = postings.doc() as usize * FIELD_COUNT + field_index(field);
                    let count = offsets.get_mut(slot + 1).ok_or_else(|| {
                        TantivyError::InvalidArgument(
                            "forward annotation posting exceeds segment max_doc".to_owned(),
                        )
                    })?;
                    *count += 1;
                    postings.advance();
                }
            }
        }
        for slot in 1..offsets.len() {
            offsets[slot] += offsets[slot - 1];
        }
        let mut term_ids = vec![0; *offsets.last().unwrap()];
        let mut cursors = offsets[..offsets.len() - 1].to_vec();
        let mut interned: HashMap<String, u32> = HashMap::new();
        for field in SearchField::ALL {
            let inverted = reader.inverted_index(fields.searchable(field))?;
            let mut stream = inverted.terms().stream()?;
            while stream.advance() {
                let text = std::str::from_utf8(stream.key()).map_err(|error| {
                    TantivyError::InvalidArgument(format!(
                        "invalid UTF-8 indexed annotation term: {error}"
                    ))
                })?;
                let id = match interned.get(text) {
                    Some(id) => *id,
                    None => {
                        let id = u32::try_from(interned.len()).map_err(|_| {
                            TantivyError::InvalidArgument(
                                "forward annotation vocabulary exceeds u32 IDs".to_owned(),
                            )
                        })?;
                        interned.insert(text.to_owned(), id);
                        id
                    }
                };
                let mut postings = inverted
                    .read_postings_from_terminfo(stream.value(), IndexRecordOption::Basic)?;
                while postings.doc() != TERMINATED {
                    let slot = postings.doc() as usize * FIELD_COUNT + field_index(field);
                    term_ids[cursors[slot]] = id;
                    cursors[slot] += 1;
                    postings.advance();
                }
            }
        }
        // Move strings, retaining neither a second copy nor the build-time map.
        let mut vocabulary = vec![String::new(); interned.len()];
        for (text, id) in interned {
            vocabulary[id as usize] = text;
        }
        Ok(Self {
            id: reader.segment_id(),
            vocabulary: vocabulary.into_boxed_slice(),
            offsets: offsets.into_boxed_slice(),
            term_ids: term_ids.into_boxed_slice(),
        })
    }

    fn terms(&self, doc: u32, field: SearchField) -> &[u32] {
        let slot = doc as usize * FIELD_COUNT + field_index(field);
        &self.term_ids[self.offsets[slot]..self.offsets[slot + 1]]
    }
}

pub(super) struct ForwardFields {
    // Each engine owns one reader. Its clones share the current Searcher, so
    // snapshot identity also scopes reuse without trusting copied segment IDs.
    reader: IndexReader,
    snapshot: Searcher,
    segments: Vec<Arc<SegmentTerms>>,
}

impl ForwardFields {
    pub(super) fn build(
        reader: &IndexReader,
        fields: &Fields,
        previous: Option<&Self>,
    ) -> tantivy::Result<Self> {
        let snapshot = reader.searcher();
        let reusable: HashMap<_, _> = previous
            .filter(|old| std::ptr::eq(old.reader.searcher().generation(), snapshot.generation()))
            .into_iter()
            .flat_map(|old| &old.segments)
            .map(|segment| (segment.id, segment))
            .collect();
        let mut segments = Vec::with_capacity(snapshot.segment_readers().len());
        for segment in snapshot.segment_readers() {
            let membership = match reusable.get(&segment.segment_id()) {
                Some(cached)
                    if cached.offsets.len() == segment.max_doc() as usize * FIELD_COUNT + 1 =>
                {
                    Arc::clone(cached)
                }
                _ => Arc::new(SegmentTerms::build(segment, fields)?),
            };
            // Ordinals belong to this snapshot, never to the previous view.
            segments.push(membership);
        }
        Ok(Self {
            reader: reader.clone(),
            snapshot,
            segments,
        })
    }

    pub(super) fn matches_searcher(&self, searcher: &Searcher) -> bool {
        // Keep the snapshot alive and compare identity, not just generation
        // numbers (which can coincide across readers and restored engines).
        std::ptr::eq(self.snapshot.generation(), searcher.generation())
    }

    /// The central dispatcher selects this route only for a matching snapshot.
    /// Check again here so neither stale data nor invalid addresses can be used.
    pub(super) fn matched_fields(
        &self,
        searcher: &Searcher,
        plan: &QueryPlan,
        candidates: &[Candidate],
    ) -> Result<Vec<Vec<String>>, EngineError> {
        validate_selected_addresses(searcher, candidates)?;
        if !self.matches_searcher(searcher) {
            return Err(EngineError::StoredInvariant(
                "forward annotations do not match the selected searcher".to_owned(),
            ));
        }
        record_annotation_work(plan, candidates);
        let mut results = vec![Vec::new(); candidates.len()];
        if candidates.is_empty() || plan.terms.is_empty() {
            return Ok(results);
        }
        let matchers = annotation_matchers(plan);
        // Only visited segment-local terms allocate request scratch. IDs from
        // different segment vocabularies must not share acceptance results.
        let mut accepted = HashMap::new();
        for (candidate, result) in candidates.iter().zip(&mut results) {
            let address = candidate.record.address;
            let segment = &self.segments[address.segment_ord as usize];
            for field in &plan.options.fields {
                if segment.terms(address.doc_id, *field).iter().any(|id| {
                    *accepted
                        .entry((address.segment_ord, *id))
                        .or_insert_with(|| {
                            let token = &segment.vocabulary[*id as usize];
                            #[cfg(test)]
                            tests::PREDICATE_VISITS.with(|visits| {
                                visits.borrow_mut().push(token.clone());
                            });
                            matchers.iter().any(|matcher| matcher.accepts(token))
                        })
                }) {
                    result.push(field.name().to_owned());
                }
            }
        }
        #[cfg(test)]
        tests::ACCEPTANCE_SCRATCH.with(|size| size.set((accepted.len(), accepted.capacity())));
        Ok(results)
    }
}

/// Impossible selected addresses are internal invariant errors on both routes,
/// not an omitted field (the legacy response to probe weight/scorer failure).
pub(super) fn validate_selected_addresses(
    searcher: &Searcher,
    candidates: &[Candidate],
) -> Result<(), EngineError> {
    for candidate in candidates {
        let address = candidate.record.address;
        let valid = searcher
            .segment_readers()
            .get(address.segment_ord as usize)
            .is_some_and(|reader| {
                address.doc_id < reader.max_doc() && !reader.is_deleted(address.doc_id)
            });
        if !valid {
            return Err(EngineError::StoredInvariant(format!(
                "invalid selected annotation address {address:?}"
            )));
        }
    }
    Ok(())
}

/// Original-policy fallback, one disabled-scoring weight per requested field
/// and one scorer per represented segment. Results retain candidate/field order.
pub(super) fn batched_matched_fields(
    searcher: &Searcher,
    fields: &Fields,
    plan: &QueryPlan,
    candidates: &[Candidate],
) -> Result<Vec<Vec<String>>, EngineError> {
    validate_selected_addresses(searcher, candidates)?;
    record_annotation_work(plan, candidates);
    let mut results = vec![Vec::new(); candidates.len()];
    if candidates.is_empty() || plan.terms.is_empty() {
        return Ok(results);
    }
    let mut addresses: Vec<_> = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| (candidate.record.address, index))
        .collect();
    addresses
        .sort_unstable_by_key(|(address, index)| (address.segment_ord, address.doc_id, *index));
    for field in &plan.options.fields {
        let probe = field_probe(plan, fields, *field);
        append_probe_matches(searcher, probe.as_ref(), &addresses, *field, &mut results);
    }
    Ok(results)
}

fn append_probe_matches(
    searcher: &Searcher,
    probe: &dyn Query,
    addresses: &[(DocAddress, usize)],
    field: SearchField,
    results: &mut [Vec<String>],
) {
    // Probe failures intentionally omit annotations, preserving the old helper.
    let Ok(weight) = probe.weight(EnableScoring::disabled_from_searcher(searcher)) else {
        return;
    };
    for segment in addresses.chunk_by(|left, right| left.0.segment_ord == right.0.segment_ord) {
        // Addresses were checked against this same searcher before probing.
        let reader = &searcher.segment_readers()[segment[0].0.segment_ord as usize];
        let Ok(mut scorer) = weight.scorer(reader, 1.0) else {
            continue;
        };
        for (address, index) in segment {
            // A seek may overshoot later selected IDs. Never seek backwards or
            // restart an exhausted scorer, including for duplicate addresses.
            if scorer.doc() <= address.doc_id && scorer.seek(address.doc_id) == address.doc_id {
                results[*index].push(field.name().to_owned());
            }
        }
    }
}

fn field_index(field: SearchField) -> usize {
    match field {
        SearchField::Resource => 0,
        SearchField::Title => 1,
        SearchField::Heading => 2,
        SearchField::Description => 3,
        SearchField::Tags => 4,
        SearchField::Type => 5,
        SearchField::Sources => 6,
        SearchField::Body => 7,
    }
}

struct AnnotationMatcher<'a> {
    exact: &'a str,
    fuzzy: Option<DFA>,
    prefix: PrefixMatcher,
}

enum PrefixMatcher {
    None,
    Exact,
    Fuzzy(DFA),
}

impl AnnotationMatcher<'_> {
    fn accepts(&self, token: &str) -> bool {
        // These are three independent alternatives in the original field probe.
        // Fuzzy-prefix acceptance must not stand in for whole-word fuzziness.
        token == self.exact
            || self
                .fuzzy
                .as_ref()
                .is_some_and(|dfa| matches!(dfa.eval(token.as_bytes()), Distance::Exact(_)))
            || match &self.prefix {
                PrefixMatcher::None => false,
                PrefixMatcher::Exact => token.starts_with(self.exact),
                PrefixMatcher::Fuzzy(dfa) => {
                    matches!(dfa.eval(token.as_bytes()), Distance::Exact(_))
                }
            }
    }
}

fn annotation_matchers(plan: &QueryPlan) -> Vec<AnnotationMatcher<'_>> {
    plan.terms
        .iter()
        .enumerate()
        .map(|(index, term)| {
            let options = term_match_options(
                term,
                plan.options.fuzzy_ratio,
                index + 1 == plan.terms.len(),
            );
            let fuzzy =
                (options.distance > 0).then(|| fuzzy_builder(options.distance).build_dfa(term));
            let prefix = match (options.prefix, options.distance) {
                (false, _) => PrefixMatcher::None,
                (true, 0) => PrefixMatcher::Exact,
                (true, distance) => {
                    PrefixMatcher::Fuzzy(fuzzy_builder(distance).build_prefix_dfa(term))
                }
            };
            AnnotationMatcher {
                exact: term,
                fuzzy,
                prefix,
            }
        })
        .collect()
}

fn record_annotation_work(plan: &QueryPlan, candidates: &[Candidate]) {
    #[cfg(not(test))]
    let _ = (plan, candidates);
    #[cfg(test)]
    super::SNIPPET_WORK.with(|work| {
        let mut work = work.borrow_mut();
        for candidate in candidates {
            for field in &plan.options.fields {
                work.matched_field_probes += 1;
                work.matched_field_probe_identities
                    .push((candidate.record.section_id.clone(), field.name().to_owned()));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    use chrono::{DateTime, Utc};
    use napi::bindgen_prelude::Either;
    use tantivy::collector::{Count, TopDocs};
    use tantivy::query::{AllQuery, Explanation, Scorer, Weight};
    use tantivy::schema::TantivyDocument;
    use tantivy::{DocId, Index, IndexReader, IndexWriter, Score, SegmentReader, Term};

    use super::*;
    use crate::{
        PreparedDocument, PreparedSection, SearchOptions, TOKENIZER, add_document, analyzer,
        read_record, resolve_options, schema, tokenize,
    };

    thread_local! {
        pub(super) static PREDICATE_VISITS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        pub(super) static ACCEPTANCE_SCRATCH: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    fn document(id: &str, text: &str) -> PreparedDocument {
        PreparedDocument {
            document_id: id.to_owned(),
            path: format!("{id}.md"),
            document_type: "Note".to_owned(),
            conformance: "strict".to_owned(),
            diagnostics: vec![],
            title: "ordinary".to_owned(),
            tags: vec![],
            status: Some("stable".to_owned()),
            stale_after_epoch: None,
            staleness_classified: true,
            trust_tier: Some("human-reviewed".to_owned()),
            resource: "ordinary".to_owned(),
            description: "ordinary".to_owned(),
            source_text: "ordinary".to_owned(),
            sections: vec![PreparedSection {
                section_id: format!("{id}#root"),
                heading_path: "ordinary".to_owned(),
                text: text.to_owned(),
                start_line: 1.0,
                end_line: 3.0,
            }],
        }
    }

    fn plan(query: &str, ratio: f64, fields: &[&str], mode: &str) -> QueryPlan {
        QueryPlan {
            terms: tokenize(query),
            options: resolve_options(Some(SearchOptions {
                limit: Some(50.0),
                snippet_length: None,
                where_filter: None,
                as_of: Some(DateTime::<Utc>::UNIX_EPOCH),
                match_mode: Some(mode.to_owned()),
                fields: Some(fields.iter().map(|field| (*field).to_owned()).collect()),
                boost: None,
                fuzzy: Some(Either::B(ratio)),
            }))
            .expect("annotation options"),
        }
    }

    fn fixture() -> (Index, IndexWriter, Fields) {
        let (schema, fields) = schema();
        let index = Index::create_in_ram(schema);
        index.tokenizers().register(TOKENIZER, analyzer());
        let writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        (index, writer, fields)
    }

    fn candidates(searcher: &Searcher, fields: &Fields) -> Vec<Candidate> {
        searcher
            .search(
                &AllQuery,
                &TopDocs::with_limit((searcher.num_docs() as usize).max(1)).order_by_score(),
            )
            .unwrap()
            .into_iter()
            .map(|(score, address)| Candidate {
                score,
                record: read_record(searcher, fields, address).unwrap(),
            })
            .collect()
    }

    fn assert_parity(
        view: &ForwardFields,
        searcher: &Searcher,
        fields: &Fields,
        plan: &QueryPlan,
        selected: &[Candidate],
    ) -> Vec<Vec<String>> {
        assert!(view.matches_searcher(searcher));
        let expected: Vec<_> = selected
            .iter()
            .map(|candidate| old_probe_fields(searcher, fields, plan, candidate.record.address))
            .collect();
        assert_eq!(
            batched_matched_fields(searcher, fields, plan, selected).unwrap(),
            expected,
            "batched original probes: {:?}",
            plan.terms,
        );
        let actual = view.matched_fields(searcher, plan, selected).unwrap();
        assert_eq!(
            actual, expected,
            "forward original probes: {:?}",
            plan.terms
        );
        actual
    }

    // The old per-hit probes remain an oracle here only, not a third production
    // annotation route that the integrator must keep in lib.rs.
    fn old_probe_fields(
        searcher: &Searcher,
        fields: &Fields,
        plan: &QueryPlan,
        address: DocAddress,
    ) -> Vec<String> {
        plan.options
            .fields
            .iter()
            .filter_map(|field| {
                let probe = field_probe(plan, fields, *field);
                let weight = probe
                    .weight(EnableScoring::disabled_from_searcher(searcher))
                    .ok()?;
                let reader = &searcher.segment_readers()[address.segment_ord as usize];
                let mut scorer = weight.scorer(reader, 1.0).ok()?;
                (scorer.doc() <= address.doc_id && scorer.seek(address.doc_id) == address.doc_id)
                    .then(|| field.name().to_owned())
            })
            .collect()
    }

    fn set_field(document: &mut PreparedDocument, field: SearchField, text: &str) {
        match field {
            SearchField::Resource => document.resource = text.to_owned(),
            SearchField::Title => document.title = text.to_owned(),
            SearchField::Heading => document.sections[0].heading_path = text.to_owned(),
            SearchField::Description => document.description = text.to_owned(),
            SearchField::Tags => document.tags = vec![text.to_owned(), text.to_owned()],
            SearchField::Type => document.document_type = text.to_owned(),
            SearchField::Sources => document.source_text = text.to_owned(),
            SearchField::Body => document.sections[0].text = text.to_owned(),
        }
    }

    #[test]
    fn all_fields_unicode_requested_order_sparse_segments_and_duplicate_addresses() {
        let (index, mut writer, fields) = fixture();
        let text = "Retrieval café 東京語 𐐀road a ab the";
        for batch in 0..3 {
            for field in SearchField::ALL {
                let mut value = document(&format!("{batch}-{}", field.name()), "ordinary");
                set_field(&mut value, field, text);
                add_document(&writer, &fields, &value).unwrap();
            }
            let mut shared = document(&format!("{batch}-shared"), text);
            for field in SearchField::ALL {
                set_field(&mut shared, field, text);
            }
            add_document(&writer, &fields, &shared).unwrap();
            writer.commit().unwrap();
        }
        // A native deletion leaves a max_doc slot and a sparse selection.
        writer.delete_term(Term::from_field_text(fields.document_id, "1-body"));
        writer.commit().unwrap();
        let reader: IndexReader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.segment_readers().len(), 3);
        let view = ForwardFields::build(&reader, &fields, None).unwrap();
        let mut selected = candidates(&searcher, &fields);
        selected.retain(|candidate| !candidate.record.document_id.starts_with("2-"));
        selected.reverse();
        selected.push(selected[1].clone());
        let names = [
            "sources",
            "tags",
            "body",
            "type",
            "description",
            "heading",
            "title",
            "resource",
        ];
        for (query, ratio, mode) in [
            ("retrieval", 0.0, "any"),
            ("retrievla", 0.2, "any"),
            ("rexxieval", 0.2, "any"),
            ("ret", 0.0, "any"),
            ("ret", 0.2, "any"),
            ("cafe", 0.1, "any"),
            ("東京語", 0.0, "any"),
            ("𐐨road", 0.2, "any"),
            ("b", 0.2, "any"),
            ("ac", 0.2, "any"),
            ("the", 0.0, "any"),
            ("missing the", 0.0, "all"),
            ("retrieval absent", 0.0, "all"),
            ("retrieval retrieval", 0.2, "all"),
            ("ret the", 0.0, "any"),
            ("zzzz", 1.0, "any"),
        ] {
            let plan = plan(query, ratio, &names, mode);
            let actual = assert_parity(&view, &searcher, &fields, &plan, &selected);
            if query == "retrieval absent" || query == "missing the" {
                for (candidate, result) in selected.iter().zip(&actual) {
                    if candidate.record.document_id.ends_with("shared") {
                        assert_eq!(result, &names, "original terms and caller field order");
                    } else {
                        assert_eq!(result.len(), 1, "annotations use OR, even in all mode");
                    }
                }
            }
        }
        // IDs are shared across fields only within their segment. Repeated
        // tags do not duplicate a (doc, field, term) membership in flat ranges.
        for (segment, reader) in view.segments.iter().zip(searcher.segment_readers()) {
            assert_eq!(
                segment
                    .vocabulary
                    .iter()
                    .filter(|term| *term == "retrieval")
                    .count(),
                1
            );
            assert_eq!(
                segment.offsets.len(),
                reader.max_doc() as usize * FIELD_COUNT + 1
            );
            assert_eq!(segment.offsets[0], 0);
            assert_eq!(*segment.offsets.last().unwrap(), segment.term_ids.len());
            for doc in 0..reader.max_doc() {
                for field in SearchField::ALL {
                    let terms = segment.terms(doc, field);
                    assert_eq!(terms.iter().collect::<HashSet<_>>().len(), terms.len());
                }
            }
        }
        let deduped = plan("retrieval", 0.0, &["body", "title", "body"], "any");
        assert_parity(&view, &searcher, &fields, &deduped, &selected);
    }

    #[test]
    fn original_annotation_policy_keeps_occurrences_rounded_short_fuzzy_and_final_prefix() {
        let fields = ["body"];
        let rounded = plan("rexxieval", 0.2, &fields, "any");
        assert!(annotation_matchers(&rounded)[0].accepts("retrieval"));
        for (query, token, ratio, expected) in [
            ("b", "a", 0.2, true),
            ("ac", "ab", 0.2, true),
            ("abc", "axc", f64::MIN_POSITIVE, true),
            ("cafe", "café", 0.1, true),
            ("retrievla", "retrieval", 0.2, true),
            ("ret", "retrieval", 0.0, true),
            ("rxt", "retrieval", 0.2, true),
            ("rxt", "retrieval", 0.0, false),
        ] {
            let plan = plan(query, ratio, &fields, "any");
            assert_eq!(annotation_matchers(&plan)[0].accepts(token), expected);
        }
        let duplicate = plan("ret the ret", 0.0, &fields, "all");
        let matchers = annotation_matchers(&duplicate);
        assert_eq!(matchers.len(), 3);
        assert!(!matchers[0].accepts("retrieval"));
        assert!(matchers[1].accepts("the"));
        assert!(matchers[2].accepts("retrieval"));
        let trailing_stopword = plan("ret the", 0.0, &fields, "any");
        let matchers = annotation_matchers(&trailing_stopword);
        assert!(!matchers[0].accepts("retrieval"));
        assert!(matchers[1].accepts("therefore"));

        // Prove the explicit union independently: rejecting prefix acceptance
        // cannot discard exact or whole-word fuzzy acceptance.
        let matcher = AnnotationMatcher {
            exact: "cat",
            fuzzy: Some(fuzzy_builder(1).build_dfa("cat")),
            prefix: PrefixMatcher::Fuzzy(fuzzy_builder(1).build_prefix_dfa("zzzz")),
        };
        assert!(matcher.accepts("cat"));
        assert!(matcher.accepts("bat"));
        assert!(!matcher.accepts("batmore"));
    }

    #[test]
    fn actual_indexed_membership_excludes_overlong_tokens_in_every_field() {
        let (index, mut writer, fields) = fixture();
        let indexed = format!("ret{}", "a".repeat(crate::MAX_TOKEN_LEN - 3));
        let rejected = format!("ret{}", "b".repeat(crate::MAX_TOKEN_LEN));
        for field in SearchField::ALL {
            for (id, text) in [("indexed", &indexed), ("rejected", &rejected)] {
                let mut value = document(&format!("{id}-{}", field.name()), "ordinary");
                set_field(&mut value, field, text);
                add_document(&writer, &fields, &value).unwrap();
            }
        }
        writer.commit().unwrap();
        let reader: IndexReader = index.reader().unwrap();
        let searcher = reader.searcher();
        let view = ForwardFields::build(&reader, &fields, None).unwrap();
        assert!(
            view.segments
                .iter()
                .any(|segment| segment.vocabulary.contains(&indexed))
        );
        assert!(
            view.segments
                .iter()
                .all(|segment| !segment.vocabulary.contains(&rejected))
        );
        let selected = candidates(&searcher, &fields);
        let names: Vec<_> = SearchField::ALL.iter().map(|field| field.name()).collect();
        let plan = plan("ret", 0.0, &names, "any");
        let results = assert_parity(&view, &searcher, &fields, &plan, &selected);
        for (candidate, result) in selected.iter().zip(results) {
            if candidate.record.document_id.starts_with("rejected-") {
                assert!(result.is_empty());
            } else {
                let field = candidate
                    .record
                    .document_id
                    .strip_prefix("indexed-")
                    .unwrap();
                assert_eq!(result, [field]);
            }
        }
    }

    #[test]
    fn acceptance_is_lazy_selected_only_stops_per_field_and_is_query_local() {
        let (index, mut writer, fields) = fixture();
        let mut selected_document = document("selected", "aaa zzz");
        selected_document.title = "aaa zzz".to_owned();
        add_document(&writer, &fields, &selected_document).unwrap();
        add_document(
            &writer,
            &fields,
            &document("unselected", "hidden unrelated vocabulary"),
        )
        .unwrap();
        writer.commit().unwrap();
        let reader: IndexReader = index.reader().unwrap();
        let searcher = reader.searcher();
        let view = ForwardFields::build(&reader, &fields, None).unwrap();
        let selected: Vec<_> = candidates(&searcher, &fields)
            .into_iter()
            .filter(|candidate| candidate.record.document_id == "selected")
            .collect();
        let repeated = vec![selected[0].clone(), selected[0].clone()];
        PREDICATE_VISITS.with(|visits| visits.borrow_mut().clear());
        let first = plan("aaa", 0.0, &["title", "body"], "any");
        assert_eq!(
            view.matched_fields(&searcher, &first, &repeated).unwrap(),
            vec![vec!["title", "body"], vec!["title", "body"]],
        );
        PREDICATE_VISITS.with(|visits| assert_eq!(*visits.borrow(), ["aaa"]));
        ACCEPTANCE_SCRATCH.with(|size| assert_eq!(size.get().0, 1));
        PREDICATE_VISITS.with(|visits| visits.borrow_mut().clear());
        let second = plan("zzz", 0.0, &["title", "body"], "any");
        view.matched_fields(&searcher, &second, &repeated).unwrap();
        PREDICATE_VISITS.with(|visits| assert_eq!(*visits.borrow(), ["aaa", "zzz"]));
        ACCEPTANCE_SCRATCH.with(|size| assert_eq!(size.get().0, 2));
    }

    #[test]
    fn sparse_acceptance_scales_with_visited_terms_and_separates_segment_local_ids() {
        let mut sizes = Vec::new();
        for vocabulary_size in [0, 2048] {
            let (index, mut writer, fields) = fixture();
            for (id, token) in [("one", "aaa"), ("two", "zzz")] {
                let mut value = document(id, token);
                value.title = token.to_owned();
                add_document(&writer, &fields, &value).unwrap();
                let noise = (0..vocabulary_size)
                    .map(|n| format!("hidden{n}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                add_document(&writer, &fields, &document(&format!("noise-{id}"), &noise)).unwrap();
                writer.commit().unwrap();
            }
            let reader: IndexReader = index.reader().unwrap();
            let searcher = reader.searcher();
            let view = ForwardFields::build(&reader, &fields, None).unwrap();
            assert!(
                view.segments
                    .iter()
                    .all(|segment| segment.vocabulary.len() >= vocabulary_size)
            );
            let mut selected = candidates(&searcher, &fields);
            selected.retain(|candidate| !candidate.record.document_id.starts_with("noise"));
            let ids: Vec<_> = selected
                .iter()
                .map(|candidate| {
                    let address = candidate.record.address;
                    view.segments[address.segment_ord as usize]
                        .terms(address.doc_id, SearchField::Body)[0]
                })
                .collect();
            assert_eq!(
                ids[0], ids[1],
                "same ID denotes different spellings across segments"
            );
            let plan = plan("aaa", 0.0, &["title", "body"], "any");
            for _ in 0..2 {
                PREDICATE_VISITS.with(|visits| visits.borrow_mut().clear());
                let results = assert_parity(&view, &searcher, &fields, &plan, &selected);
                for (candidate, result) in selected.iter().zip(results) {
                    assert_eq!(
                        result,
                        if candidate.record.document_id == "one" {
                            vec!["title", "body"]
                        } else {
                            vec![]
                        }
                    );
                }
                PREDICATE_VISITS.with(|visits| assert_eq!(visits.borrow().len(), 2));
                let size = ACCEPTANCE_SCRATCH.with(Cell::get);
                assert_eq!(size.0, 2);
                sizes.push(size);
                selected.reverse();
            }
        }
        assert!(
            sizes.iter().all(|size| *size == sizes[0]),
            "scratch length and capacity depend on visited terms, not vocabulary size"
        );
    }

    #[test]
    fn identical_segment_ids_and_generations_in_another_reader_cannot_reuse_backing() {
        let (index, mut writer, fields) = fixture();
        add_document(&writer, &fields, &document("one", "needle")).unwrap();
        writer.commit().unwrap();
        let reader: IndexReader = index.reader().unwrap();
        let searcher = reader.searcher();
        let view = ForwardFields::build(&reader, &fields, None).unwrap();
        assert!(view.matches_searcher(&searcher.clone()));
        let other_reader: IndexReader = index.reader().unwrap();
        let other = other_reader.searcher();
        assert_eq!(searcher.generation(), other.generation());
        assert!(!view.matches_searcher(&other));
        let plan = plan("needle", 0.0, &["body"], "any");
        let selected = candidates(&other, &fields);
        assert!(matches!(
            view.matched_fields(&other, &plan, &selected),
            Err(EngineError::StoredInvariant(_))
        ));
        let rebuilt = ForwardFields::build(&other_reader, &fields, Some(&view)).unwrap();
        assert!(!Arc::ptr_eq(&view.segments[0], &rebuilt.segments[0]));
        assert_parity(&rebuilt, &other, &fields, &plan, &selected);
    }

    #[test]
    fn manual_reload_replace_remove_reinsert_and_merge_preserve_snapshot_membership() {
        let (index, mut writer, fields) = fixture();
        let mut changing = document("changing", "ordinary");
        changing.title = "needle".to_owned();
        add_document(&writer, &fields, &changing).unwrap();
        writer.commit().unwrap();
        add_document(&writer, &fields, &document("retained", "needle")).unwrap();
        writer.commit().unwrap();
        let reader: IndexReader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        let old_searcher = reader.searcher();
        let old_view = ForwardFields::build(&reader, &fields, None).unwrap();
        let old_selected = candidates(&old_searcher, &fields);
        let plan = plan("needle", 0.0, &["body", "title"], "any");
        let before = assert_parity(&old_view, &old_searcher, &fields, &plan, &old_selected);
        let changing_index = old_selected
            .iter()
            .position(|candidate| candidate.record.document_id == "changing")
            .unwrap();
        assert_eq!(before[changing_index], ["title"]);

        writer.delete_term(Term::from_field_text(fields.document_id, "changing"));
        add_document(&writer, &fields, &document("changing", "needle")).unwrap();
        writer.commit().unwrap();
        reader.reload().unwrap();
        let replaced = reader.searcher();
        assert!(!old_view.matches_searcher(&replaced));
        assert_parity(&old_view, &old_searcher, &fields, &plan, &old_selected);
        let replaced_view = ForwardFields::build(&reader, &fields, Some(&old_view)).unwrap();
        let retained = old_view.segments.iter().find(|old| {
            replaced_view
                .segments
                .iter()
                .any(|new| Arc::ptr_eq(old, new))
        });
        assert!(
            retained.is_some(),
            "unchanged segment backing survives replacement"
        );
        let selected = candidates(&replaced, &fields);
        assert_eq!(
            assert_parity(&replaced_view, &replaced, &fields, &plan, &selected),
            vec![vec!["body"]; 2]
        );

        writer.delete_term(Term::from_field_text(fields.document_id, "changing"));
        writer.commit().unwrap();
        reader.reload().unwrap();
        let removed = reader.searcher();
        assert!(!replaced_view.matches_searcher(&removed));
        let removed_view = ForwardFields::build(&reader, &fields, Some(&replaced_view)).unwrap();
        assert!(removed_view.segments.iter().all(|new| {
            replaced_view
                .segments
                .iter()
                .any(|old| Arc::ptr_eq(old, new))
        }));
        assert_eq!(
            assert_parity(
                &removed_view,
                &removed,
                &fields,
                &plan,
                &candidates(&removed, &fields)
            ),
            vec![vec!["body"]]
        );

        let mut reinserted = document("changing", "needle");
        reinserted.title = "needle".to_owned();
        add_document(&writer, &fields, &reinserted).unwrap();
        writer.commit().unwrap();
        reader.reload().unwrap();
        let reinserted = reader.searcher();
        assert!(!removed_view.matches_searcher(&reinserted));
        let reinserted_view = ForwardFields::build(&reader, &fields, Some(&removed_view)).unwrap();
        let selected = candidates(&reinserted, &fields);
        let expected = assert_parity(&reinserted_view, &reinserted, &fields, &plan, &selected);
        assert!(expected.iter().any(|fields| fields == &["body", "title"]));
        let segments: Vec<_> = reinserted
            .segment_readers()
            .iter()
            .map(|reader| reader.segment_id())
            .collect();
        writer.merge(&segments).wait().unwrap();
        reader.reload().unwrap();
        let merged = reader.searcher();
        assert!(!reinserted_view.matches_searcher(&merged));
        assert_eq!(merged.segment_readers().len(), 1);
        let merged_view = ForwardFields::build(&reader, &fields, Some(&reinserted_view)).unwrap();
        assert!(
            reinserted_view
                .segments
                .iter()
                .all(|old| !Arc::ptr_eq(old, &merged_view.segments[0]))
        );
        let merged_selected = candidates(&merged, &fields);
        let actual = assert_parity(&merged_view, &merged, &fields, &plan, &merged_selected);
        for (candidate, fields) in merged_selected.iter().zip(actual) {
            let original = selected
                .iter()
                .position(|old| old.record.document_id == candidate.record.document_id)
                .unwrap();
            assert_eq!(fields, expected[original]);
        }
    }

    #[test]
    fn engine_commits_reuse_unchanged_segments_but_rebuild_new_and_merged_segments() {
        let mut engine = crate::Engine::new(vec![document("one", "needle")]).unwrap();
        engine
            .writer
            .set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        let original = engine.forward_fields.as_ref().unwrap().segments[0].clone();
        let old_snapshot = engine.reader.searcher();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("segments.okf");
        let path = path.to_str().unwrap();
        let guard = crate::persistence::WriterGuard::acquire(path).unwrap();
        crate::persistence::Snapshot::capture(&engine)
            .publish(&guard)
            .unwrap();
        let restored = crate::persistence::load(path).unwrap().unwrap();
        let restored_view = restored.forward_fields.as_ref().unwrap();
        assert_eq!(restored_view.segments[0].id, original.id);
        assert!(!Arc::ptr_eq(&restored_view.segments[0], &original));
        assert!(!restored_view.matches_searcher(&old_snapshot));
        let rebuilt = ForwardFields::build(
            &restored.reader,
            &restored.fields,
            engine.forward_fields.as_ref(),
        )
        .unwrap();
        assert!(!Arc::ptr_eq(&rebuilt.segments[0], &original));
        engine.ingest(document("two", "another")).unwrap();
        let view = engine.forward_fields.as_ref().unwrap();
        assert!(!view.matches_searcher(&old_snapshot));
        assert_eq!(view.segments.len(), 2);
        assert!(view.segments.iter().any(|new| Arc::ptr_eq(new, &original)));
        let added = view
            .segments
            .iter()
            .find(|new| new.id != original.id)
            .unwrap();
        assert!(!Arc::ptr_eq(added, &original));
        assert!(added.vocabulary.iter().any(|term| term == "another"));
        assert!(!original.vocabulary.iter().any(|term| term == "another"));
        let before_reload = view.segments.clone();
        let before_reload_snapshot = engine.reader.searcher();
        engine.commit("reload without writes").unwrap();
        let reloaded = engine.forward_fields.as_ref().unwrap();
        assert!(!reloaded.matches_searcher(&before_reload_snapshot));
        assert!(
            reloaded
                .segments
                .iter()
                .all(|new| before_reload.iter().any(|old| Arc::ptr_eq(new, old)))
        );
        let ids = engine._index.searchable_segment_ids().unwrap();
        engine.writer.merge(&ids).wait().unwrap();
        engine.commit("merge").unwrap();
        let merged = engine.forward_fields.as_ref().unwrap();
        assert_eq!(merged.segments.len(), 1);
        assert!(
            before_reload
                .iter()
                .all(|old| !Arc::ptr_eq(old, &merged.segments[0]))
        );
        let searcher = engine.reader.searcher();
        assert_parity(
            merged,
            &searcher,
            &engine.fields,
            &plan("needle another", 0.2, &["title", "body"], "any"),
            &candidates(&searcher, &engine.fields),
        );
    }

    #[test]
    fn delete_only_reuses_membership_with_current_live_mask_and_changed_ordinals() {
        let (index, mut writer, fields) = fixture();
        for batch in 0..3 {
            for doc in 0..2 {
                add_document(
                    &writer,
                    &fields,
                    &document(&format!("{batch}-{doc}"), "needle"),
                )
                .unwrap();
            }
            writer.commit().unwrap();
        }
        let reader: IndexReader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        let before = reader.searcher();
        let old_view = ForwardFields::build(&reader, &fields, None).unwrap();
        let selected = candidates(&before, &fields);
        // Removing ordinal zero shifts the other segments. A partial deletion
        // in the next segment changes its live mask, but not its membership.
        let deleted = selected
            .iter()
            .find(|candidate| candidate.record.address.segment_ord == 1)
            .unwrap();
        for candidate in &selected {
            if candidate.record.address.segment_ord == 0
                || candidate.record.address == deleted.record.address
            {
                writer.delete_term(Term::from_field_text(
                    fields.document_id,
                    &candidate.record.document_id,
                ));
            }
        }
        writer.commit().unwrap();
        reader.reload().unwrap();
        let after = reader.searcher();
        let view = ForwardFields::build(&reader, &fields, Some(&old_view)).unwrap();
        assert!(!old_view.matches_searcher(&after));
        assert_eq!(view.segments.len(), 2);
        let mut changed_ordinal = false;
        for (new_ord, new) in view.segments.iter().enumerate() {
            let old_ord = old_view
                .segments
                .iter()
                .position(|old| old.id == new.id)
                .unwrap();
            assert!(Arc::ptr_eq(new, &old_view.segments[old_ord]));
            changed_ordinal |= old_ord != new_ord;
        }
        assert!(changed_ordinal);
        let mut dead = deleted.clone();
        dead.record.address.segment_ord = view
            .segments
            .iter()
            .position(|segment| segment.id == old_view.segments[1].id)
            .unwrap() as u32;
        let plan = plan("needle", 0.0, &["body"], "any");
        assert!(matches!(
            view.matched_fields(&after, &plan, &[dead]),
            Err(EngineError::StoredInvariant(_))
        ));
        assert_parity(&view, &after, &fields, &plan, &candidates(&after, &fields));
        assert_parity(&old_view, &before, &fields, &plan, &selected);
    }

    #[test]
    fn invalid_addresses_are_errors_on_both_routes_even_for_empty_queries() {
        let (index, mut writer, fields) = fixture();
        for id in ["live", "deleted"] {
            add_document(&writer, &fields, &document(id, "needle")).unwrap();
        }
        writer.commit().unwrap();
        let reader: IndexReader = index.reader().unwrap();
        let before = reader.searcher();
        let deleted = candidates(&before, &fields)
            .into_iter()
            .find(|candidate| candidate.record.document_id == "deleted")
            .unwrap();
        writer.delete_term(Term::from_field_text(fields.document_id, "deleted"));
        writer.commit().unwrap();
        reader.reload().unwrap();
        let searcher = reader.searcher();
        let view = ForwardFields::build(&reader, &fields, None).unwrap();
        let valid = candidates(&searcher, &fields).pop().unwrap();
        let invalid = [
            DocAddress::new(searcher.segment_readers().len() as u32, 0),
            DocAddress::new(0, searcher.segment_readers()[0].max_doc()),
            DocAddress::new(0, TERMINATED),
            deleted.record.address,
        ];
        for query in ["needle", ""] {
            let plan = plan(query, 0.0, &["body"], "any");
            for address in invalid {
                let mut candidate = valid.clone();
                candidate.record.address = address;
                let selected = [valid.clone(), candidate];
                assert!(matches!(
                    view.matched_fields(&searcher, &plan, &selected),
                    Err(EngineError::StoredInvariant(_))
                ));
                assert!(matches!(
                    batched_matched_fields(&searcher, &fields, &plan, &selected),
                    Err(EngineError::StoredInvariant(_))
                ));
            }
        }
    }

    #[test]
    fn empty_snapshots_queries_and_selections_do_no_predicate_work() {
        let (index, mut writer, fields) = fixture();
        writer.commit().unwrap();
        let reader: IndexReader = index.reader().unwrap();
        let empty = reader.searcher();
        let view = ForwardFields::build(&reader, &fields, None).unwrap();
        assert!(view.segments.is_empty());
        let nonempty_plan = plan("needle", 0.2, &["body"], "any");
        assert_parity(&view, &empty, &fields, &nonempty_plan, &[]);
        add_document(&writer, &fields, &document("one", "needle")).unwrap();
        writer.commit().unwrap();
        reader.reload().unwrap();
        let searcher = reader.searcher();
        let view = ForwardFields::build(&reader, &fields, None).unwrap();
        let selected = candidates(&searcher, &fields);
        let empty_plan = plan("", 0.2, &["body"], "any");
        PREDICATE_VISITS.with(|visits| visits.borrow_mut().clear());
        assert_eq!(
            view.matched_fields(&searcher, &empty_plan, &selected)
                .unwrap(),
            vec![Vec::<String>::new()]
        );
        assert_eq!(
            batched_matched_fields(&searcher, &fields, &empty_plan, &selected).unwrap(),
            vec![Vec::<String>::new()]
        );
        assert!(
            view.matched_fields(&searcher, &nonempty_plan, &[])
                .unwrap()
                .is_empty()
        );
        PREDICATE_VISITS.with(|visits| assert!(visits.borrow().is_empty()));
    }

    #[test]
    fn ordinary_build_failure_returns_no_partial_view_and_native_fallback_remains_usable() {
        let (index, mut writer, fields) = fixture();
        add_document(&writer, &fields, &document("one", "needle")).unwrap();
        // A real numeric dictionary supplies invalid UTF-8 bytes without
        // allocating billions of terms or tampering with a shared directory.
        let mut numeric = TantivyDocument::default();
        numeric.add_u64(fields.staleness_classified, u64::MAX);
        writer.add_document(numeric).unwrap();
        writer.commit().unwrap();
        let reader: IndexReader = index.reader().unwrap();
        let searcher = reader.searcher();
        let mut bad_fields = fields.clone();
        bad_fields.resource = fields.staleness_classified;
        let error = ForwardFields::build(&reader, &bad_fields, None)
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("invalid UTF-8 indexed annotation term")
        );
        let mut optional_view = ForwardFields::build(&reader, &fields, None).ok();
        assert!(optional_view.is_some());
        // Integration must assign the entire result, not retain the old value.
        optional_view = ForwardFields::build(&reader, &bad_fields, None).ok();
        assert!(optional_view.is_none());
        let plan = plan("needle", 0.0, &["body"], "any");
        let selected: Vec<_> = searcher
            .search(
                field_probe(&plan, &fields, SearchField::Body).as_ref(),
                &TopDocs::with_limit(1).order_by_score(),
            )
            .unwrap()
            .into_iter()
            .map(|(score, address)| Candidate {
                score,
                record: read_record(&searcher, &fields, address).unwrap(),
            })
            .collect();
        assert_eq!(
            batched_matched_fields(&searcher, &fields, &plan, &selected).unwrap(),
            vec![vec!["body"]]
        );
        assert_eq!(searcher.search(&AllQuery, &Count).unwrap(), 2);
        optional_view = ForwardFields::build(&reader, &fields, None).ok();
        assert!(
            optional_view.is_some(),
            "later builds recover without poisoning native index"
        );
    }

    #[derive(Clone, Debug)]
    struct CountingProbe {
        counts: Arc<Mutex<(usize, Vec<SegmentId>)>>,
        fail_weight: bool,
        fail_segment: Option<SegmentId>,
    }

    impl Query for CountingProbe {
        fn weight(&self, enabled: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
            assert!(!enabled.is_scoring_enabled());
            self.counts.lock().unwrap().0 += 1;
            if self.fail_weight {
                return Err(TantivyError::InvalidArgument(
                    "probe weight failure".to_owned(),
                ));
            }
            Ok(Box::new(self.clone()))
        }
    }

    impl Weight for CountingProbe {
        fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
            self.counts.lock().unwrap().1.push(reader.segment_id());
            if self.fail_segment == Some(reader.segment_id()) {
                return Err(TantivyError::InvalidArgument(
                    "probe scorer failure".to_owned(),
                ));
            }
            AllQuery
                .weight(EnableScoring::disabled_from_schema(reader.schema()))?
                .scorer(reader, boost)
        }

        fn explain(&self, _reader: &SegmentReader, _doc: DocId) -> tantivy::Result<Explanation> {
            unreachable!("non-scoring annotation probes do not explain scores")
        }
    }

    #[test]
    fn batched_probes_build_once_per_field_and_segment_and_omit_only_failures() {
        let (index, mut writer, fields) = fixture();
        for id in ["one", "two", "three"] {
            add_document(&writer, &fields, &document(id, "needle")).unwrap();
            writer.commit().unwrap();
        }
        let reader: IndexReader = index.reader().unwrap();
        let searcher = reader.searcher();
        let selected = candidates(&searcher, &fields);
        // Deliberately represent only two of the three segments, with repeats.
        let mut addresses = vec![
            (selected[0].record.address, 2),
            (selected[1].record.address, 0),
            (selected[0].record.address, 1),
        ];
        addresses
            .sort_unstable_by_key(|(address, index)| (address.segment_ord, address.doc_id, *index));
        let represented: HashSet<_> = addresses
            .iter()
            .map(|(address, _)| address.segment_ord)
            .collect();
        assert_eq!(represented.len(), 2);
        let failed = searcher.segment_readers()[addresses[0].0.segment_ord as usize].segment_id();
        for (fail_weight, fail_segment) in [(false, None), (true, None), (false, Some(failed))] {
            let counts = Arc::new(Mutex::new((0, vec![])));
            let probe = CountingProbe {
                counts: counts.clone(),
                fail_weight,
                fail_segment,
            };
            let mut results = vec![vec![]; addresses.len()];
            append_probe_matches(
                &searcher,
                &probe,
                &addresses,
                SearchField::Body,
                &mut results,
            );
            let counts = counts.lock().unwrap();
            assert_eq!(counts.0, 1);
            assert_eq!(counts.1.len(), if fail_weight { 0 } else { 2 });
            assert_eq!(
                counts.1.iter().collect::<HashSet<_>>().len(),
                counts.1.len()
            );
            for (address, index) in &addresses {
                let omitted = fail_weight
                    || fail_segment
                        == Some(
                            searcher.segment_readers()[address.segment_ord as usize].segment_id(),
                        );
                assert_eq!(results[*index], if omitted { vec![] } else { vec!["body"] });
            }
        }
        // Exercise the public fallback's real field-probe weight failure too.
        let mut bad_fields = fields.clone();
        bad_fields.body = fields.path; // stored-only field, cannot build a weight
        let plan = plan("ordinary", 0.0, &["body", "title"], "any");
        let actual = batched_matched_fields(&searcher, &bad_fields, &plan, &selected).unwrap();
        assert!(actual.iter().all(|fields| fields == &["title"]));
    }
}
