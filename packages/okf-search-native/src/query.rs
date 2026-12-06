//! Fixed I15 retrieval. Original analyzed terms remain in QueryPlan for annotations.
use super::{Fields, QueryPlan, SearchField, build_filter_query, fuzzy_builder};
use levenshtein_automata::{DFA, Distance, LevenshteinAutomatonBuilder};
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, OnceLock};
use tantivy::query::{
    AutomatonWeight, Bm25StatisticsProvider, BooleanQuery, BoostQuery, ConstScoreQuery,
    DisjunctionMaxQuery, EmptyScorer, EnableScoring, Explanation, Occur, Query, Scorer, TermQuery,
    Weight, intersect_scorers,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError, Term};
use tantivy_fst::Automaton;

const STOPWORDS: [&str; 47] = [
    "a", "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "could", "did", "do",
    "does", "for", "from", "had", "has", "have", "how", "in", "into", "is", "it", "its", "of",
    "on", "or", "our", "that", "the", "their", "these", "this", "to", "was", "were", "what",
    "when", "where", "which", "who", "why", "will", "with", "would",
];

fn retrieval_terms(terms: &[String]) -> Vec<&str> {
    let retained: Vec<_> = terms
        .iter()
        .map(String::as_str)
        .filter(|term| !STOPWORDS.contains(term))
        .collect();
    if retained.is_empty() {
        terms.iter().map(String::as_str).collect()
    } else {
        retained
    }
}

fn fuzzy_radius(text: &str, ratio: f64) -> u8 {
    let len = text.chars().count();
    if len < 3 || ratio == 0.0 {
        0
    } else {
        ((len as f64 * ratio).floor() as u8).clamp(1, 2)
    }
}

fn field_boost(plan: &QueryPlan, field: SearchField) -> Score {
    let multiplier = match field {
        SearchField::Resource | SearchField::Tags | SearchField::Sources => 0.5,
        SearchField::Heading | SearchField::Description => 1.25,
        SearchField::Body => 2.0,
        SearchField::Title | SearchField::Type => 1.0,
    };
    plan.options.boosts[&field] * multiplier
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct DfaKey {
    text: String,
    radius: u8,
    prefix: bool,
}

struct NativeDfa(DFA);

impl fmt::Debug for NativeDfa {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("NativeLevenshteinDfa")
    }
}

impl Automaton for NativeDfa {
    type State = u32;

    fn start(&self) -> Self::State {
        self.0.initial_state()
    }
    fn is_match(&self, state: &Self::State) -> bool {
        matches!(self.0.distance(*state), Distance::Exact(_))
    }
    fn can_match(&self, state: &Self::State) -> bool {
        *state != levenshtein_automata::SINK_STATE
    }
    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        self.0.transition(*state, byte)
    }
}

type DfaCache = HashMap<DfaKey, Arc<NativeDfa>>;

fn query_dfa(text: &str, radius: u8, prefix: bool, cache: &mut DfaCache) -> Arc<NativeDfa> {
    let key = DfaKey {
        text: text.to_owned(),
        radius,
        prefix,
    };
    cache
        .entry(key)
        .or_insert_with_key(|key| {
            static ZERO_BUILDER: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();
            let builder = if radius == 0 {
                ZERO_BUILDER.get_or_init(|| LevenshteinAutomatonBuilder::new(0, true))
            } else {
                fuzzy_builder(radius)
            };
            Arc::new(NativeDfa(if key.prefix {
                builder.build_prefix_dfa(&key.text)
            } else {
                builder.build_dfa(&key.text)
            }))
        })
        .clone()
}

#[derive(Clone, Debug)]
struct ExpandedBm25Query {
    field: Field,
    automaton: Arc<NativeDfa>,
}

/// Override only this field/family's DF. Native document/token counts, TF and
/// quantized field norms still belong to Tantivy, including retained deletes.
struct BlendedStatistics<'a> {
    base: &'a dyn Bm25StatisticsProvider,
    field: Field,
    document_frequency: u64,
}

impl Bm25StatisticsProvider for BlendedStatistics<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        self.base.total_num_tokens(field)
    }
    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.base.total_num_docs()
    }
    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        if term.field() == self.field {
            Ok(self.document_frequency)
        } else {
            self.base.doc_freq(term)
        }
    }
}

impl Query for ExpandedBm25Query {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled {
            statistics_provider,
            searcher,
        } = scoring
        else {
            return Ok(Box::new(AutomatonWeight::<NativeDfa>::new(
                self.field,
                self.automaton.clone(),
            )));
        };
        let mut words = BTreeSet::new();
        for reader in searcher.segment_readers() {
            let inverted = reader.inverted_index(self.field)?;
            let mut stream = inverted
                .terms()
                .search(self.automaton.as_ref())
                .into_stream()?;
            while stream.advance() {
                let word = std::str::from_utf8(stream.key()).map_err(|error| {
                    TantivyError::InvalidArgument(format!("invalid text term: {error}"))
                })?;
                words.insert(word.to_owned());
            }
        }
        let terms: Vec<_> = words
            .into_iter()
            .map(|word| Term::from_field_text(self.field, &word))
            .collect();
        let mut document_frequency = 0;
        for term in &terms {
            document_frequency = document_frequency.max(statistics_provider.doc_freq(term)?);
        }
        let queries = terms
            .into_iter()
            .map(|term| {
                Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)) as Box<dyn Query>
            })
            .collect();
        let statistics = BlendedStatistics {
            base: statistics_provider,
            field: self.field,
            document_frequency,
        };
        BooleanQuery::union(queries).weight(EnableScoring::enabled_from_statistics_provider(
            &statistics,
            searcher,
        ))
    }
}

fn field_term_query(
    plan: &QueryPlan,
    fields: &Fields,
    field: SearchField,
    text: &str,
    final_term: bool,
    cache: &mut DfaCache,
) -> Box<dyn Query> {
    let native_field = fields.searchable(field);
    let mut alternatives: Vec<Box<dyn Query>> = vec![Box::new(TermQuery::new(
        Term::from_field_text(native_field, text),
        IndexRecordOption::WithFreqs,
    ))];
    let radius = fuzzy_radius(text, plan.options.fuzzy_ratio);
    if radius > 0 {
        alternatives.push(Box::new(BoostQuery::new(
            Box::new(ExpandedBm25Query {
                field: native_field,
                automaton: query_dfa(text, radius, false, cache),
            }),
            0.35,
        )));
    }
    if final_term && text.chars().count() >= 3 {
        alternatives.push(Box::new(BoostQuery::new(
            Box::new(ExpandedBm25Query {
                field: native_field,
                automaton: query_dfa(text, 0, true, cache),
            }),
            0.15,
        )));
    }
    let query = if alternatives.len() == 1 {
        alternatives.pop().expect("exact query")
    } else {
        Box::new(DisjunctionMaxQuery::new(alternatives)) as Box<dyn Query>
    };
    Box::new(BoostQuery::new(query, field_boost(plan, field)))
}

fn occurrence_queries(plan: &QueryPlan, fields: &Fields) -> Vec<Box<dyn Query>> {
    let terms = retrieval_terms(&plan.terms);
    let mut cache = DfaCache::new();
    terms
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let queries = plan
                .options
                .fields
                .iter()
                .map(|field| {
                    field_term_query(
                        plan,
                        fields,
                        *field,
                        text,
                        index + 1 == terms.len(),
                        &mut cache,
                    )
                })
                .collect();
            Box::new(DisjunctionMaxQuery::with_tie_breaker(queries, 0.20)) as Box<dyn Query>
        })
        .collect()
}

/// Integrator entrypoint: takes the unchanged analyzed QueryPlan and schema Fields,
/// returns fixed I15 text plus the existing zero-score metadata constraints.
/// Public option validation stays with the caller, before this function.
pub(super) fn build_query(plan: &QueryPlan, fields: &Fields) -> Option<Box<dyn Query>> {
    if plan.terms.is_empty() || plan.options.limit == 0 {
        return None;
    }
    let terms = occurrence_queries(plan, fields);
    let text: Box<dyn Query> = if terms.len() >= 2 {
        Box::new(FusedCoverageQuery::new(terms, plan.options.match_all))
    } else if plan.options.match_all {
        // Do not unwrap singleton Booleans. Pinned DisMax pruning differs at root.
        Box::new(BooleanQuery::intersection(terms))
    } else {
        Box::new(BooleanQuery::union(terms))
    };
    Some(
        if let Some(filter) =
            build_filter_query(&plan.options.where_filter, fields, plan.options.as_of_epoch)
        {
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, text),
                (Occur::Must, Box::new(ConstScoreQuery::new(filter, 0.0))),
            ]))
        } else {
            text
        },
    )
}

#[derive(Debug)]
struct FusedCoverageQuery {
    terms: Vec<Box<dyn Query>>,
    match_all: bool,
}

impl FusedCoverageQuery {
    fn new(terms: Vec<Box<dyn Query>>, match_all: bool) -> Self {
        assert!(terms.len() >= 2, "coverage needs at least two occurrences");
        Self { terms, match_all }
    }
}

impl Clone for FusedCoverageQuery {
    fn clone(&self) -> Self {
        Self::new(
            self.terms.iter().map(|query| query.box_clone()).collect(),
            self.match_all,
        )
    }
}

impl Query for FusedCoverageQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(FusedCoverageWeight {
            terms: self
                .terms
                .iter()
                .map(|query| query.weight(scoring))
                .collect::<tantivy::Result<_>>()?,
            match_all: self.match_all,
            scoring: scoring.is_scoring_enabled(),
        }))
    }
    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for query in &self.terms {
            query.query_terms(visitor);
        }
    }
}

struct FusedCoverageWeight {
    terms: Vec<Box<dyn Weight>>,
    match_all: bool,
    scoring: bool,
}

