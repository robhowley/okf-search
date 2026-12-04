//! Snapshot-bound indexed membership for selected-hit annotations.
//!
//! Build after commit/reload, or restore. A failed optional build must replace
//! the engine's previous view with `None`; callers then use the batched fallback.
//! This module deliberately uses the original annotation policy, not retrieval.

use std::collections::HashMap;

use levenshtein_automata::{DFA, Distance};
use tantivy::index::SegmentId;
use tantivy::query::{EnableScoring, Query};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocAddress, DocSet, Searcher, TERMINATED, TantivyError};

use super::{
    Candidate, EngineError, Fields, QueryPlan, SearchField, field_probe, fuzzy_builder,
    term_match_options,
};

const FIELD_COUNT: usize = SearchField::ALL.len();
type FieldTerms = [Vec<u32>; FIELD_COUNT];

struct SegmentTerms {
    id: SegmentId,
    delete_opstamp: Option<tantivy::Opstamp>,
    documents: Vec<FieldTerms>,
}

pub(super) struct ForwardFields {
    generation_id: u64,
    vocabulary: Vec<String>,
    segments: Vec<SegmentTerms>,
}

impl ForwardFields {
    pub(super) fn build(searcher: &Searcher, fields: &Fields) -> tantivy::Result<Self> {
        let mut interned: HashMap<String, u32> = HashMap::new();
        let mut segments = Vec::with_capacity(searcher.segment_readers().len());
        for reader in searcher.segment_readers() {
            // Include deleted slots: Basic postings retain native local DocIds.
            let mut documents: Vec<FieldTerms> = (0..reader.max_doc())
                .map(|_| std::array::from_fn(|_| Vec::new()))
                .collect();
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
                        let terms =
                            documents.get_mut(postings.doc() as usize).ok_or_else(|| {
                                TantivyError::InvalidArgument(
                                    "forward annotation posting exceeds segment max_doc".to_owned(),
                                )
                            })?;
                        terms[field_index(field)].push(id);
                        postings.advance();
                    }
                }
            }
            segments.push(SegmentTerms {
                id: reader.segment_id(),
                delete_opstamp: reader.delete_opstamp(),
                documents,
            });
        }
        // Move strings, retaining neither a second copy nor the build-time map.
        let mut vocabulary = vec![String::new(); interned.len()];
        for (text, id) in interned {
            vocabulary[id as usize] = text;
        }
        Ok(Self {
            generation_id: searcher.generation().generation_id(),
            vocabulary,
            segments,
        })
    }

    pub(super) fn matches_searcher(&self, searcher: &Searcher) -> bool {
        self.generation_id == searcher.generation().generation_id()
            && self.segments.len() == searcher.segment_readers().len()
            && self
                .segments
                .iter()
                .zip(searcher.segment_readers())
                .all(|(cached, reader)| {
                    cached.id == reader.segment_id()
                        && cached.delete_opstamp == reader.delete_opstamp()
                        && cached.documents.len() == reader.max_doc() as usize
                })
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
        // Unknown/rejected/accepted bytes belong to this call only. Never scan
        // the vocabulary or evaluate terms from unselected documents eagerly.
        let mut accepted = vec![0u8; self.vocabulary.len()];
        for (candidate, result) in candidates.iter().zip(&mut results) {
            let address = candidate.record.address;
            let fields =
                &self.segments[address.segment_ord as usize].documents[address.doc_id as usize];
            for field in &plan.options.fields {
                if fields[field_index(*field)].iter().any(|id| {
                    let index = *id as usize;
                    match accepted[index] {
                        1 => false,
                        2 => true,
                        _ => {
                            let token = &self.vocabulary[index];
                            #[cfg(test)]
                            tests::PREDICATE_VISITS.with(|visits| {
                                visits.borrow_mut().push(token.clone());
                            });
                            let matches = matchers.iter().any(|matcher| matcher.accepts(token));
                            accepted[index] = if matches { 2 } else { 1 };
                            matches
                        }
                    }
                }) {
                    result.push(field.name().to_owned());
                }
            }
        }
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
    use std::cell::RefCell;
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
        let view = ForwardFields::build(&searcher, &fields).unwrap();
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
        // One interned ID is shared across fields and segments, and repeats in
        // tags do not duplicate a (doc, field, term) membership.
        assert_eq!(
            view.vocabulary
                .iter()
                .filter(|term| *term == "retrieval")
                .count(),
            1
        );
        for segment in &view.segments {
            for document in &segment.documents {
                for terms in document {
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
        let view = ForwardFields::build(&searcher, &fields).unwrap();
        assert!(view.vocabulary.contains(&indexed));
        assert!(!view.vocabulary.contains(&rejected));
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
        let view = ForwardFields::build(&searcher, &fields).unwrap();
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
        PREDICATE_VISITS.with(|visits| visits.borrow_mut().clear());
        let second = plan("zzz", 0.0, &["title", "body"], "any");
        view.matched_fields(&searcher, &second, &repeated).unwrap();
        PREDICATE_VISITS.with(|visits| assert_eq!(*visits.borrow(), ["aaa", "zzz"]));
    }

    #[test]
    fn each_snapshot_guard_dimension_rejects_stale_data() {
        let (index, mut writer, fields) = fixture();
        for id in ["one", "two"] {
            add_document(&writer, &fields, &document(id, "needle")).unwrap();
            writer.commit().unwrap();
        }
        let reader: IndexReader = index.reader().unwrap();
        let searcher = reader.searcher();
        let selected = candidates(&searcher, &fields);
        let plan = plan("needle", 0.0, &["body"], "any");
        for dimension in ["generation", "count", "order", "id", "delete", "max_doc"] {
            let mut view = ForwardFields::build(&searcher, &fields).unwrap();
            match dimension {
                "generation" => view.generation_id = view.generation_id.wrapping_add(1),
                "count" => {
                    view.segments.pop();
                }
                "order" => view.segments.swap(0, 1),
                "id" => view.segments[0].id = SegmentId::generate_random(),
                "delete" => view.segments[1].delete_opstamp = Some(u64::MAX),
                "max_doc" => view.segments[1]
                    .documents
                    .push(std::array::from_fn(|_| Vec::new())),
                _ => unreachable!(),
            }
            assert!(!view.matches_searcher(&searcher), "{dimension}");
            assert!(matches!(
                view.matched_fields(&searcher, &plan, &selected),
                Err(EngineError::StoredInvariant(_))
            ));
            assert_eq!(
                batched_matched_fields(&searcher, &fields, &plan, &selected).unwrap(),
                vec![vec!["body"], vec!["body"]],
                "stale {dimension} has usable fallback",
            );
        }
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
        let old_view = ForwardFields::build(&old_searcher, &fields).unwrap();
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
        let replaced_view = ForwardFields::build(&replaced, &fields).unwrap();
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
        let removed_view = ForwardFields::build(&removed, &fields).unwrap();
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
        let reinserted_view = ForwardFields::build(&reinserted, &fields).unwrap();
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
        let merged_view = ForwardFields::build(&merged, &fields).unwrap();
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
        let view = ForwardFields::build(&searcher, &fields).unwrap();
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
        let view = ForwardFields::build(&empty, &fields).unwrap();
        assert!(view.vocabulary.is_empty());
        let nonempty_plan = plan("needle", 0.2, &["body"], "any");
        assert_parity(&view, &empty, &fields, &nonempty_plan, &[]);
        add_document(&writer, &fields, &document("one", "needle")).unwrap();
        writer.commit().unwrap();
        reader.reload().unwrap();
        let searcher = reader.searcher();
        let view = ForwardFields::build(&searcher, &fields).unwrap();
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
        let error = ForwardFields::build(&searcher, &bad_fields).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("invalid UTF-8 indexed annotation term")
        );
        let mut optional_view = ForwardFields::build(&searcher, &fields).ok();
        assert!(optional_view.is_some());
        // Integration must assign the entire result, not retain the old value.
        optional_view = ForwardFields::build(&searcher, &bad_fields).ok();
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
        optional_view = ForwardFields::build(&searcher, &fields).ok();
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