impl Weight for FusedCoverageWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let scorers: Vec<_> = self
            .terms
            .iter()
            .map(|weight| weight.scorer(reader, boost))
            .collect::<tantivy::Result<_>>()?;
        if self.match_all {
            let inner = if scorers.iter().any(|scorer| scorer.doc() == TERMINATED) {
                Box::new(EmptyScorer) as Box<dyn Scorer>
            } else {
                let children = scorers
                    .into_iter()
                    .map(|inner| {
                        Box::new(CoverageChild {
                            doc: inner.doc(),
                            inner,
                            scoring: self.scoring,
                        }) as Box<dyn Scorer>
                    })
                    .collect();
                intersect_scorers(children, reader.max_doc())
            };
            return Ok(Box::new(CoverageIntersection {
                inner,
                scoring: self.scoring,
                score: None,
            }));
        }
        Ok(Box::new(CoverageUnion::new(
            scorers,
            reader.max_doc(),
            self.scoring,
        )))
    }
    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if doc == TERMINATED || scorer.doc() > doc || scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!(
                "document {doc} does not match"
            )));
        }
        Ok(Explanation::new(
            "Native term scores plus full query-occurrence coverage",
            scorer.score(),
        ))
    }
}

/// An occurrence may contain nested buffered unions. Seeking them past windows
/// can change exhaustion order and f32 sums. Preserve their advance history when
/// scoring, but let unscored children skip. Termination never drains unused tails.
struct CoverageChild {
    inner: Box<dyn Scorer>,
    doc: DocId,
    scoring: bool,
}

impl DocSet for CoverageChild {
    fn advance(&mut self) -> DocId {
        if self.doc != TERMINATED {
            self.doc = self.inner.advance();
        }
        self.doc
    }
    fn seek(&mut self, target: DocId) -> DocId {
        if target == TERMINATED {
            self.doc = TERMINATED;
        } else if self.doc < target {
            if self.scoring {
                while self.doc < target {
                    self.advance();
                }
            } else {
                self.doc = self.inner.seek(target);
            }
        }
        self.doc
    }
    fn doc(&self) -> DocId {
        self.doc
    }
    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }
    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

impl Scorer for CoverageChild {
    fn score(&mut self) -> Score {
        self.inner.score()
    }
}

struct CoverageIntersection {
    inner: Box<dyn Scorer>,
    scoring: bool,
    score: Option<Score>,
}

impl DocSet for CoverageIntersection {
    fn advance(&mut self) -> DocId {
        if self.doc() != TERMINATED {
            self.score = None;
            self.inner.advance();
        }
        self.doc()
    }
    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc() < target {
            self.score = None;
            self.inner.seek(target);
        }
        self.doc()
    }
    fn doc(&self) -> DocId {
        self.inner.doc()
    }
    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }
    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

impl Scorer for CoverageIntersection {
    fn score(&mut self) -> Score {
        if self.doc() == TERMINATED {
            return 0.0;
        }
        if !self.scoring {
            return 1.0;
        }
        *self.score.get_or_insert_with(|| {
            // Native Intersection owns cost ordering and first + second + sum(rest).
            let intersection = self.inner.score();
            intersection + intersection
        })
    }
}

const COVERAGE_WINDOW: DocId = 4096;

struct CoverageUnion {
    scorers: Vec<Box<dyn Scorer>>,
    active: Vec<usize>,
    intersection_order: Vec<usize>,
    sums: Vec<Score>,
    coverage: Vec<usize>,
    per_term: Vec<Vec<Score>>,
    max_doc: DocId,
    window_start: DocId,
    window_len: usize,
    cursor: usize,
    cost: u64,
}

impl CoverageUnion {
    fn new(scorers: Vec<Box<dyn Scorer>>, max_doc: DocId, scoring: bool) -> Self {
        let term_count = scorers.len();
        let window_capacity = max_doc.min(COVERAGE_WINDOW) as usize;
        let mut intersection_order: Vec<_> = (0..term_count).collect();
        intersection_order.sort_by_key(|index| scorers[*index].cost());
        let cost = scorers.iter().map(|scorer| scorer.cost()).sum();
        let active = (0..term_count)
            .filter(|index| scorers[*index].doc() != TERMINATED)
            .collect();
        let mut union = Self {
            scorers,
            active,
            intersection_order,
            sums: vec![0.0; window_capacity],
            coverage: vec![0; window_capacity],
            per_term: if scoring {
                vec![vec![0.0; window_capacity]; term_count]
            } else {
                Vec::new()
            },
            max_doc,
            window_start: 0,
            window_len: 0,
            cursor: 0,
            cost,
        };
        union.refill();
        union
    }

    fn refill(&mut self) {
        self.cursor = 0;
        self.window_len = 0;
        let Some(minimum) = self
            .active
            .iter()
            .map(|index| self.scorers[*index].doc())
            .min()
        else {
            return;
        };
        self.window_start = minimum;
        let horizon = minimum.saturating_add(COVERAGE_WINDOW);
        self.window_len = (self.max_doc.min(horizon) - minimum) as usize;
        self.sums[..self.window_len].fill(0.0);
        self.coverage[..self.window_len].fill(0);
        // Match pinned BufferedUnion's windows and active-child order, including
        // swap_remove after exhaustion. Reordering changes f32 addition.
        let mut position = 0;
        while position < self.active.len() {
            let term = self.active[position];
            let scorer = &mut self.scorers[term];
            while scorer.doc() < horizon && scorer.doc() != TERMINATED {
                let offset = (scorer.doc() - minimum) as usize;
                self.coverage[offset] += 1;
                if !self.per_term.is_empty() {
                    let score = scorer.score();
                    self.sums[offset] += score;
                    self.per_term[term][offset] = score;
                }
                scorer.advance();
            }
            if scorer.doc() == TERMINATED {
                self.active.swap_remove(position);
            } else {
                position += 1;
            }
        }
    }
}

impl DocSet for CoverageUnion {
    fn advance(&mut self) -> DocId {
        if self.doc() == TERMINATED {
            return TERMINATED;
        }
        self.cursor += 1;
        while self.cursor < self.window_len && self.coverage[self.cursor] == 0 {
            self.cursor += 1;
        }
        if self.cursor == self.window_len {
            self.refill();
        }
        self.doc()
    }
    fn seek(&mut self, target: DocId) -> DocId {
        if target == TERMINATED {
            self.active.clear();
            self.window_len = 0;
            self.cursor = 0;
        }
        while self.doc() < target {
            let offset = (target - self.window_start) as usize;
            if offset < self.window_len {
                self.cursor = offset;
                if self.coverage[offset] == 0 {
                    self.advance();
                }
                break;
            }
            // Do not skip intervening windows, even under a selective filter:
            // both outer exhaustion order and nested child sums depend on them.
            self.refill();
        }
        self.doc()
    }
    fn doc(&self) -> DocId {
        if self.cursor < self.window_len {
            self.window_start + self.cursor as DocId
        } else {
            TERMINATED
        }
    }
    fn size_hint(&self) -> u32 {
        self.max_doc
    }
    fn cost(&self) -> u64 {
        self.cost
    }
}

impl Scorer for CoverageUnion {
    fn score(&mut self) -> Score {
        if self.doc() == TERMINATED {
            return 0.0;
        }
        if self.per_term.is_empty() {
            return 1.0;
        }
        let intersection = if self.coverage[self.cursor] == self.scorers.len() {
            // Every occurrence wrote this slot in this window, so stale per-term
            // slots need no clearing. Keep native Intersection's cost-order sum.
            self.per_term[self.intersection_order[0]][self.cursor]
                + self.per_term[self.intersection_order[1]][self.cursor]
                + self.intersection_order[2..]
                    .iter()
                    .map(|index| self.per_term[*index][self.cursor])
                    .sum::<Score>()
        } else {
            0.0
        };
        self.sums[self.cursor] + intersection
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ResolvedOptions, ResolvedWhere, TOKENIZER, analyzer, schema, tokenize};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tantivy::collector::{Count, TopDocs};
    use tantivy::schema::TantivyDocument;
    use tantivy::{DocAddress, Index, IndexReader, IndexWriter, ReloadPolicy, Searcher};

    struct Fixture {
        _index: Index,
        writer: IndexWriter,
        reader: IndexReader,
        fields: Fields,
    }

    // Each batch becomes its own physical segment. No merges or external files.
    fn fixture(batches: &[&[(&str, &str, &str)]]) -> Fixture {
        fixture_with_types(batches, &["Note"])
    }

    // Repeat each text row for every type, so filtering rejects actual text hits.
    fn fixture_with_types(batches: &[&[(&str, &str, &str)]], types: &[&str]) -> Fixture {
        let (schema, fields) = schema();
        let index = Index::create_in_ram(schema);
        index.tokenizers().register(TOKENIZER, analyzer());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        let mut id = 0;
        for batch in batches {
            for (title, body, description) in *batch {
                for doc_type in types {
                    let mut doc = TantivyDocument::default();
                    // Rows are sections of one logical parent, not independent parents.
                    doc.add_text(fields.document_id, "parent");
                    doc.add_text(fields.section_id, id.to_string());
                    doc.add_text(fields.title, title);
                    doc.add_text(fields.body, body);
                    doc.add_text(fields.description, description);
                    doc.add_text(fields.type_exact, doc_type);
                    writer.add_document(doc).unwrap();
                    id += 1;
                }
            }
            writer.commit().unwrap();
        }
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        Fixture {
            _index: index,
            writer,
            reader,
            fields,
        }
    }

    fn plan(text: &str, fuzzy: f64, match_all: bool) -> QueryPlan {
        QueryPlan {
            terms: tokenize(text),
            options: ResolvedOptions {
                limit: 100,
                snippet_length: 240,
                where_filter: ResolvedWhere::default(),
                as_of_epoch: 0,
                match_all,
                fields: SearchField::ALL.to_vec(),
                boosts: SearchField::ALL
                    .into_iter()
                    .map(|field| (field, field.baseline_boost()))
                    .collect(),
                fuzzy_ratio: fuzzy,
            },
        }
    }

    fn term(field: Field, word: &str) -> Box<dyn Query> {
        Box::new(TermQuery::new(
            Term::from_field_text(field, word),
            IndexRecordOption::WithFreqs,
        ))
    }

    fn expansion(field: Field, word: &str, radius: u8, prefix: bool) -> ExpandedBm25Query {
        ExpandedBm25Query {
            field,
            automaton: query_dfa(word, radius, prefix, &mut DfaCache::new()),
        }
    }

    fn top(searcher: &Searcher, query: &dyn Query) -> Vec<(Score, DocAddress)> {
        searcher
            .search(
                query,
                &TopDocs::with_limit(searcher.num_docs().max(1) as usize).order_by_score(),
            )
            .unwrap()
    }

    fn ids(hits: &[(Score, DocAddress)]) -> BTreeSet<DocAddress> {
        hits.iter().map(|(_, address)| *address).collect()
    }

    fn unscored_ids(searcher: &Searcher, query: &dyn Query) -> BTreeSet<DocAddress> {
        let weight = query
            .weight(EnableScoring::disabled_from_searcher(searcher))
            .unwrap();
        let mut ids = BTreeSet::new();
        for (ordinal, reader) in searcher.segment_readers().iter().enumerate() {
            let mut scorer = weight.scorer(reader, 1.0).unwrap();
            while scorer.doc() != TERMINATED {
                ids.insert(DocAddress::new(ordinal as u32, scorer.doc()));
                scorer.advance();
            }
        }
        ids
    }

    fn assert_near(actual: &[(Score, DocAddress)], expected: &[(Score, DocAddress)]) {
        // Tolerance must never hide a reordered hit, including near ties.
        assert_eq!(
            actual.iter().map(|(_, a)| a).collect::<Vec<_>>(),
            expected.iter().map(|(_, a)| a).collect::<Vec<_>>()
        );
        for ((actual, _), (expected, _)) in actual.iter().zip(expected) {
            assert!(actual.is_finite() && expected.is_finite());
            assert!(
                (actual - expected).abs() <= 2e-6 + 2e-6 * expected.abs(),
                "actual {actual}, expected {expected}"
            );
        }
    }

    // Oracle is test-only, with the frozen native Must(base) + Should(Boost(AND,1))
    // shape. Production never constructs each occurrence twice.
    fn native_coverage(terms: &[Box<dyn Query>], match_all: bool) -> Box<dyn Query> {
        let clones = || terms.iter().map(|query| query.box_clone()).collect();
        let base = if match_all {
            BooleanQuery::intersection(clones())
        } else {
            BooleanQuery::union(clones())
        };
        if terms.len() == 1 {
            return Box::new(base);
        }
        Box::new(BooleanQuery::new(vec![
            (Occur::Must, Box::new(base)),
            (
                Occur::Should,
                Box::new(BoostQuery::new(
                    Box::new(BooleanQuery::intersection(clones())),
                    1.0,
                )),
            ),
        ]))
    }

    fn native_query(plan: &QueryPlan, fields: &Fields) -> Box<dyn Query> {
        let text = native_coverage(&occurrence_queries(plan, fields), plan.options.match_all);
        if let Some(filter) =
            build_filter_query(&plan.options.where_filter, fields, plan.options.as_of_epoch)
        {
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, text),
                (Occur::Must, Box::new(ConstScoreQuery::new(filter, 0.0))),
            ]))
        } else {
            text
        }
    }

    #[test]
    fn retained_occurrences_keep_order_duplicates_and_original_annotation_terms() {
        let value = plan("the bike bike and road the", 0.2, false);
        let original = value.terms.clone();
        assert_eq!(retrieval_terms(&value.terms), ["bike", "bike", "road"]);
        assert_eq!(value.terms, original);
        assert_eq!(
            retrieval_terms(&plan("and the of and", 0.0, false).terms),
            ["and", "the", "of", "and"]
        );
        assert!(retrieval_terms(&[]).is_empty());
        assert_eq!(STOPWORDS.iter().copied().collect::<BTreeSet<_>>().len(), 47);
        for word in STOPWORDS {
            assert_eq!(
                retrieval_terms(&[word.to_owned(), "bike".to_owned()]),
                ["bike"]
            );
        }
    }

    #[test]
    fn radius_uses_scalar_length_floor_minimum_one_and_two_edit_cap() {
        for (text, expected) in [
            ("x", 0),
            ("ev", 0),
            ("abc", 1),
            ("rexxieval", 1),
            ("abcdefghij", 2),
            ("éé", 0),
            ("ééé", 1),
        ] {
            assert_eq!(fuzzy_radius(text, 0.2), expected, "{text}");
            assert_eq!(fuzzy_radius(text, 0.0), 0);
        }
        for text in ["abc", "rexxieval", "abcdefghij", "ééé"] {
            assert_eq!(fuzzy_radius(text, f64::MIN_POSITIVE), 1);
            assert_eq!(fuzzy_radius(text, 1.0), 2);
        }
    }

    fn accepts(dfa: &NativeDfa, text: &str) -> bool {
        let state = text
            .bytes()
            .fold(dfa.start(), |state, byte| dfa.accept(&state, byte));
        dfa.is_match(&state)
    }

    #[test]
    fn dfa_cache_reuses_keys_and_expanded_query_clones_share_automata() {
        let mut cache = DfaCache::new();
        let whole = query_dfa("bicycle", 1, false, &mut cache);
        assert!(Arc::ptr_eq(
            &whole,
            &query_dfa("bicycle", 1, false, &mut cache)
        ));
        let prefix = query_dfa("bicycle", 0, true, &mut cache);
        assert!(!Arc::ptr_eq(&whole, &prefix));
        assert!(
            accepts(&whole, "bicylce"),
            "adjacent transposition costs one"
        );
        assert!(!accepts(&whole, "bicyclist"));
        assert!(accepts(&prefix, "bicycles"));
        assert!(!accepts(&prefix, "bicylces"), "prefix must not be fuzzy");
        let sink = whole.0.transition(levenshtein_automata::SINK_STATE, b'x');
        assert!(!whole.can_match(&sink));
        let query = ExpandedBm25Query {
            field: schema().1.body,
            automaton: whole.clone(),
        };
        let cloned = (&query as &dyn Query).box_clone();
        let cloned = cloned.downcast_ref::<ExpandedBm25Query>().unwrap();
        assert!(Arc::ptr_eq(&query.automaton, &cloned.automaton));
        assert_eq!(cache.len(), 2, "one DFA per cache key");
        assert!(!Arc::ptr_eq(
            &whole,
            &query_dfa("bicycle", 1, false, &mut DfaCache::new())
        ));
        let unicode = query_dfa("café", 1, false, &mut cache);
        assert!(accepts(&unicode, "cafe"));
        assert!(accepts(&unicode, "caéf"));
    }

    fn family_fixture() -> Fixture {
        fixture(&[
            &[
                ("bike", "bike bike buke", "bike"),
                ("buke", "bikes", "bike"),
                ("bikes", "bike", "plain"),
                ("plain", "road", "plain"),
            ],
            &[
                ("buke", "bike buke", "bike"),
                ("buke", "buke", "bike"),
                ("buke", "biker", "plain"),
                ("buke", "plain", "bike"),
                ("buke", "buke", "plain"),
            ],
        ])
    }

    // An independent explicit-term provider for native BM25 oracle weights.
    struct ExplicitStatistics<'a> {
        base: &'a dyn Bm25StatisticsProvider,
        frequencies: HashMap<Term, u64>,
    }
    impl Bm25StatisticsProvider for ExplicitStatistics<'_> {
        fn total_num_docs(&self) -> tantivy::Result<u64> {
            self.base.total_num_docs()
        }
        fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
            self.base.total_num_tokens(field)
        }
        fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
            self.frequencies
                .get(term)
                .copied()
                .map_or_else(|| self.base.doc_freq(term), Ok)
        }
    }

    fn explicit_family(
        searcher: &Searcher,
        field: Field,
        words: &[&str],
        df: u64,
    ) -> Vec<(Score, DocAddress)> {
        let frequencies = words
            .iter()
            .map(|word| (Term::from_field_text(field, word), df))
            .collect();
        let statistics = ExplicitStatistics {
            base: searcher,
            frequencies,
        };
        let union = BooleanQuery::union(words.iter().map(|word| term(field, word)).collect());
        searcher
            .search_with_statistics_provider(
                &union,
                &TopDocs::with_limit(searcher.num_docs() as usize).order_by_score(),
                &statistics,
            )
            .unwrap()
    }

    #[test]
    fn expansions_use_full_searcher_max_df_per_family_and_field_and_sum_spellings() {
        let fixture = family_fixture();
        let searcher = fixture.reader.searcher();
        let fields = &fixture.fields;
        assert_eq!(searcher.segment_readers().len(), 2);
        assert_eq!(
            searcher
                .doc_freq(&Term::from_field_text(fields.body, "bike"))
                .unwrap(),
            3
        );
        assert_eq!(
            searcher
                .doc_freq(&Term::from_field_text(fields.body, "buke"))
                .unwrap(),
            4
        );
        assert_eq!(
            searcher
                .doc_freq(&Term::from_field_text(fields.title, "buke"))
                .unwrap(),
            6
        );
        for (field, prefix, words, df) in [
            (
                fields.body,
                false,
                vec!["bike", "biker", "bikes", "buke"],
                4,
            ),
            (fields.body, true, vec!["bike", "biker", "bikes"], 3),
            (fields.title, false, vec!["bike", "bikes", "buke"], 6),
            (fields.title, true, vec!["bike", "bikes"], 1),
        ] {
            let query = expansion(field, "bike", if prefix { 0 } else { 1 }, prefix);
            let actual = top(&searcher, &query);
            assert_eq!(actual, explicit_family(&searcher, field, &words, df));
            // Disabled scoring uses the automaton membership path, not an empty union.
            assert_eq!(searcher.search(&query, &Count).unwrap(), actual.len());
            assert_eq!(unscored_ids(&searcher, &query), ids(&actual));
            let native = if prefix {
                tantivy::query::FuzzyTermQuery::new_prefix(
                    Term::from_field_text(field, "bike"),
                    0,
                    true,
                )
            } else {
                tantivy::query::FuzzyTermQuery::new(Term::from_field_text(field, "bike"), 1, true)
            };
            assert_eq!(ids(&actual), ids(&top(&searcher, &native)));
        }
        let query = expansion(fields.body, "bike", 1, false);
        let actual = top(&searcher, &query);
        let address = actual
            .iter()
            .find(|(_, a)| {
                a.doc_id == 0
                    && a.segment_ord
                        == searcher
                            .segment_readers()
                            .iter()
                            .position(|r| r.max_doc() == 4)
                            .unwrap() as u32
            })
            .unwrap()
            .1;
        let stats = ExplicitStatistics {
            base: &searcher,
            frequencies: ["bike", "biker", "bikes", "buke"]
                .into_iter()
                .map(|word| (Term::from_field_text(fields.body, word), 4))
                .collect(),
        };
        let scores: Vec<_> = ["bike", "buke"]
            .into_iter()
            .map(|word| {
                searcher
                    .search_with_statistics_provider(
                        term(fields.body, word).as_ref(),
                        &TopDocs::with_limit(20).order_by_score(),
                        &stats,
                    )
                    .unwrap()
                    .into_iter()
                    .find(|(_, a)| *a == address)
                    .unwrap()
                    .0
            })
            .collect();
        let sum = actual.iter().find(|(_, a)| *a == address).unwrap().0;
        assert_eq!(
            sum,
            scores[0] + scores[1],
            "accepted spellings sum, not max"
        );
        assert!(sum > scores[0].max(scores[1]));
        let empty = expansion(fields.body, "zzzzzzzz", 1, false);
        assert!(top(&searcher, &empty).is_empty());
        assert_eq!(searcher.search(&empty, &Count).unwrap(), 0);
        assert!(unscored_ids(&searcher, &empty).is_empty());
    }

    struct AlteredTotals<'a>(&'a dyn Bm25StatisticsProvider);
    impl Bm25StatisticsProvider for AlteredTotals<'_> {
        fn total_num_docs(&self) -> tantivy::Result<u64> {
            Ok(self.0.total_num_docs()? + 20)
        }
        fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
            Ok(self.0.total_num_tokens(field)? * 3 + 7)
        }
        fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
            self.0.doc_freq(term)
        }
    }

    #[test]
    fn scoped_statistics_delegate_other_fields_counts_and_custom_provider() {
        let fixture = family_fixture();
        let searcher = fixture.reader.searcher();
        let fields = &fixture.fields;
        let custom = ExplicitStatistics {
            base: &searcher,
            frequencies: [
                (Term::from_field_text(fields.title, "bike"), 7),
                (Term::from_field_text(fields.body, "bike"), 8),
                (Term::from_field_text(fields.body, "buke"), 5),
            ]
            .into_iter()
            .collect(),
        };
        let scoped = BlendedStatistics {
            base: &custom,
            field: fields.body,
            document_frequency: 8,
        };
        assert_eq!(
            scoped.total_num_docs().unwrap(),
            Bm25StatisticsProvider::total_num_docs(&searcher).unwrap()
        );
        for field in [fields.body, fields.title] {
            assert_eq!(
                scoped.total_num_tokens(field).unwrap(),
                custom.total_num_tokens(field).unwrap()
            );
        }
        assert_eq!(
            scoped
                .doc_freq(&Term::from_field_text(fields.title, "bike"))
                .unwrap(),
            7
        );
        assert_eq!(
            scoped
                .doc_freq(&Term::from_field_text(fields.body, "buke"))
                .unwrap(),
            8
        );
        let query = expansion(fields.body, "bike", 1, false);
        let collector = TopDocs::with_limit(20).order_by_score();
        let actual = searcher
            .search_with_statistics_provider(&query, &collector, &custom)
            .unwrap();
        let expected = BooleanQuery::union(
            ["bike", "biker", "bikes", "buke"]
                .into_iter()
                .map(|word| term(fields.body, word))
                .collect(),
        );
        let expected_stats = ExplicitStatistics {
            base: &searcher,
            frequencies: ["bike", "biker", "bikes", "buke"]
                .into_iter()
                .map(|word| (Term::from_field_text(fields.body, word), 8))
                .collect(),
        };
        assert_eq!(
            actual,
            searcher
                .search_with_statistics_provider(&expected, &collector, &expected_stats)
                .unwrap()
        );
        assert_ne!(
            actual,
            top(&searcher, &query),
            "expansion honors the incoming provider"
        );
        let altered = AlteredTotals(&custom);
        let scoped = BlendedStatistics {
            base: &altered,
            field: fields.body,
            document_frequency: 8,
        };
        assert_eq!(scoped.total_num_docs().unwrap(), 29);
        for field in [fields.body, fields.title] {
            assert_eq!(
                scoped.total_num_tokens(field).unwrap(),
                custom.total_num_tokens(field).unwrap() * 3 + 7
            );
        }
        let expected_stats = ExplicitStatistics {
            base: &altered,
            frequencies: ["bike", "biker", "bikes", "buke"]
                .into_iter()
                .map(|word| (Term::from_field_text(fields.body, word), 8))
                .collect(),
        };
        let altered_actual = searcher
            .search_with_statistics_provider(&query, &collector, &altered)
            .unwrap();
        assert_eq!(
            altered_actual,
            searcher
                .search_with_statistics_provider(&expected, &collector, &expected_stats)
                .unwrap()
        );
        assert_ne!(
            altered_actual, actual,
            "native BM25 consumes delegated document/token counts"
        );
    }

    // Independent explicit native union, with no automaton or production DF adapter.
    // Its scoped provider lets the oracle compose different family maxima together.
    #[derive(Clone, Debug)]
    struct OracleFamily {
        field: Field,
        words: Vec<&'static str>,
        df: u64,
    }
    impl Query for OracleFamily {
        fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
            let union = BooleanQuery::union(
                self.words
                    .iter()
                    .map(|word| term(self.field, word))
                    .collect(),
            );
            if let EnableScoring::Enabled {
                statistics_provider,
                searcher,
            } = scoring
            {
                let statistics = ExplicitStatistics {
                    base: statistics_provider,
                    frequencies: self
                        .words
                        .iter()
                        .map(|word| (Term::from_field_text(self.field, word), self.df))
                        .collect(),
                };
                union.weight(EnableScoring::enabled_from_statistics_provider(
                    &statistics,
                    searcher,
                ))
            } else {
                union.weight(scoring)
            }
        }
    }

    #[test]
    fn composed_exact_fuzzy_prefix_families_keep_separate_statistics_and_native_boosts() {
        let fixture = family_fixture();
        let searcher = fixture.reader.searcher();
        let fields = &fixture.fields;
        let mut value = plan("bike", 0.2, false);
        value.options.fields = vec![SearchField::Body, SearchField::Title];
        value.options.boosts.insert(SearchField::Body, 3.7);
        let mut expected_fields: Vec<Box<dyn Query>> = Vec::new();
        for (field, whole_words, whole_df, prefix_words, prefix_df, boost) in [
            (
                fields.body,
                vec!["bike", "biker", "bikes", "buke"],
                4,
                vec!["bike", "biker", "bikes"],
                3,
                3.7 * 2.0,
            ),
            (
                fields.title,
                vec!["bike", "bikes", "buke"],
                6,
                vec!["bike", "bikes"],
                1,
                5.0,
            ),
        ] {
            expected_fields.push(Box::new(BoostQuery::new(
                Box::new(DisjunctionMaxQuery::new(vec![
                    term(field, "bike"),
                    Box::new(BoostQuery::new(
                        Box::new(OracleFamily {
                            field,
                            words: whole_words,
                            df: whole_df,
                        }),
                        0.35,
                    )),
                    Box::new(BoostQuery::new(
                        Box::new(OracleFamily {
                            field,
                            words: prefix_words,
                            df: prefix_df,
                        }),
                        0.15,
                    )),
                ])),
                boost,
            )));
        }
        let expected = BooleanQuery::union(vec![Box::new(DisjunctionMaxQuery::with_tie_breaker(
            expected_fields,
            0.20,
        ))]);
        let actual = build_query(&value, fields).unwrap();
        assert_eq!(top(&searcher, actual.as_ref()), top(&searcher, &expected));
        assert_eq!(
            searcher.search(actual.as_ref(), &Count).unwrap(),
            searcher.search(&expected, &Count).unwrap()
        );
    }

    #[test]
    fn exact_df_is_unblended_and_accepted_exact_spelling_stays_in_expansions() {
        let fixture = family_fixture();
        let searcher = fixture.reader.searcher();
        let fields = &fixture.fields;
        let mut value = plan("bike", 0.2, false);
        value.options.fields = vec![SearchField::Body];
        let branch = field_term_query(
            &value,
            fields,
            SearchField::Body,
            "bike",
            false,
            &mut DfaCache::new(),
        );
        let exact = BoostQuery::new(term(fields.body, "bike"), 2.0);
        // The bike-only section's exact score wins, using actual DF 3, not family DF 4.
        let reader_ord = searcher
            .segment_readers()
            .iter()
            .position(|r| r.max_doc() == 4)
            .unwrap() as u32;
        let address = DocAddress::new(reader_ord, 2);
        assert_eq!(
            top(&searcher, branch.as_ref())
                .iter()
                .find(|(_, a)| *a == address)
                .unwrap()
                .0,
            top(&searcher, &exact)
                .iter()
                .find(|(_, a)| *a == address)
                .unwrap()
                .0
        );
        let alone = fixture_for_exact();
        let searcher = alone.reader.searcher();
        let exact = term(alone.fields.body, "bike");
        for prefix in [false, true] {
            let expanded = expansion(
                alone.fields.body,
                "bike",
                if prefix { 0 } else { 1 },
                prefix,
            );
            assert_eq!(top(&searcher, &expanded), top(&searcher, exact.as_ref()));
        }
    }

    fn fixture_for_exact() -> Fixture {
        fixture(&[&[("plain", "bike", "plain"), ("plain", "plain", "plain")]])
    }

    #[test]
    fn field_order_custom_boosts_and_native_boost_propagation_are_preserved() {
        let fixture = fixture(&[&[
            ("ev", "ev", "ev"),
            ("ev", "plain", "plain"),
            ("plain", "ev", "plain"),
            ("plain", "plain", "ev"),
        ]]);
        let searcher = fixture.reader.searcher();
        let fields = &fixture.fields;
        let mut value = plan("ev", 0.2, false);
        for (field, expected) in SearchField::ALL
            .into_iter()
            .zip([3.0, 5.0, 5.0, 3.75, 1.0, 1.5, 0.5, 2.0])
        {
            assert_eq!(field_boost(&value, field), expected);
        }
        value.options.boosts.insert(SearchField::Description, 4.0);
        assert_eq!(field_boost(&value, SearchField::Description), 5.0);
        value.options.fields = crate::resolve_options(Some(crate::SearchOptions {
            fields: Some(
                [
                    "body",
                    "description",
                    "body",
                    "resource",
                    "title",
                    "description",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            ),
            limit: None,
            snippet_length: None,
            where_filter: None,
            as_of: None,
            match_mode: None,
            boost: None,
            fuzzy: None,
        }))
        .unwrap()
        .fields;
        assert_eq!(
            value.options.fields,
            [
                SearchField::Body,
                SearchField::Description,
                SearchField::Resource,
                SearchField::Title
            ]
        );
        let manual = DisjunctionMaxQuery::with_tie_breaker(
            vec![
                Box::new(BoostQuery::new(term(fields.body, "ev"), 2.0)),
                Box::new(BoostQuery::new(term(fields.description, "ev"), 5.0)),
                Box::new(BoostQuery::new(term(fields.resource, "ev"), 3.0)),
                Box::new(BoostQuery::new(term(fields.title, "ev"), 5.0)),
            ],
            0.20,
        );
        let occurrences = occurrence_queries(&value, fields);
        assert_eq!(
            format!("{:?}", occurrences[0]),
            format!("{manual:?}"),
            "native child order is caller order"
        );
        let expected = BooleanQuery::union(vec![Box::new(manual)]);
        let actual = build_query(&value, fields).unwrap();
        assert_eq!(top(&searcher, actual.as_ref()), top(&searcher, &expected));
        let cloned = actual.box_clone();
        assert_eq!(
            top(&searcher, cloned.as_ref()),
            top(&searcher, actual.as_ref())
        );
    }

    #[test]
    fn actual_i15_expansion_subqueries_match_unfused_native_oracle() {
        let fixture = fixture_with_types(
            &[
                &[
                    ("bike road", "bike lane", "alpha beta"),
                    ("bikes road", "buke lane", "beta alpha"),
                    ("café vélo", "route café", "économique"),
                    ("ev", "ev", "ev"),
                ],
                &[
                    ("ev", "plain", "plain"),
                    ("plain", "ev", "plain"),
                    ("alpha beta", "gamma delta", "gamma delta"),
                    ("the and of", "and the of", "plain"),
                    ("retrieval", "abcdefghij", "plain"),
                    ("plain", "abxxefghij", "plain"),
                ],
            ],
            &["Note", "Article"],
        );
        let searcher = fixture.reader.searcher();
        let accepted = unscored_ids(&searcher, term(fixture.fields.type_exact, "Note").as_ref());
        for (text, fuzzy) in [
            ("bike road", 0.2),
            ("bike bike", 0.2),
            ("café vélo", 0.2),
            ("the bike lane", 0.2),
            ("bike the", 0.0),
            ("and the of", 0.0),
            ("ev", 0.2),
            ("rexxieval", 0.2),
            ("abcdefghij", 0.2),
            ("bike road lane", 0.0),
            ("bike road lane", 0.00001),
            ("bike road lane", 1.0),
            ("absent road", 0.2),
        ] {
            for match_all in [false, true] {
                let unfiltered = plan(text, fuzzy, match_all);
                let unfiltered_actual = top(
                    &searcher,
                    build_query(&unfiltered, &fixture.fields).unwrap().as_ref(),
                );
                let unfiltered_native = top(
                    &searcher,
                    native_query(&unfiltered, &fixture.fields).as_ref(),
                );
                for filtered in [false, true] {
                    let mut value = plan(text, fuzzy, match_all);
                    if filtered {
                        value.options.where_filter.types =
                            Some(["Note".to_owned()].into_iter().collect());
                    }
                    let actual = build_query(&value, &fixture.fields).unwrap();
                    let expected = native_query(&value, &fixture.fields);
                    let actual_hits = top(&searcher, actual.as_ref());
                    let native_hits = top(&searcher, expected.as_ref());
                    assert_eq!(actual_hits, native_hits);
                    assert_eq!(
                        searcher.search(actual.as_ref(), &Count).unwrap(),
                        searcher.search(expected.as_ref(), &Count).unwrap()
                    );
                    assert_eq!(unscored_ids(&searcher, actual.as_ref()), ids(&native_hits));
                    if filtered {
                        let survivors = |hits: &[(Score, DocAddress)]| {
                            hits.iter()
                                .copied()
                                .filter(|(_, address)| accepted.contains(address))
                                .collect::<Vec<_>>()
                        };
                        assert_eq!(actual_hits, survivors(&unfiltered_actual));
                        assert_eq!(native_hits, survivors(&unfiltered_native));
                        if !unfiltered_actual.is_empty() {
                            assert!(!actual_hits.is_empty(), "accepted I15 hits: {text}");
                            assert!(
                                actual_hits.len() < unfiltered_actual.len(),
                                "rejected I15 hits: {text}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn trailing_stopwords_move_exact_prefix_and_short_or_two_edit_retrieval_is_fixed() {
        let fixture = fixture(&[&[
            ("plain", "bicycle", "plain"),
            ("plain", "bicylce", "plain"),
            ("plain", "eve", "plain"),
            ("plain", "retrieval", "plain"),
            ("plain", "abxxefghij", "plain"),
            ("plain", "ééx", "plain"),
        ]]);
        let searcher = fixture.reader.searcher();
        let run = |text, fuzzy| {
            let mut value = plan(text, fuzzy, false);
            value.options.fields = vec![SearchField::Body];
            top(
                &searcher,
                build_query(&value, &fixture.fields).unwrap().as_ref(),
            )
        };
        assert_eq!(run("bicyc the", 0.0), run("bicyc", 0.0));
        assert_eq!(
            run("bicyc the", 0.0).len(),
            1,
            "exact prefix remains enabled with fuzzy off"
        );
        assert_eq!(run("bicycle", 0.2).len(), 2, "whole-word transposition");
        assert!(
            run("ev", 1.0).is_empty(),
            "two-scalar fuzzy and prefix are disabled"
        );
        assert!(
            run("rexxieval", 0.2).is_empty(),
            "nine scalars get only one edit"
        );
        assert_eq!(run("abcdefghij", 0.2).len(), 1, "ten scalars get two edits");
        assert!(run("abcdefghij", 0.0).is_empty());
        assert_eq!(
            run("ééé", f64::MIN_POSITIVE).len(),
            1,
            "positive ratios clamp to one Unicode-scalar edit"
        );
        assert!(run("éé", 1.0).is_empty());
    }

    #[test]
    fn singleton_ev_keeps_outer_boolean_with_and_without_selective_filter_in_any_all() {
        let fixture = fixture_with_types(
            &[&[
                ("ev", "ev", "plain"),
                ("ev", "plain", "plain"),
                ("plain", "ev", "plain"),
            ]],
            &["Note", "Article"],
        );
        let searcher = fixture.reader.searcher();
        let fields = &fixture.fields;
        let accepted = unscored_ids(&searcher, term(fields.type_exact, "Note").as_ref());
        for match_all in [false, true] {
            let mut value = plan("ev", 0.2, match_all);
            value.options.fields = vec![SearchField::Title, SearchField::Body];
            let expected = top(&searcher, native_query(&value, fields).as_ref());
            let actual = top(&searcher, build_query(&value, fields).unwrap().as_ref());
            assert_eq!(actual, expected);
            let bare = occurrence_queries(&value, fields).pop().unwrap();
            assert_ne!(
                top(&searcher, bare.as_ref()),
                expected,
                "fixture exposes pinned bare-root DisMax pruning discrepancy"
            );
            value.options.where_filter.types = Some(["Note".to_owned()].into_iter().collect());
            let filtered = top(&searcher, build_query(&value, fields).unwrap().as_ref());
            let survivors: Vec<_> = expected
                .iter()
                .copied()
                .filter(|(_, address)| accepted.contains(address))
                .collect();
            assert!(!survivors.is_empty());
            assert!(survivors.len() < expected.len());
            assert_eq!(filtered, survivors);
            assert_eq!(
                filtered,
                top(&searcher, native_query(&value, fields).as_ref())
            );
            assert_eq!(
                unscored_ids(&searcher, build_query(&value, fields).unwrap().as_ref()),
                ids(&survivors)
            );
        }
        let mut empty = plan("", 0.2, false);
        empty.options.where_filter.types = Some(["Note".to_owned()].into_iter().collect());
        assert!(build_query(&empty, fields).is_none());
        empty.terms = tokenize("ev");
        empty.options.limit = 0;
        assert!(build_query(&empty, fields).is_none());
    }

    #[derive(Default, Debug)]
    struct Calls {
        weights: AtomicUsize,
        scorers: AtomicUsize,
        scores: AtomicUsize,
        advances: AtomicUsize,
        seeks: AtomicUsize,
    }

    #[derive(Clone, Debug)]
    struct FixedQuery {
        hits: Vec<(DocId, Score)>,
        cost: u64,
        calls: Arc<Calls>,
    }
    impl FixedQuery {
        fn new(hits: Vec<(DocId, Score)>, cost: u64) -> Self {
            Self {
                hits,
                cost,
                calls: Arc::default(),
            }
        }
    }
    struct FixedWeight(FixedQuery);
    impl Query for FixedQuery {
        fn weight(&self, _scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
            self.calls.weights.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(FixedWeight(self.clone())))
        }
    }
    impl Weight for FixedWeight {
        fn scorer(
            &self,
            _reader: &SegmentReader,
            boost: Score,
        ) -> tantivy::Result<Box<dyn Scorer>> {
            self.0.calls.scorers.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(CountingScorer {
                inner: FixedScorer {
                    hits: self
                        .0
                        .hits
                        .iter()
                        .map(|(doc, score)| (*doc, *score * boost))
                        .collect(),
                    cursor: 0,
                    cost: self.0.cost,
                },
                calls: self.0.calls.clone(),
            }))
        }
        fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
            let mut scorer = self.scorer(reader, 1.0)?;
            assert_eq!(scorer.seek(doc), doc);
            Ok(Explanation::new(
                "fixed native arithmetic fixture",
                scorer.score(),
            ))
        }
    }
    struct FixedScorer {
        hits: Vec<(DocId, Score)>,
        cursor: usize,
        cost: u64,
    }
    impl DocSet for FixedScorer {
        fn advance(&mut self) -> DocId {
            if self.cursor < self.hits.len() {
                self.cursor += 1;
            }
            self.doc()
        }
        fn seek(&mut self, target: DocId) -> DocId {
            if self.doc() < target {
                self.cursor += self.hits[self.cursor..].partition_point(|(doc, _)| *doc < target);
            }
            self.doc()
        }
        fn doc(&self) -> DocId {
            self.hits
                .get(self.cursor)
                .map_or(TERMINATED, |(doc, _)| *doc)
        }
        fn size_hint(&self) -> u32 {
            self.hits.len().min(u32::MAX as usize) as u32
        }
        fn cost(&self) -> u64 {
            self.cost
        }
    }
    impl Scorer for FixedScorer {
        fn score(&mut self) -> Score {
            self.hits.get(self.cursor).map_or(0.0, |(_, score)| *score)
        }
    }

    struct CountingScorer {
        inner: FixedScorer,
        calls: Arc<Calls>,
    }
    impl DocSet for CountingScorer {
        fn advance(&mut self) -> DocId {
            self.calls.advances.fetch_add(1, Ordering::Relaxed);
            self.inner.advance()
        }
        fn seek(&mut self, target: DocId) -> DocId {
            self.calls.seeks.fetch_add(1, Ordering::Relaxed);
            self.inner.seek(target)
        }
        fn doc(&self) -> DocId {
            self.inner.doc()
        }
        fn size_hint(&self) -> u32 {
            self.inner.size_hint()
        }
        fn cost(&self) -> u64 {
            self.inner.cost()
        }
    }
    impl Scorer for CountingScorer {
        fn score(&mut self) -> Score {
            self.calls.scores.fetch_add(1, Ordering::Relaxed);
            self.inner.score()
        }
    }

    #[test]
    fn fused_exact_native_float_grouping_across_4096_boundaries_unequal_costs_and_exhaustion() {
        let rows = vec![("plain", "plain", "plain"); 9003];
        let fixture = fixture(&[&rows]);
        let searcher = fixture.reader.searcher();
        let terms: Vec<Box<dyn Query>> = vec![
            Box::new(FixedQuery::new(
                vec![
                    (0, 100_000_000.0),
                    (2, 4.0),
                    (4095, 1.0),
                    (4096, 100_000_000.0),
                    (4097, 100_000_000.0),
                    (8191, 0.125),
                    (8192, 100_000_008.0),
                    (9000, 100_000_000.0),
                ],
                50,
            )),
            // Exhaust this child in the first window. swap_remove moves the last
            // child before the surviving middle children for subsequent windows.
            Box::new(FixedQuery::new(vec![(0, 4.0), (2, 4.0), (4095, 16.0)], 10)),
            Box::new(FixedQuery::new(
                vec![
                    (0, 4.0),
                    (2, 100_000_000.0),
                    (3, 9.0),
                    (4096, 4.0),
                    (4097, 8.0),
                    (8191, 16.0),
                    (8192, 0.5),
                    (9000, 8.0),
                ],
                20,
            )),
            Box::new(FixedQuery::new(
                vec![
                    (0, 4.0),
                    (2, 4.0),
                    (4095, 4.0),
                    (4096, 4.0),
                    (8191, 2.0),
                    (8192, 8.0),
                ],
                5,
            )),
            Box::new(FixedQuery::new(
                vec![
                    (0, 4.0),
                    (2, 4.0),
                    (4095, 0.125),
                    (4096, 8.0),
                    (4097, 0.5),
                    (8192, 16.0),
                    (9000, 1.0),
                ],
                40,
            )),
        ];
        for match_all in [false, true] {
            for boost in [0.0, 1.0, 2.375] {
                let native = BoostQuery::new(native_coverage(&terms, match_all), boost);
                let fused = BoostQuery::new(
                    Box::new(FusedCoverageQuery::new(
                        terms.iter().map(|query| query.box_clone()).collect(),
                        match_all,
                    )),
                    boost,
                );
                assert_eq!(
                    top(&searcher, &fused),
                    top(&searcher, &native),
                    "exact native f32 order, all={match_all}, boost={boost}"
                );
                if boost == 1.0 {
                    let scores: HashMap<_, _> = top(&searcher, &fused)
                        .into_iter()
                        .map(|(score, address)| (address.doc_id, score))
                        .collect();
                    // These distinguish OR+AND from 2*OR, and grouped AND from
                    // a flat sequential addition. The second window distinguishes
                    // swap_remove from retaining the original active-child order.
                    assert_eq!(
                        scores[&0],
                        if match_all {
                            200_000_032.0
                        } else {
                            200_000_016.0
                        }
                    );
                    assert_eq!(
                        scores[&2],
                        if match_all {
                            200_000_016.0
                        } else {
                            200_000_032.0
                        }
                    );
                    if !match_all {
                        assert_eq!(scores[&4096], 100_000_016.0);
                    }
                }
                let scoring = EnableScoring::enabled_from_searcher(&searcher);
                let fused_weight = fused.weight(scoring).unwrap();
                let native_weight = native.weight(scoring).unwrap();
                let reader = &searcher.segment_readers()[0];
                let mut actual = fused_weight.scorer(reader, 1.0).unwrap();
                let mut expected = native_weight.scorer(reader, 1.0).unwrap();
                for target in [
                    0, 0, 1, 2, 3, 4094, 4095, 4096, 4097, 8191, 8192, 9001, TERMINATED,
                ] {
                    assert_eq!(actual.seek(target), expected.seek(target), "seek {target}");
                    if actual.doc() != TERMINATED {
                        assert_eq!(actual.score(), expected.score());
                    }
                }
                assert_eq!(actual.advance(), TERMINATED);
                assert_eq!(actual.seek(1), TERMINATED);
                assert_eq!(actual.score(), 0.0);
                assert!(fused_weight.explain(reader, 0).is_ok());
                assert!(fused_weight.explain(reader, 9002).is_err());
                assert!(fused_weight.explain(reader, TERMINATED).is_err());
            }
        }
    }

    #[test]
    fn fused_sparse_shifted_windows_reuse_slots_with_repeated_missing_and_terminated_occurrences() {
        let rows = vec![("plain", "plain", "plain"); 21_003];
        let fixture = fixture(&[&rows]);
        let searcher = fixture.reader.searcher();
        let a = FixedQuery::new(
            vec![
                (7, 100_000_000.0),
                (4102, 4.0),
                (4103, 0.125),
                (8199, 100_000_000.0),
                (20_002, 8.0),
            ],
            30,
        );
        let b = FixedQuery::new(
            vec![
                (7, 4.0),
                (4102, 8.0),
                (4103, 16.0),
                (4104, 32.0),
                (8198, 0.5),
                (8199, 4.0),
                (20_001, 2.0),
                (20_002, 16.0),
            ],
            10,
        );
        let early = FixedQuery::new(vec![(7, 4.0), (4102, 4.0)], 5);
        let empty = FixedQuery::new(Vec::new(), 0);
        let repeated: Vec<Box<dyn Query>> = vec![
            Box::new(a.clone()),
            Box::new(early),
            Box::new(b),
            Box::new(a),
        ];
        let mut missing: Vec<_> = repeated.iter().map(|query| query.box_clone()).collect();
        missing.push(Box::new(empty.clone()));
        let terminated: Vec<Box<dyn Query>> = vec![Box::new(empty.clone()), Box::new(empty)];
        for terms in [repeated, missing, terminated] {
            for match_all in [false, true] {
                let native = native_coverage(&terms, match_all);
                let fused = FusedCoverageQuery::new(
                    terms.iter().map(|query| query.box_clone()).collect(),
                    match_all,
                );
                assert_eq!(top(&searcher, &fused), top(&searcher, native.as_ref()));
                for enabled in [false, true] {
                    let scoring = if enabled {
                        EnableScoring::enabled_from_searcher(&searcher)
                    } else {
                        EnableScoring::disabled_from_searcher(&searcher)
                    };
                    let actual_weight = fused.weight(scoring).unwrap();
                    let expected_weight = native.weight(scoring).unwrap();
                    let reader = &searcher.segment_readers()[0];
                    let mut actual = actual_weight.scorer(reader, 1.0).unwrap();
                    let mut expected = expected_weight.scorer(reader, 1.0).unwrap();
                    // Start at 7, not zero. Later windows skip a large empty gap.
                    // Draining proves ascending DocIds and exact advance behavior.
                    loop {
                        assert_eq!(actual.doc(), expected.doc());
                        if actual.doc() == TERMINATED {
                            break;
                        }
                        if enabled {
                            assert_eq!(actual.score(), expected.score());
                        }
                        let previous = actual.doc();
                        assert_eq!(actual.advance(), expected.advance());
                        assert!(actual.doc() > previous);
                    }
                    let mut actual = actual_weight.scorer(reader, 1.0).unwrap();
                    let mut expected = expected_weight.scorer(reader, 1.0).unwrap();
                    for target in [
                        0, 7, 7, 8, 4102, 4103, 4104, 8198, 8199, 12_295, 20_001, 20_002, 21_002,
                        TERMINATED,
                    ] {
                        // Some native DocSets require target >= their current doc.
                        let expected_doc = if expected.doc() >= target {
                            expected.doc()
                        } else {
                            expected.seek(target)
                        };
                        assert_eq!(actual.seek(target), expected_doc);
                        if enabled && actual.doc() != TERMINATED {
                            assert_eq!(actual.score(), expected.score());
                        }
                    }
                    assert_eq!(actual.advance(), TERMINATED);
                    assert_eq!(actual.seek(7), TERMINATED);
                    assert!(actual_weight.explain(reader, TERMINATED).is_err());
                }
            }
        }
    }

    fn exhaustion_order_terms() -> Vec<Box<dyn Query>> {
        vec![
            Box::new(FixedQuery::new(vec![(0, 0.0), (12_000, 100_000_000.0)], 2)),
            Box::new(FixedQuery::new(vec![(9000, 4.0)], 1)),
            Box::new(FixedQuery::new(vec![(0, 0.0), (12_000, 4.0)], 2)),
            Box::new(FixedQuery::new(vec![(4500, 4.0)], 1)),
            Box::new(FixedQuery::new(vec![(0, 0.0), (12_000, 4.0)], 2)),
            Box::new(FixedQuery::new(vec![(0, 0.0), (12_000, 8.0)], 2)),
        ]
    }

    #[test]
    fn all_match_preserves_nested_advance_scores_despite_native_seek_discrepancy() {
        let rows = vec![("plain", "plain", "plain"); 12_001];
        let fixture = fixture(&[&rows]);
        let searcher = fixture.reader.searcher();
        let terms: Vec<Box<dyn Query>> = vec![
            Box::new(BooleanQuery::union(exhaustion_order_terms())),
            Box::new(FixedQuery::new(vec![(12_000, 0.0)], 1)),
        ];
        let source =
            FusedCoverageQuery::new(terms.iter().map(|query| query.box_clone()).collect(), true);
        let seeking = native_coverage(&terms, true);
        // Expanded BM25 families contain native unions. Seeking the family to
        // 12000 exhausts children in a different order than advancing through
        // its 4500/9000 windows, changing f32 sums before the outer intersection.
        assert_eq!(
            top(&searcher, &source),
            vec![(200_000_032.0, DocAddress::new(0, 12_000))]
        );
        assert_eq!(
            top(&searcher, seeking.as_ref()),
            vec![(200_000_016.0, DocAddress::new(0, 12_000))]
        );
    }

    #[test]
    fn any_match_filtered_seek_preserves_intervening_window_exhaustion_order() {
        let rows = vec![("plain", "plain", "plain"); 12_001];
        let fixture = fixture(&[&rows]);
        let searcher = fixture.reader.searcher();
        for boost in [0.0, 1.0, 2.375] {
            let query = BoostQuery::new(
                Box::new(FusedCoverageQuery::new(exhaustion_order_terms(), false)),
                boost,
            );
            let survivors: Vec<_> = top(&searcher, &query)
                .into_iter()
                .filter(|(_, address)| address.doc_id == 12_000)
                .collect();
            if boost == 1.0 {
                assert_eq!(survivors, vec![(100_000_016.0, DocAddress::new(0, 12_000))]);
            }
            let filtered = BooleanQuery::new(vec![
                (Occur::Must, Box::new(query)),
                (
                    Occur::Must,
                    Box::new(ConstScoreQuery::new(
                        Box::new(FixedQuery::new(vec![(12_000, 1.0)], 1)),
                        0.0,
                    )),
                ),
            ]);
            assert_eq!(top(&searcher, &filtered), survivors);
            assert_eq!(searcher.search(&filtered, &Count).unwrap(), 1);
        }
        let native = BooleanQuery::union(exhaustion_order_terms());
        let weight = native
            .weight(EnableScoring::enabled_from_searcher(&searcher))
            .unwrap();
        let mut scorer = weight.scorer(&searcher.segment_readers()[0], 1.0).unwrap();
        assert_eq!(scorer.seek(12_000), 12_000);
        assert_eq!(
            scorer.score(),
            100_000_008.0,
            "native skip is not equivalent"
        );
    }

    #[test]
    fn any_match_buffers_one_window_and_stops_when_traversal_stops() {
        let rows = vec![("plain", "plain", "plain"); 20_000];
        let fixture = fixture(&[&rows]);
        let searcher = fixture.reader.searcher();
        for enabled in [true, false] {
            let dense = FixedQuery::new((0..20_000).map(|doc| (doc, 0.25)).collect(), 20_000);
            let sparse = FixedQuery::new(vec![(1, 0.5), (9000, 1.0)], 2);
            let calls = [dense.calls.clone(), sparse.calls.clone()];
            let query = FusedCoverageQuery::new(vec![Box::new(dense), Box::new(sparse)], false);
            let scoring = if enabled {
                EnableScoring::enabled_from_searcher(&searcher)
            } else {
                EnableScoring::disabled_from_searcher(&searcher)
            };
            let weight = query.weight(scoring).unwrap();
            let mut scorer = weight.scorer(&searcher.segment_readers()[0], 1.0).unwrap();
            assert_eq!(scorer.doc(), 0);
            assert_eq!(calls[0].advances.load(Ordering::Relaxed), 4096);
            assert_eq!(calls[1].advances.load(Ordering::Relaxed), 1);
            assert_eq!(scorer.seek(4095), 4095);
            assert_eq!(calls[0].advances.load(Ordering::Relaxed), 4096);
            assert_eq!(scorer.advance(), 4096);
            assert_eq!(calls[0].advances.load(Ordering::Relaxed), 8192);
            assert_eq!(scorer.score(), if enabled { 0.25 } else { 1.0 });
            // Explicit termination must not consume the rest of either child.
            assert_eq!(scorer.seek(TERMINATED), TERMINATED);
            assert_eq!(scorer.advance(), TERMINATED);
            assert_eq!(scorer.seek(0), TERMINATED);
            assert_eq!(scorer.score(), 0.0);
            for (call, advances) in [(&calls[0], 8192), (&calls[1], 1)] {
                assert_eq!(call.weights.load(Ordering::Relaxed), 1);
                assert_eq!(call.scorers.load(Ordering::Relaxed), 1);
                assert_eq!(call.advances.load(Ordering::Relaxed), advances);
                assert_eq!(call.seeks.load(Ordering::Relaxed), 0);
                assert_eq!(
                    call.scores.load(Ordering::Relaxed),
                    if enabled { advances } else { 0 }
                );
            }
        }
    }

    #[test]
    fn all_match_empty_or_exhausted_lead_does_not_drain_dense_child() {
        let rows = vec![("plain", "plain", "plain"); 20_000];
        let fixture = fixture(&[&rows]);
        let searcher = fixture.reader.searcher();
        for enabled in [true, false] {
            for lead_hits in [Vec::new(), vec![(0, 1.0), (99, 1.0)]] {
                let dense = FixedQuery::new((100..20_000).map(|doc| (doc, 1.0)).collect(), 20_000);
                let calls = dense.calls.clone();
                let query = FusedCoverageQuery::new(
                    vec![Box::new(dense), Box::new(FixedQuery::new(lead_hits, 2))],
                    true,
                );
                let scoring = if enabled {
                    EnableScoring::enabled_from_searcher(&searcher)
                } else {
                    EnableScoring::disabled_from_searcher(&searcher)
                };
                let weight = query.weight(scoring).unwrap();
                let mut scorer = weight.scorer(&searcher.segment_readers()[0], 1.0).unwrap();
                assert_eq!(scorer.doc(), TERMINATED);
                assert_eq!(scorer.seek(0), TERMINATED);
                assert_eq!(scorer.advance(), TERMINATED);
                assert_eq!(scorer.score(), 0.0);
                assert_eq!(calls.weights.load(Ordering::Relaxed), 1);
                assert_eq!(calls.scorers.load(Ordering::Relaxed), 1);
                assert_eq!(calls.advances.load(Ordering::Relaxed), 0);
                assert_eq!(calls.seeks.load(Ordering::Relaxed), 0);
                assert_eq!(calls.scores.load(Ordering::Relaxed), 0);
            }
        }
    }

    #[test]
    fn all_match_scores_complete_matches_once_and_leaves_dense_tail_unread() {
        let rows = vec![("plain", "plain", "plain"); 20_000];
        let fixture = fixture(&[&rows]);
        let searcher = fixture.reader.searcher();
        for enabled in [true, false] {
            let dense = FixedQuery::new((0..20_000).map(|doc| (doc, 1.0)).collect(), 20_000);
            let rare = FixedQuery::new(vec![(200, 2.0), (9000, 2.0)], 2);
            let calls = [dense.calls.clone(), rare.calls.clone()];
            let query = FusedCoverageQuery::new(vec![Box::new(dense), Box::new(rare)], true);
            let scoring = if enabled {
                EnableScoring::enabled_from_searcher(&searcher)
            } else {
                EnableScoring::disabled_from_searcher(&searcher)
            };
            let weight = query.weight(scoring).unwrap();
            let mut scorer = weight.scorer(&searcher.segment_readers()[0], 1.0).unwrap();
            assert_eq!(scorer.cost(), 2, "rarest child drives the intersection");
            assert_eq!(scorer.doc(), 200);
            assert_eq!(
                calls[0].advances.load(Ordering::Relaxed),
                if enabled { 200 } else { 0 }
            );
            assert_eq!(calls[0].scores.load(Ordering::Relaxed), 0);
            assert_eq!(calls[1].scores.load(Ordering::Relaxed), 0);
            for (matched, doc) in [(1, 200), (2, 9000)] {
                assert_eq!(scorer.doc(), doc);
                assert_eq!(scorer.score(), if enabled { 6.0 } else { 1.0 });
                assert_eq!(scorer.seek(doc), doc);
                assert_eq!(scorer.score(), if enabled { 6.0 } else { 1.0 });
                for call in &calls {
                    assert_eq!(
                        call.scores.load(Ordering::Relaxed),
                        if enabled { matched } else { 0 }
                    );
                }
                scorer.advance();
            }
            assert_eq!(scorer.doc(), TERMINATED);
            assert_eq!(scorer.seek(TERMINATED), TERMINATED);
            assert_eq!(scorer.advance(), TERMINATED);
            assert_eq!(scorer.score(), 0.0);
            assert_eq!(
                calls[0].advances.load(Ordering::Relaxed),
                if enabled { 9000 } else { 0 }
            );
            assert_eq!(
                calls[0].seeks.load(Ordering::Relaxed),
                if enabled { 0 } else { 2 }
            );
            for call in &calls {
                assert_eq!(call.weights.load(Ordering::Relaxed), 1);
                assert_eq!(call.scorers.load(Ordering::Relaxed), 1);
            }
        }
    }

    #[test]
    fn fused_builds_each_occurrence_weight_scorer_and_score_once_including_duplicates() {
        let fixture = fixture_for_exact();
        let searcher = fixture.reader.searcher();
        let a = FixedQuery::new(vec![(0, 0.25), (1, 8.0)], 9);
        let b = FixedQuery::new(vec![(1, 2.0)], 1);
        let calls = [a.calls.clone(), b.calls.clone()];
        let fused =
            FusedCoverageQuery::new(vec![Box::new(a.clone()), Box::new(b), Box::new(a)], false);
        for enabled in [true, false] {
            for call in &calls {
                call.weights.store(0, Ordering::Relaxed);
                call.scorers.store(0, Ordering::Relaxed);
                call.scores.store(0, Ordering::Relaxed);
                call.advances.store(0, Ordering::Relaxed);
                call.seeks.store(0, Ordering::Relaxed);
            }
            let scoring = if enabled {
                EnableScoring::enabled_from_searcher(&searcher)
            } else {
                EnableScoring::disabled_from_searcher(&searcher)
            };
            let weight = fused.weight(scoring).unwrap();
            let mut scorer = weight.scorer(&searcher.segment_readers()[0], 3.0).unwrap();
            assert_eq!(scorer.cost(), 19);
            assert_eq!(scorer.doc(), 0);
            if enabled {
                assert_eq!(scorer.score(), 1.5);
            }
            assert_eq!(scorer.advance(), 1);
            if enabled {
                assert_eq!(scorer.score(), 108.0);
            }
            assert_eq!(scorer.advance(), TERMINATED);
            for (call, occurrences, hits) in [(&calls[0], 2, 4), (&calls[1], 1, 1)] {
                assert_eq!(call.weights.load(Ordering::Relaxed), occurrences);
                assert_eq!(call.scorers.load(Ordering::Relaxed), occurrences);
                assert_eq!(call.advances.load(Ordering::Relaxed), hits);
                assert_eq!(
                    call.scores.load(Ordering::Relaxed),
                    if enabled { hits } else { 0 }
                );
            }
        }
    }

    #[test]
    fn actual_i15_native_oracle_covers_windows_unequal_costs_duplicates_and_outer_boost() {
        let mut rows = vec![("plain", "plain", "plain"); 8305];
        for (id, row) in rows.iter_mut().enumerate() {
            *row = match id % 7 {
                0 => ("bike", "road lane", "plain"),
                1 => ("bikes", "road", "plain"),
                2 => ("plain", "buke lane", "plain"),
                _ => ("plain", "plain", "plain"),
            };
        }
        for id in [0, 4095, 4096, 4097, 8191, 8192, 8304] {
            rows[id] = ("bike", "bike road lane", "bikes road");
        }
        let fixture = fixture(&[&rows]);
        let searcher = fixture.reader.searcher();
        for text in ["bike road lane", "bike bike", "bike absent road"] {
            for match_all in [false, true] {
                let mut value = plan(text, 0.2, match_all);
                value.options.fields = vec![
                    SearchField::Body,
                    SearchField::Description,
                    SearchField::Title,
                ];
                value.options.boosts.insert(SearchField::Description, 4.0);
                let actual = BoostQuery::new(build_query(&value, &fixture.fields).unwrap(), 2.375);
                let expected = BoostQuery::new(native_query(&value, &fixture.fields), 2.375);
                assert_eq!(top(&searcher, &actual), top(&searcher, &expected));
                assert_eq!(
                    searcher.search(&actual, &Count).unwrap(),
                    searcher.search(&expected, &Count).unwrap()
                );
                assert_eq!(
                    unscored_ids(&searcher, &actual),
                    ids(&top(&searcher, &expected))
                );
            }
        }
    }

    #[test]
    fn same_section_cross_field_coverage_never_combines_sibling_sections() {
        let fixture = fixture(&[&[
            ("alpha", "beta", "plain"),
            ("alpha", "plain", "plain"),
            ("plain", "beta", "plain"),
            ("alpha beta", "plain", "plain"),
        ]]);
        let searcher = fixture.reader.searcher();
        let mut value = plan("alpha beta", 0.0, true);
        value.options.fields = vec![SearchField::Title, SearchField::Body];
        let actual = top(
            &searcher,
            build_query(&value, &fixture.fields).unwrap().as_ref(),
        );
        assert_eq!(
            ids(&actual),
            [DocAddress::new(0, 0), DocAddress::new(0, 3)]
                .into_iter()
                .collect()
        );
        assert_near(
            &actual,
            &top(&searcher, native_query(&value, &fixture.fields).as_ref()),
        );
        // All fixture sections share document_id=parent. Siblings 1/2 cannot
        // combine into a match. Coverage belongs to each segment-local DocId.
        value.options.match_all = false;
        assert_eq!(
            top(
                &searcher,
                build_query(&value, &fixture.fields).unwrap().as_ref()
            )
            .len(),
            4
        );
    }

    #[test]
    fn deleted_slots_keep_native_statistics_and_are_masked_only_by_collection() {
        let mut fixture = fixture(&[&[
            ("bike", "road", "plain"),
            ("bike", "road", "plain"),
            ("plain", "bike", "plain"),
        ]]);
        fixture
            .writer
            .delete_term(Term::from_field_text(fixture.fields.section_id, "0"));
        fixture.writer.commit().unwrap();
        fixture.reader.reload().unwrap();
        let searcher = fixture.reader.searcher();
        assert_eq!(searcher.num_docs(), 2);
        assert_eq!(searcher.segment_readers()[0].max_doc(), 3);
        assert_eq!(
            Bm25StatisticsProvider::total_num_docs(&searcher).unwrap(),
            3
        );
        assert_eq!(
            searcher
                .doc_freq(&Term::from_field_text(fixture.fields.title, "bike"))
                .unwrap(),
            2
        );
        for match_all in [false, true] {
            let value = plan("bike road", 0.2, match_all);
            let query = build_query(&value, &fixture.fields).unwrap();
            let weight = query
                .weight(EnableScoring::enabled_from_searcher(&searcher))
                .unwrap();
            let scorer = weight.scorer(&searcher.segment_readers()[0], 1.0).unwrap();
            assert_eq!(
                scorer.doc(),
                0,
                "scratch arrays cover deleted max_doc slots"
            );
            let actual = top(&searcher, query.as_ref());
            assert!(
                !ids(&actual).contains(&DocAddress::new(0, 0)),
                "collector masks deleted postings"
            );
            assert_near(
                &actual,
                &top(&searcher, native_query(&value, &fixture.fields).as_ref()),
            );
        }
    }

    #[test]
    fn expansion_has_no_spelling_cap_and_multiple_spellings_keep_native_tf_and_norms() {
        let words: Vec<_> = (0..513).map(|n| format!("prefix{n:04}")).collect();
        let body = words.join(" ");
        let fixture = fixture(&[&[
            ("plain", &body, "plain"),
            ("plain", "prefix0512 prefix0512", "plain"),
        ]]);
        let searcher = fixture.reader.searcher();
        let query = expansion(fixture.fields.body, "prefix", 0, true);
        let actual = top(&searcher, &query);
        let spellings: Vec<_> = words.iter().map(String::as_str).collect();
        assert_eq!(
            actual,
            explicit_family(&searcher, fixture.fields.body, &spellings, 2)
        );
        assert_eq!(actual.len(), 2);
        assert_eq!(searcher.search(&query, &Count).unwrap(), 2);
    }

    #[test]
    #[should_panic(expected = "coverage needs at least two occurrences")]
    fn fused_constructor_rejects_singleton_instead_of_exposing_dismax_pruning() {
        FusedCoverageQuery::new(vec![term(schema().1.body, "ev")], false);
    }
}
