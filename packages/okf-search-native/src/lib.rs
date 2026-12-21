#![deny(clippy::all)]

mod filesystem;
mod forward_fields;
mod persistence;
mod persistent;
mod persistent_api;
mod persistent_root;
mod preparation;
mod query;
mod raw_api;
use napi::{Env, bindgen_prelude::Utf16String};
use preparation::{PreparationError, PreparedEntry};
use query::build_query;
use raw_api::{decode, identity, ingest_result, invalid, preparation_error, prepare, snapshot};

#[cfg(test)]
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use levenshtein_automata::{DFA, Distance, LevenshteinAutomatonBuilder};
use napi::bindgen_prelude::{
    Either, FromNapiValue, JsObjectValue, JsValue, KeyCollectionMode, KeyConversion, KeyFilter,
    Object, Unknown, ValueType,
};
use napi::{Error, Result as NapiResult, Status};
use napi_derive::napi;
use parking_lot::Mutex;
#[cfg(test)]
use tantivy::collector::TopDocs;
use tantivy::collector::{Collector, Count, SegmentCollector};
use tantivy::directory::RamDirectory;
use tantivy::query::{
    BooleanQuery, BoostQuery, DisjunctionMaxQuery, EmptyQuery, FastFieldRangeQuery, FuzzyTermQuery,
    InvertedIndexRangeQuery, Occur, Query, TermQuery, TermSetQuery,
};
use tantivy::schema::{
    FAST, Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TantivyDocument,
    TextFieldIndexing, TextOptions, Value,
};
use tantivy::tokenizer::{LowerCaser, MAX_TOKEN_LEN, SimpleTokenizer, TextAnalyzer, TokenStream};
use tantivy::{
    DocAddress, DocId, DocSet, Index, IndexReader, IndexSettings, IndexWriter, ReloadPolicy, Score,
    SegmentOrdinal, SegmentReader, Term,
};
use thiserror::Error as ThisError;

const TOKENIZER: &str = "okf";
// Tantivy requires 15 MB per worker; this allows up to four, bounded by available CPUs.
const WRITER_HEAP_BYTES: usize = 60_000_000;
const FETCH_FLOOR: usize = 32;
const DEFAULT_SNIPPET_LENGTH: usize = 240;
const SNIPPET_LOOKBEHIND: usize = 80;
const MAX_SAFE_INTEGER: u128 = 9_007_199_254_740_991;
const TRANSPOSITION_COST_ONE: bool = true;

static DISTANCE_ONE_BUILDER: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();
static DISTANCE_TWO_BUILDER: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();

#[napi(object)]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub message: String,
    pub field: Option<String>,
    pub path: String,
}

/// Search-independent output from the existing OKF parser/projector.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct PreparedSection {
    #[napi(js_name = "sectionId")]
    pub section_id: String,
    #[napi(js_name = "headingPath")]
    pub heading_path: String,
    pub text: String,
    #[napi(js_name = "startLine")]
    pub start_line: f64,
    #[napi(js_name = "endLine")]
    pub end_line: f64,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct PreparedDocument {
    #[napi(js_name = "documentId")]
    pub document_id: String,
    pub path: String,
    #[napi(js_name = "type")]
    pub document_type: String,
    #[napi(ts_type = "\"strict\" | \"degraded\"")]
    pub conformance: String,
    pub diagnostics: Vec<Diagnostic>,
    pub title: String,
    pub tags: Vec<String>,
    #[napi(ts_type = "\"draft\" | \"stable\" | \"deprecated\"")]
    pub status: Option<String>,
    #[napi(js_name = "staleAfterEpoch")]
    pub stale_after_epoch: Option<f64>,
    #[napi(js_name = "stalenessClassified")]
    pub staleness_classified: bool,
    #[napi(
        js_name = "trustTier",
        ts_type = "\"unverified\" | \"machine-confirmed\" | \"human-reviewed\""
    )]
    pub trust_tier: Option<String>,
    pub resource: String,
    pub description: String,
    #[napi(js_name = "sourceText")]
    pub source_text: String,
    pub sections: Vec<PreparedSection>,
}

#[derive(Clone, Debug)]
pub struct BundleIds(BTreeSet<String>);

impl FromNapiValue for BundleIds {
    unsafe fn from_napi_value(
        env: napi::sys::napi_env,
        value: napi::sys::napi_value,
    ) -> NapiResult<Self> {
        let values = unsafe { Vec::<Utf16String>::from_napi_value(env, value) }?;
        let mut ids = BTreeSet::new();
        for value in values {
            // Reject malformed UTF-16 rather than let it match a real U+FFFD bundle.
            let id = String::from_utf16(&value)
                .ok()
                .filter(|id| !id.is_empty() && !id.contains(['/', '\0']))
                .ok_or_else(|| {
                    invalid_options(
                        "where.bundlesAny must contain nonempty Unicode strings without '/' or NUL",
                    )
                })?;
            ids.insert(id);
        }
        Ok(Self(ids))
    }
}

#[napi(object, object_to_js = false)]
#[derive(Clone, Debug)]
pub struct SearchWhere {
    pub types: Option<Vec<String>>,
    #[napi(js_name = "tagsAny")]
    pub tags_any: Option<Vec<String>>,
    #[napi(js_name = "bundlesAny", ts_type = "Array<string>")]
    pub bundles_any: Option<BundleIds>,
    #[napi(ts_type = "Array<\"draft\" | \"stable\" | \"deprecated\">")]
    pub statuses: Option<Vec<String>>,
    #[napi(
        js_name = "trustTiers",
        ts_type = "Array<\"unverified\" | \"machine-confirmed\" | \"human-reviewed\">"
    )]
    pub trust_tiers: Option<Vec<String>>,
    pub stale: Option<bool>,
    #[napi(ts_type = "Array<\"strict\" | \"degraded\">")]
    pub conformance: Option<Vec<String>>,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct SearchBoost {
    pub resource: Option<f64>,
    pub title: Option<f64>,
    pub heading: Option<f64>,
    pub description: Option<f64>,
    pub tags: Option<f64>,
    #[napi(js_name = "type")]
    pub document_type: Option<f64>,
    pub sources: Option<f64>,
    pub body: Option<f64>,
}

#[napi(object, object_to_js = false)]
#[derive(Clone, Debug)]
pub struct SearchOptions {
    pub limit: Option<f64>,
    #[napi(js_name = "snippetLength")]
    pub snippet_length: Option<f64>,
    #[napi(js_name = "where")]
    pub where_filter: Option<SearchWhere>,
    #[napi(js_name = "asOf")]
    pub as_of: Option<DateTime<Utc>>,
    #[napi(js_name = "match", ts_type = "\"any\" | \"all\"")]
    pub match_mode: Option<String>,
    #[napi(
        ts_type = "Array<\"resource\" | \"title\" | \"heading\" | \"description\" | \"tags\" | \"type\" | \"sources\" | \"body\">"
    )]
    pub fields: Option<Vec<String>>,
    pub boost: Option<SearchBoost>,
    pub fuzzy: Option<Either<bool, f64>>,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct SearchHit {
    #[napi(js_name = "documentId")]
    pub document_id: String,
    pub title: String,
    #[napi(js_name = "sectionId")]
    pub section_id: String,
    pub score: f64,
    #[napi(ts_type = "\"strict\" | \"degraded\"")]
    pub conformance: String,
    #[napi(
        js_name = "matchedFields",
        ts_type = "Array<\"resource\" | \"title\" | \"heading\" | \"description\" | \"tags\" | \"type\" | \"sources\" | \"body\">"
    )]
    pub matched_fields: Vec<String>,
    #[napi(js_name = "headingPath")]
    pub heading_path: String,
    pub path: String,
    #[napi(js_name = "startLine")]
    pub start_line: u32,
    #[napi(js_name = "endLine")]
    pub end_line: u32,
    pub snippet: String,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct DegradedDocument {
    #[napi(js_name = "documentId")]
    pub document_id: String,
    pub path: String,
    pub diagnostics: Vec<Diagnostic>,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct Suggestion {
    pub suggestion: String,
    pub terms: Vec<String>,
    pub score: f64,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct IndexDocumentStats {
    pub total: f64,
    pub strict: f64,
    pub degraded: f64,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct IndexTypeStats {
    #[napi(js_name = "type")]
    pub document_type: String,
    #[napi(js_name = "documentCount")]
    pub document_count: f64,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct IndexStatusStats {
    pub draft: f64,
    pub stable: f64,
    pub deprecated: f64,
    pub unclassified: f64,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct IndexTrustTierStats {
    pub unverified: f64,
    #[napi(js_name = "machineConfirmed")]
    pub machine_confirmed: f64,
    #[napi(js_name = "humanReviewed")]
    pub human_reviewed: f64,
    pub unclassified: f64,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct LogicalIndexStats {
    pub documents: IndexDocumentStats,
    pub types: Vec<IndexTypeStats>,
    pub statuses: IndexStatusStats,
    #[napi(js_name = "trustTiers")]
    pub trust_tiers: IndexTrustTierStats,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct IndexStorageStats {
    #[napi(ts_type = "\"in-memory-index-files\"")]
    pub kind: String,
    #[napi(js_name = "sizeInBytes")]
    pub size_in_bytes: f64,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct IndexStats {
    pub logical: LogicalIndexStats,
    pub storage: IndexStorageStats,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum SearchField {
    Resource,
    Title,
    Heading,
    Description,
    Tags,
    Type,
    Sources,
    Body,
}

impl SearchField {
    const ALL: [Self; 8] = [
        Self::Resource,
        Self::Title,
        Self::Heading,
        Self::Description,
        Self::Tags,
        Self::Type,
        Self::Sources,
        Self::Body,
    ];

    fn parse(value: &str) -> Option<Self> {
        match value {
            "resource" => Some(Self::Resource),
            "title" => Some(Self::Title),
            "heading" => Some(Self::Heading),
            "description" => Some(Self::Description),
            "tags" => Some(Self::Tags),
            "type" => Some(Self::Type),
            "sources" => Some(Self::Sources),
            "body" => Some(Self::Body),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Resource => "resource",
            Self::Title => "title",
            Self::Heading => "heading",
            Self::Description => "description",
            Self::Tags => "tags",
            Self::Type => "type",
            Self::Sources => "sources",
            Self::Body => "body",
        }
    }

    fn baseline_boost(self) -> f32 {
        match self {
            Self::Resource => 6.0,
            Self::Title => 5.0,
            Self::Heading => 4.0,
            Self::Description => 3.0,
            Self::Tags => 2.0,
            Self::Type => 1.5,
            Self::Sources | Self::Body => 1.0,
        }
    }
}

#[derive(Clone)]
struct Fields {
    section_id: Field,
    document_id: Field,
    conformance: Field,
    title: Field,
    path: Field,
    type_text: Field,
    type_exact: Field,
    tags_text: Field,
    tag_exact: Field,
    status: Field,
    stale_after_epoch: Field,
    staleness_classified: Field,
    trust_tier: Field,
    resource: Field,
    heading: Field,
    description: Field,
    sources: Field,
    body: Field,
    start_line: Field,
    end_line: Field,
}

impl Fields {
    fn searchable(&self, field: SearchField) -> Field {
        match field {
            SearchField::Resource => self.resource,
            SearchField::Title => self.title,
            SearchField::Heading => self.heading,
            SearchField::Description => self.description,
            SearchField::Tags => self.tags_text,
            SearchField::Type => self.type_text,
            SearchField::Sources => self.sources,
            SearchField::Body => self.body,
        }
    }
}

fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(LowerCaser)
        .build()
}

fn schema() -> (Schema, Fields) {
    schema_with_path_options(STORED.into())
}

fn schema_with_path_options(path_options: TextOptions) -> (Schema, Fields) {
    let mut builder = Schema::builder();
    let indexed = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(TOKENIZER)
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    let indexed_stored = indexed.clone().set_stored();

    let section_id = builder.add_text_field("section_id", STRING | STORED);
    let document_id = builder.add_text_field("document_id", STRING | STORED);
    let conformance = builder.add_text_field("conformance", STRING | STORED);
    let title = builder.add_text_field("title", indexed_stored.clone());
    let path = builder.add_text_field("path", path_options);
    let type_text = builder.add_text_field("type_text", indexed.clone());
    // Filter-only metadata is indexed but deliberately not stored. Search must
    // express these constraints inside Tantivy instead of reading every top hit
    // back from the document store and filtering in Rust.
    let type_exact = builder.add_text_field("type_exact", STRING);
    let tags_text = builder.add_text_field("tags_text", indexed.clone());
    let tag_exact = builder.add_text_field("tag_exact", STRING);
    let status = builder.add_text_field("status", STRING);
    // Epoch values have high cardinality. A fast field avoids expanding every
    // timestamp term up to `asOf` through the inverted index.
    let stale_after_epoch = builder.add_i64_field("stale_after_epoch", FAST);
    let staleness_classified = builder.add_u64_field("staleness_classified", INDEXED);
    let trust_tier = builder.add_text_field("trust_tier", STRING);
    let resource = builder.add_text_field("resource", indexed.clone());
    let heading = builder.add_text_field("heading", indexed_stored.clone());
    let description = builder.add_text_field("description", indexed.clone());
    let sources = builder.add_text_field("sources", indexed.clone());
    let body = builder.add_text_field("body", indexed_stored);
    let start_line = builder.add_u64_field("start_line", STORED);
    let end_line = builder.add_u64_field("end_line", STORED);

    (
        builder.build(),
        Fields {
            section_id,
            document_id,
            conformance,
            title,
            path,
            type_text,
            type_exact,
            tags_text,
            tag_exact,
            status,
            stale_after_epoch,
            staleness_classified,
            trust_tier,
            resource,
            heading,
            description,
            sources,
            body,
            start_line,
            end_line,
        },
    )
}

#[derive(Clone, Debug, Default)]
struct ResolvedWhere {
    // Deterministic ordering makes the generated term sets stable in tests and
    // query explanations. Filter semantics remain exact and case-sensitive.
    types: Option<BTreeSet<String>>,
    tags_any: Option<BTreeSet<String>>,
    bundles_any: Option<BundleIds>,
    statuses: Option<BTreeSet<String>>,
    trust_tiers: Option<BTreeSet<String>>,
    stale: Option<bool>,
    conformance: Option<BTreeSet<String>>,
}

#[derive(Clone, Debug)]
struct ResolvedOptions {
    limit: usize,
    snippet_length: usize,
    where_filter: ResolvedWhere,
    as_of_epoch: i64,
    match_all: bool,
    fields: Vec<SearchField>,
    boosts: HashMap<SearchField, f32>,
    fuzzy_ratio: f64,
}

#[derive(Clone, Debug)]
struct QueryPlan {
    terms: Vec<String>,
    options: ResolvedOptions,
}

fn invalid_options(message: impl Into<String>) -> Error {
    Error::new(
        Status::InvalidArg,
        format!("[ERR_OKF_INVALID_SEARCH_OPTIONS] {}", message.into()),
    )
}

fn nonempty_set(values: Option<Vec<String>>) -> Option<BTreeSet<String>> {
    values.and_then(|values| {
        let set: BTreeSet<_> = values.into_iter().collect();
        (!set.is_empty()).then_some(set)
    })
}

fn validate_vocab(
    name: &str,
    values: &Option<BTreeSet<String>>,
    allowed: &[&str],
) -> NapiResult<()> {
    if let Some(values) = values {
        for value in values {
            if !allowed.contains(&value.as_str()) {
                return Err(invalid_options(format!("unknown {name} `{value}`")));
            }
        }
    }
    Ok(())
}

fn resolve_where(value: Option<SearchWhere>) -> NapiResult<ResolvedWhere> {
    let resolved = value.map_or_else(ResolvedWhere::default, |value| ResolvedWhere {
        types: nonempty_set(value.types),
        tags_any: nonempty_set(value.tags_any),
        bundles_any: value.bundles_any,
        statuses: nonempty_set(value.statuses),
        trust_tiers: nonempty_set(value.trust_tiers),
        stale: value.stale,
        conformance: nonempty_set(value.conformance),
    });
    validate_vocab(
        "status",
        &resolved.statuses,
        &["draft", "stable", "deprecated"],
    )?;
    validate_vocab(
        "trust tier",
        &resolved.trust_tiers,
        &["unverified", "machine-confirmed", "human-reviewed"],
    )?;
    validate_vocab(
        "conformance",
        &resolved.conformance,
        &["strict", "degraded"],
    )?;
    Ok(resolved)
}

fn boost_value(boost: &Option<SearchBoost>, field: SearchField) -> Option<f64> {
    boost.as_ref().and_then(|boost| match field {
        SearchField::Resource => boost.resource,
        SearchField::Title => boost.title,
        SearchField::Heading => boost.heading,
        SearchField::Description => boost.description,
        SearchField::Tags => boost.tags,
        SearchField::Type => boost.document_type,
        SearchField::Sources => boost.sources,
        SearchField::Body => boost.body,
    })
}

fn validate_option_keys(object: &Object<'_>, location: &str, allowed: &[&str]) -> NapiResult<()> {
    let names = object
        .get_all_property_names(
            KeyCollectionMode::OwnOnly,
            KeyFilter::Enumerable,
            KeyConversion::NumbersToStrings,
        )
        .map_err(|error| invalid_options(format!("could not inspect {location}: {error}")))?;
    let length = names
        .get_array_length()
        .map_err(|error| invalid_options(format!("could not inspect {location}: {error}")))?;
    for index in 0..length {
        let key = names
            .get_element::<String>(index)
            .map_err(|_| invalid_options(format!("unknown {location} symbol key")))?;
        if !allowed.contains(&key.as_str()) {
            return Err(invalid_options(format!("unknown {location} key `{key}`")));
        }
    }
    Ok(())
}

fn validate_nested_option_keys(
    object: &Object<'_>,
    property: &str,
    location: &str,
    allowed: &[&str],
) -> NapiResult<()> {
    let Some(value) = object.get::<Unknown<'_>>(property)? else {
        return Ok(());
    };
    if value.get_type()? != ValueType::Object || value.is_array()? {
        return Err(invalid_options(format!("{location} must be an object")));
    }
    let nested = unsafe { value.cast::<Object<'_>>() }?;
    validate_option_keys(&nested, location, allowed)?;
    Ok(())
}

fn parse_search_options(options: Option<Object<'_>>) -> NapiResult<Option<SearchOptions>> {
    let Some(object) = options else {
        return Ok(None);
    };
    validate_option_keys(
        &object,
        "search option",
        &[
            "limit",
            "snippetLength",
            "where",
            "asOf",
            "match",
            "fields",
            "boost",
            "fuzzy",
        ],
    )?;
    validate_nested_option_keys(
        &object,
        "where",
        "where",
        &[
            "types",
            "tagsAny",
            "bundlesAny",
            "statuses",
            "trustTiers",
            "stale",
            "conformance",
        ],
    )?;
    validate_nested_option_keys(
        &object,
        "boost",
        "boost",
        &[
            "resource",
            "title",
            "heading",
            "description",
            "tags",
            "type",
            "sources",
            "body",
        ],
    )?;
    Ok(Some(unsafe {
        SearchOptions::from_napi_value(object.value().env, object.raw())?
    }))
}

fn resolve_options(options: Option<SearchOptions>) -> NapiResult<ResolvedOptions> {
    let options = options.unwrap_or(SearchOptions {
        limit: None,
        snippet_length: None,
        where_filter: None,
        as_of: None,
        match_mode: None,
        fields: None,
        boost: None,
        fuzzy: None,
    });

    let match_all = match options.match_mode.as_deref().unwrap_or("any") {
        "any" => false,
        "all" => true,
        _ => return Err(invalid_options("match must be `any` or `all`")),
    };

    let fields = match options.fields {
        None => SearchField::ALL.to_vec(),
        Some(values) if values.is_empty() => {
            return Err(invalid_options("fields must be a non-empty array"));
        }
        Some(values) => {
            let mut seen = HashSet::new();
            let mut result = Vec::new();
            for value in values {
                let field = SearchField::parse(&value)
                    .ok_or_else(|| invalid_options(format!("unknown field `{value}`")))?;
                if seen.insert(field) {
                    result.push(field);
                }
            }
            result
        }
    };

    let fuzzy_ratio = match options.fuzzy {
        None | Some(Either::A(false)) => 0.0,
        Some(Either::A(true)) => 0.2,
        Some(Either::B(value)) => {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(invalid_options("fuzzy must be between 0 and 1"));
            }
            value
        }
    };

    let mut boosts = HashMap::new();
    for field in SearchField::ALL {
        let value = boost_value(&options.boost, field).unwrap_or(field.baseline_boost() as f64);
        if !value.is_finite() || !(0.1..=10.0).contains(&value) {
            return Err(invalid_options(format!(
                "boost.{} must be between 0.1 and 10",
                field.name()
            )));
        }
        boosts.insert(field, value as f32);
    }

    let limit = options.limit.unwrap_or(10.0);
    if !limit.is_finite() || limit < 0.0 || limit.fract() != 0.0 || limit > usize::MAX as f64 {
        return Err(invalid_options(
            "limit must be a finite non-negative integer",
        ));
    }

    let snippet_length = options
        .snippet_length
        .unwrap_or(DEFAULT_SNIPPET_LENGTH as f64);
    if !snippet_length.is_finite()
        || snippet_length <= 0.0
        || snippet_length.fract() != 0.0
        || snippet_length > MAX_SAFE_INTEGER as f64
        || snippet_length > usize::MAX as f64
    {
        return Err(invalid_options(
            "snippetLength must be a finite positive integer",
        ));
    }

    Ok(ResolvedOptions {
        limit: limit as usize,
        snippet_length: snippet_length as usize,
        where_filter: resolve_where(options.where_filter)?,
        as_of_epoch: options.as_of.unwrap_or_else(Utc::now).timestamp_millis(),
        match_all,
        fields,
        boosts,
        fuzzy_ratio,
    })
}

fn tokenize(text: &str) -> Vec<String> {
    let mut analyzer = analyzer();
    let mut stream = analyzer.token_stream(text);
    let mut terms = Vec::new();
    while stream.advance() {
        terms.push(stream.token().text.clone());
    }
    terms
}

fn fuzzy_distance(term: &str, ratio: f64) -> u8 {
    if ratio == 0.0 {
        return 0;
    }
    ((term.chars().count() as f64 * ratio).round() as u8).clamp(1, 2)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TermMatchOptions {
    distance: u8,
    prefix: bool,
}

fn term_match_options(text: &str, ratio: f64, final_term: bool) -> TermMatchOptions {
    TermMatchOptions {
        distance: fuzzy_distance(text, ratio),
        prefix: final_term && text.chars().count() >= 3,
    }
}

fn fuzzy_builder(distance: u8) -> &'static LevenshteinAutomatonBuilder {
    match distance {
        1 => DISTANCE_ONE_BUILDER
            .get_or_init(|| LevenshteinAutomatonBuilder::new(1, TRANSPOSITION_COST_ONE)),
        2 => DISTANCE_TWO_BUILDER
            .get_or_init(|| LevenshteinAutomatonBuilder::new(2, TRANSPOSITION_COST_ONE)),
        _ => panic!("unsupported fuzzy distance {distance}"),
    }
}

enum SnippetTerm<'a> {
    Exact(&'a str),
    Prefix(&'a str),
    Fuzzy(DFA),
}

impl SnippetTerm<'_> {
    fn accepts(&self, token: &str) -> bool {
        match self {
            Self::Exact(term) => token == *term,
            Self::Prefix(term) => token.starts_with(term),
            Self::Fuzzy(dfa) => matches!(dfa.eval(token.as_bytes()), Distance::Exact(_)),
        }
    }
}

fn build_snippet_terms<F>(plan: &QueryPlan, mut on_dfa_build: F) -> Vec<SnippetTerm<'_>>
where
    F: FnMut(),
{
    if plan.terms.is_empty() {
        return Vec::new();
    }
    let final_index = plan.terms.len() - 1;
    plan.terms
        .iter()
        .enumerate()
        .map(|(index, term)| {
            let options = term_match_options(term, plan.options.fuzzy_ratio, index == final_index);
            match (options.distance, options.prefix) {
                (0, false) => SnippetTerm::Exact(term),
                (0, true) => SnippetTerm::Prefix(term),
                (distance, false) => {
                    on_dfa_build();
                    SnippetTerm::Fuzzy(fuzzy_builder(distance).build_dfa(term))
                }
                (distance, true) => {
                    on_dfa_build();
                    SnippetTerm::Fuzzy(fuzzy_builder(distance).build_prefix_dfa(term))
                }
            }
        })
        .collect()
}

fn snippet_terms(plan: &QueryPlan) -> Vec<SnippetTerm<'_>> {
    build_snippet_terms(plan, || {})
}

fn scan_snippet_anchor<F, G>(
    text: &str,
    terms: &[SnippetTerm<'_>],
    mut on_token: F,
    mut on_matcher_evaluation: G,
) -> Option<usize>
where
    F: FnMut(),
    G: FnMut(),
{
    if terms.is_empty() {
        return None;
    }
    let mut text_analyzer = analyzer();
    let mut stream = text_analyzer.token_stream(text);
    while stream.advance() {
        on_token();
        let token = stream.token();
        if token.text.len() > MAX_TOKEN_LEN {
            continue;
        }
        if terms.iter().any(|term| {
            on_matcher_evaluation();
            term.accepts(&token.text)
        }) {
            return Some(token.offset_from);
        }
    }
    None
}

fn snippet_anchor(text: &str, terms: &[SnippetTerm<'_>]) -> Option<usize> {
    scan_snippet_anchor(text, terms, || {}, || {})
}

#[cfg(test)]
fn reset_snippet_work() {
    SNIPPET_WORK.with(|work| *work.borrow_mut() = SnippetWorkCounters::default());
}

#[cfg(test)]
fn snippet_work() -> SnippetWorkCounters {
    SNIPPET_WORK.with(|work| work.borrow().clone())
}

#[cfg(test)]
fn snippet_terms_counted(plan: &QueryPlan) -> Vec<SnippetTerm<'_>> {
    let mut dfa_builds = 0;
    let terms = build_snippet_terms(plan, || dfa_builds += 1);
    SNIPPET_WORK.with(|work| {
        let mut work = work.borrow_mut();
        work.preparations += 1;
        work.dfa_builds += dfa_builds;
    });
    terms
}

#[cfg(test)]
fn snippet_anchor_counted(identity: &str, text: &str, terms: &[SnippetTerm<'_>]) -> Option<usize> {
    let mut token_visits = 0;
    let mut matcher_evaluations = 0;
    let anchor = scan_snippet_anchor(
        text,
        terms,
        || token_visits += 1,
        || matcher_evaluations += 1,
    );
    if !terms.is_empty() {
        SNIPPET_WORK.with(|work| {
            let mut work = work.borrow_mut();
            work.body_scans += 1;
            work.scanned_sections.push(identity.to_owned());
            work.token_visits += token_visits;
            work.matcher_evaluations += matcher_evaluations;
        });
    }
    anchor
}

// The actual branch builder is kept separate so the string is available for
// the fuzzy ratio → discrete edit-distance mapping.
fn field_term_query_text(
    plan: &QueryPlan,
    fields: &Fields,
    field: SearchField,
    text: &str,
    final_term: bool,
    apply_field_boost: bool,
) -> Box<dyn Query> {
    let term = Term::from_field_text(fields.searchable(field), text);
    let mut alternatives: Vec<Box<dyn Query>> = vec![Box::new(TermQuery::new(
        term.clone(),
        IndexRecordOption::WithFreqs,
    ))];
    let options = term_match_options(text, plan.options.fuzzy_ratio, final_term);

    if options.distance > 0 {
        alternatives.push(Box::new(BoostQuery::new(
            Box::new(FuzzyTermQuery::new(
                term.clone(),
                options.distance,
                TRANSPOSITION_COST_ONE,
            )),
            0.70,
        )));
    }
    if options.prefix {
        alternatives.push(Box::new(BoostQuery::new(
            Box::new(FuzzyTermQuery::new_prefix(
                term,
                options.distance,
                TRANSPOSITION_COST_ONE,
            )),
            0.50,
        )));
    }

    let mut query: Box<dyn Query> = if alternatives.len() == 1 {
        alternatives.pop().expect("exact query")
    } else {
        // Exact, fuzzy, and prefix are alternative interpretations of one
        // term/field match. Disjunction-max avoids triple-counting an exact
        // term that also satisfies the fuzzy and prefix branches.
        Box::new(DisjunctionMaxQuery::new(alternatives))
    };
    if apply_field_boost {
        query = Box::new(BoostQuery::new(
            query,
            *plan.options.boosts.get(&field).expect("resolved boost"),
        ));
    }
    query
}

fn exact_values_query(field: Field, values: &BTreeSet<String>) -> Box<dyn Query> {
    Box::new(TermSetQuery::new(
        values
            .iter()
            .map(|value| Term::from_field_text(field, value)),
    ))
}

fn classified_query(fields: &Fields) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_u64(fields.staleness_classified, 1),
        IndexRecordOption::Basic,
    ))
}

fn stale_at_or_before_query(fields: &Fields, as_of_epoch: i64) -> Box<dyn Query> {
    Box::new(FastFieldRangeQuery::new(
        Bound::Unbounded,
        Bound::Included(Term::from_field_i64(fields.stale_after_epoch, as_of_epoch)),
    ))
}

fn build_filter_query(
    filter: &ResolvedWhere,
    fields: &Fields,
    as_of_epoch: i64,
) -> Option<Box<dyn Query>> {
    let mut clauses: Vec<Box<dyn Query>> = Vec::new();

    if let Some(values) = &filter.types {
        clauses.push(exact_values_query(fields.type_exact, values));
    }
    if let Some(values) = &filter.tags_any {
        clauses.push(exact_values_query(fields.tag_exact, values));
    }
    if let Some(BundleIds(ids)) = &filter.bundles_any {
        if ids.is_empty() {
            return Some(Box::new(EmptyQuery));
        }
        // The indexed documentId is one raw term. In lexicographic byte order
        // ["bundle/", "bundle0") matches exactly the first component, including
        // nested paths, since '/' is immediately before '0' in ASCII.
        let bundles = ids.iter().map(|id| {
            Box::new(InvertedIndexRangeQuery::new(
                Bound::Included(Term::from_field_text(fields.document_id, &format!("{id}/"))),
                Bound::Excluded(Term::from_field_text(fields.document_id, &format!("{id}0"))),
            )) as Box<dyn Query>
        });
        clauses.push(Box::new(BooleanQuery::union(bundles.collect())));
    }
    if let Some(values) = &filter.statuses {
        clauses.push(exact_values_query(fields.status, values));
    }
    if let Some(values) = &filter.trust_tiers {
        clauses.push(exact_values_query(fields.trust_tier, values));
    }
    if let Some(values) = &filter.conformance {
        clauses.push(exact_values_query(fields.conformance, values));
    }
    if let Some(wants_stale) = filter.stale {
        let stale_query = stale_at_or_before_query(fields, as_of_epoch);
        let stale_clause: Box<dyn Query> = if wants_stale {
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, classified_query(fields)),
                (Occur::Must, stale_query),
            ]))
        } else {
            // `stale: false` means explicitly classified and not stale at
            // `asOf`. Missing staleAfterEpoch therefore matches false, while
            // unclassified degraded sections match neither stale branch.
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, classified_query(fields)),
                (Occur::MustNot, stale_query),
            ]))
        };
        clauses.push(stale_clause);
    }

    match clauses.len() {
        0 => None,
        1 => clauses.pop(),
        _ => Some(Box::new(BooleanQuery::intersection(clauses))),
    }
}

fn field_probe(plan: &QueryPlan, fields: &Fields, field: SearchField) -> Box<dyn Query> {
    let final_index = plan.terms.len() - 1;
    let clauses: Vec<Box<dyn Query>> = plan
        .terms
        .iter()
        .enumerate()
        .map(|(index, term)| {
            field_term_query_text(plan, fields, field, term, index == final_index, false)
        })
        .collect();
    Box::new(BooleanQuery::union(clauses))
}

#[derive(Debug, ThisError)]
enum EngineError {
    #[error("[ERR_OKF_INVALID_PREPARED_DOCUMENT] {0}")]
    Invalid(String),
    #[error("stored index invariant failed: {0}")]
    StoredInvariant(String),
    #[error("[ERR_OKF_INDEX_UNUSABLE] {0}")]
    Poisoned(String),
    #[error("[ERR_OKF_NATIVE] {0}")]
    UnsafeInteger(String),
    #[error("[ERR_OKF_NATIVE] {0}")]
    Tantivy(#[from] tantivy::TantivyError),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct DocumentState {
    document_id: String,
    path: String,
    document_type: String,
    conformance: String,
    diagnostics: Vec<Diagnostic>,
    status: Option<String>,
    trust_tier: Option<String>,
    section_ids: BTreeSet<String>,
    section_count: usize,
}

impl From<&PreparedDocument> for DocumentState {
    fn from(value: &PreparedDocument) -> Self {
        Self {
            document_id: value.document_id.clone(),
            path: value.path.clone(),
            document_type: value.document_type.clone(),
            conformance: value.conformance.clone(),
            diagnostics: value.diagnostics.clone(),
            status: value.status.clone(),
            trust_tier: value.trust_tier.clone(),
            section_ids: value
                .sections
                .iter()
                .map(|section| section.section_id.clone())
                .collect(),
            section_count: value.sections.len(),
        }
    }
}

#[derive(Clone)]
struct Record {
    address: DocAddress,
    document_id: String,
    title: String,
    section_id: String,
    conformance: String,
    heading_path: String,
    path: String,
    start_line: u32,
    end_line: u32,
    text: String,
}

#[derive(Clone)]
struct Candidate {
    score: Score,
    record: Record,
}

// Retain every live match without reserving storage for the corpus.
struct MatchScores;

struct SegmentMatchScores {
    ordinal: SegmentOrdinal,
    matches: Vec<(Score, DocAddress)>,
}

impl Collector for MatchScores {
    type Fruit = Vec<(Score, DocAddress)>;
    type Child = SegmentMatchScores;

    fn for_segment(
        &self,
        ordinal: SegmentOrdinal,
        _reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        Ok(SegmentMatchScores {
            ordinal,
            matches: Vec::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        true
    }

    fn collect_segment(
        &self,
        weight: &dyn tantivy::query::Weight,
        ordinal: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<<Self::Child as SegmentCollector>::Fruit> {
        let mut child = self.for_segment(ordinal, reader)?;
        // Keep TopDocs(live)'s pinned score path. Its threshold never rises when
        // retaining all live matches; for_each can use different score arithmetic.
        let alive = reader.alive_bitset();
        weight.for_each_pruning(Score::MIN, reader, &mut |doc, score| {
            if alive.is_none_or(|bits| bits.is_alive(doc)) {
                child.collect(doc, score);
            }
            Score::MIN
        })?;
        Ok(child.harvest())
    }

    fn merge_fruits(
        &self,
        segment_fruits: Vec<<Self::Child as SegmentCollector>::Fruit>,
    ) -> tantivy::Result<Self::Fruit> {
        let mut matches: Vec<_> = segment_fruits.into_iter().flatten().collect();
        // Match Tantivy 0.26.1: descending partial score order, then address.
        matches.sort_unstable_by(|(left_score, left_address), (right_score, right_address)| {
            right_score
                .partial_cmp(left_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left_address.cmp(right_address))
        });
        Ok(matches)
    }
}

impl SegmentCollector for SegmentMatchScores {
    type Fruit = Vec<(Score, DocAddress)>;

    fn collect(&mut self, doc: DocId, score: Score) {
        self.matches
            .push((score, DocAddress::new(self.ordinal, doc)));
    }

    fn harvest(self) -> Self::Fruit {
        self.matches
    }
}

#[cfg(test)]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct SnippetWorkCounters {
    preparations: usize,
    dfa_builds: usize,
    body_scans: usize,
    scanned_sections: Vec<String>,
    token_visits: usize,
    matcher_evaluations: usize,
    matched_field_probes: usize,
    matched_field_probe_identities: Vec<(String, String)>,
}

#[cfg(test)]
thread_local! {
    static SNIPPET_WORK: RefCell<SnippetWorkCounters> = RefCell::new(SnippetWorkCounters::default());
}

#[cfg(test)]
#[derive(Default)]
struct SearchWorkCounters {
    collections: usize,
    materialization_windows: usize,
    stored_record_reads: Vec<DocAddress>,
    forward_dispatches: usize,
    fallback_dispatches: usize,
}

#[cfg(test)]
thread_local! {
    static SEARCH_WORK: RefCell<SearchWorkCounters> = RefCell::new(SearchWorkCounters::default());
    static FORWARD_BUILD_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FORWARD_BUILD_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn build_forward_fields(
    reader: &IndexReader,
    fields: &Fields,
    previous: Option<&forward_fields::ForwardFields>,
) -> tantivy::Result<forward_fields::ForwardFields> {
    #[cfg(test)]
    {
        FORWARD_BUILD_COUNT.with(|count| count.set(count.get() + 1));
        if FORWARD_BUILD_FAILURE.with(|fail| fail.replace(false)) {
            return Err(tantivy::TantivyError::InvalidArgument(
                "injected optional forward-view build failure".to_owned(),
            ));
        }
    }
    forward_fields::ForwardFields::build(reader, fields, previous)
}

struct Engine {
    _index: Index,
    // This is a clone of the directory passed to `_index`; RamDirectory clones
    // share the live file map, so telemetry observes the same files on demand.
    ram_directory: RamDirectory,
    reader: IndexReader,
    forward_fields: Option<forward_fields::ForwardFields>,
    writer: IndexWriter,
    fields: Fields,
    documents: BTreeMap<String, DocumentState>,
    poisoned: Mutex<Option<String>>,
    #[cfg(test)]
    count_results: std::collections::VecDeque<Result<usize, tantivy::TantivyError>>,
    #[cfg(test)]
    query_results: Mutex<std::collections::VecDeque<Result<(), tantivy::TantivyError>>>,
}

impl Engine {
    fn new(documents: Vec<PreparedDocument>) -> Result<Self, EngineError> {
        validate_set(&documents)?;
        let (schema, fields) = schema();
        let ram_directory = RamDirectory::create();
        let index = Index::create(ram_directory.clone(), schema, IndexSettings::default())?;
        index.tokenizers().register(TOKENIZER, analyzer());
        let mut writer = index.writer(WRITER_HEAP_BYTES)?;
        let mut states = BTreeMap::new();
        for document in &documents {
            add_document(&writer, &fields, document)?;
            states.insert(document.document_id.clone(), DocumentState::from(document));
        }
        writer.commit()?;
        let reader: IndexReader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        reader.reload()?;
        let forward_fields = build_forward_fields(&reader, &fields, None).ok();
        Ok(Self {
            _index: index,
            ram_directory,
            reader,
            forward_fields,
            writer,
            fields,
            documents: states,
            poisoned: Mutex::new(None),
            #[cfg(test)]
            count_results: std::collections::VecDeque::new(),
            #[cfg(test)]
            query_results: Mutex::new(std::collections::VecDeque::new()),
        })
    }

    fn usable(&self) -> Result<(), EngineError> {
        self.poisoned
            .lock()
            .as_ref()
            .map_or(Ok(()), |cause| Err(EngineError::Poisoned(cause.clone())))
    }

    fn poison<T>(&self, cause: impl Into<String>) -> Result<T, EngineError> {
        let cause = cause.into();
        *self.poisoned.lock() = Some(cause.clone());
        Err(EngineError::Poisoned(cause))
    }

    fn count(&mut self, document_id: &str) -> Result<usize, EngineError> {
        #[cfg(test)]
        if let Some(result) = self.count_results.pop_front() {
            return result.map_err(EngineError::Tantivy);
        }

        let query = TermQuery::new(
            Term::from_field_text(self.fields.document_id, document_id),
            IndexRecordOption::Basic,
        );
        Ok(self.reader.searcher().search(&query, &Count)?)
    }

    fn verify_count(&mut self, document_id: &str, expected: usize) -> Result<(), EngineError> {
        let actual = self.count(document_id)?;
        if actual == expected {
            return Ok(());
        }
        self.poison(format!(
            "document `{document_id}` owns {actual} sections; state expects {expected}"
        ))
    }

    fn verify_post_commit_count(
        &mut self,
        document_id: &str,
        expected: usize,
    ) -> Result<(), EngineError> {
        match self.count(document_id) {
            Ok(actual) if actual == expected => Ok(()),
            Ok(actual) => self.poison(format!(
                "post-commit verification found {actual} sections for document `{document_id}`; expected {expected}"
            )),
            Err(error) => self.poison(format!(
                "post-commit verification failed for document `{document_id}`: {error}"
            )),
        }
    }

    fn commit(&mut self, operation: &str) -> Result<(), EngineError> {
        if let Err(error) = self.writer.commit() {
            return self.poison(format!("{operation} commit failed: {error}"));
        }
        if let Err(error) = self.reader.reload() {
            return self.poison(format!("{operation} reload failed: {error}"));
        }
        self.forward_fields =
            build_forward_fields(&self.reader, &self.fields, self.forward_fields.as_ref()).ok();
        Ok(())
    }

    fn ingest(&mut self, document: PreparedDocument) -> Result<(), EngineError> {
        self.usable()?;
        validate_document(&document)?;

        if let Some(existing) = self.documents.get(&document.document_id)
            && existing.path != document.path
        {
            return Err(EngineError::Invalid(format!(
                "replacement documentId `{}` changed path from `{}` to `{}`",
                document.document_id, existing.path, document.path
            )));
        }
        if let Some(conflict) = self
            .documents
            .values()
            .find(|state| state.document_id != document.document_id && state.path == document.path)
        {
            return Err(EngineError::Invalid(format!(
                "path `{}` is already owned by documentId `{}`",
                document.path, conflict.document_id
            )));
        }
        for section in &document.sections {
            if let Some(conflict) = self.documents.values().find(|state| {
                state.document_id != document.document_id
                    && state.section_ids.contains(&section.section_id)
            }) {
                return Err(EngineError::Invalid(format!(
                    "sectionId `{}` is already owned by documentId `{}`",
                    section.section_id, conflict.document_id
                )));
            }
        }

        let previous = self
            .documents
            .get(&document.document_id)
            .map_or(0, |state| state.section_count);
        self.verify_count(&document.document_id, previous)?;

        self.writer.delete_term(Term::from_field_text(
            self.fields.document_id,
            &document.document_id,
        ));
        if let Err(error) = add_document(&self.writer, &self.fields, &document) {
            return self.poison(format!(
                "replacement `{}` could not be staged: {error}",
                document.document_id
            ));
        }
        self.commit(&format!("replace `{}`", document.document_id))?;
        let count = document.sections.len();
        self.documents
            .insert(document.document_id.clone(), DocumentState::from(&document));
        self.verify_post_commit_count(&document.document_id, count)
    }

    fn remove(&mut self, document_id: &str) -> Result<bool, EngineError> {
        self.usable()?;
        let Some(existing) = self.documents.get(document_id).cloned() else {
            self.verify_count(document_id, 0)?;
            return Ok(false);
        };
        self.verify_count(document_id, existing.section_count)?;
        self.writer
            .delete_term(Term::from_field_text(self.fields.document_id, document_id));
        self.commit(&format!("remove `{document_id}`"))?;
        self.documents.remove(document_id);
        self.verify_post_commit_count(document_id, 0)?;
        Ok(true)
    }

    fn index_stats(&self) -> Result<IndexStats, EngineError> {
        self.usable()?;

        let mut strict = 0usize;
        let mut degraded = 0usize;
        let mut type_counts = BTreeMap::<String, usize>::new();
        let mut draft = 0usize;
        let mut stable = 0usize;
        let mut deprecated = 0usize;
        let mut status_unclassified = 0usize;
        let mut unverified = 0usize;
        let mut machine_confirmed = 0usize;
        let mut human_reviewed = 0usize;
        let mut trust_unclassified = 0usize;

        for state in self.documents.values() {
            match state.conformance.as_str() {
                "strict" => strict += 1,
                "degraded" => degraded += 1,
                _ => {}
            }
            *type_counts.entry(state.document_type.clone()).or_default() += 1;

            match state.status.as_deref() {
                Some("draft") => draft += 1,
                Some("stable") => stable += 1,
                Some("deprecated") => deprecated += 1,
                _ => status_unclassified += 1,
            }
            match state.trust_tier.as_deref() {
                Some("unverified") => unverified += 1,
                Some("machine-confirmed") => machine_confirmed += 1,
                Some("human-reviewed") => human_reviewed += 1,
                _ => trust_unclassified += 1,
            }
        }

        Ok(IndexStats {
            logical: LogicalIndexStats {
                documents: IndexDocumentStats {
                    total: usize_to_js_number(self.documents.len(), "document total")?,
                    strict: usize_to_js_number(strict, "strict document count")?,
                    degraded: usize_to_js_number(degraded, "degraded document count")?,
                },
                types: type_counts
                    .into_iter()
                    .map(|(document_type, document_count)| {
                        Ok(IndexTypeStats {
                            document_type,
                            document_count: usize_to_js_number(
                                document_count,
                                "per-type document count",
                            )?,
                        })
                    })
                    .collect::<Result<Vec<_>, EngineError>>()?,
                statuses: IndexStatusStats {
                    draft: usize_to_js_number(draft, "draft document count")?,
                    stable: usize_to_js_number(stable, "stable document count")?,
                    deprecated: usize_to_js_number(deprecated, "deprecated document count")?,
                    unclassified: usize_to_js_number(
                        status_unclassified,
                        "unclassified status count",
                    )?,
                },
                trust_tiers: IndexTrustTierStats {
                    unverified: usize_to_js_number(unverified, "unverified document count")?,
                    machine_confirmed: usize_to_js_number(
                        machine_confirmed,
                        "machine-confirmed document count",
                    )?,
                    human_reviewed: usize_to_js_number(
                        human_reviewed,
                        "human-reviewed document count",
                    )?,
                    unclassified: usize_to_js_number(
                        trust_unclassified,
                        "unclassified trust-tier count",
                    )?,
                },
            },
            storage: IndexStorageStats {
                kind: "in-memory-index-files".to_owned(),
                size_in_bytes: usize_to_js_number(
                    self.ram_directory.total_mem_usage(),
                    "index file bytes",
                )?,
            },
        })
    }

    fn list_types(&self) -> Result<Vec<String>, EngineError> {
        self.usable()?;
        Ok(self
            .documents
            .values()
            .map(|state| state.document_type.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect())
    }

    fn list_degraded(&self) -> Result<Vec<DegradedDocument>, EngineError> {
        self.usable()?;
        let mut documents: Vec<_> = self
            .documents
            .values()
            .filter(|state| state.conformance == "degraded")
            .map(|state| DegradedDocument {
                document_id: state.document_id.clone(),
                path: state.path.clone(),
                diagnostics: state.diagnostics.clone(),
            })
            .collect();
        documents.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(documents)
    }

    fn search(&self, text: &str, options: Option<SearchOptions>) -> NapiResult<Vec<SearchHit>> {
        self.usable().map_err(native_error)?;
        match search_committed_impl(
            &self.reader.searcher(),
            &self.fields,
            self.forward_fields.as_ref(),
            text,
            options,
            #[cfg(test)]
            || self.query_results.lock().pop_front().unwrap_or(Ok(())),
        ) {
            Ok(hits) => Ok(hits),
            Err(CommittedSearchError::Index(EngineError::StoredInvariant(cause))) => {
                self.poison(cause).map_err(native_error)
            }
            Err(error) => Err(error.into_napi()),
        }
    }

    #[cfg(test)]
    fn selected_annotations(
        &self,
        searcher: &tantivy::Searcher,
        plan: &QueryPlan,
        selected: &[Candidate],
    ) -> Result<Vec<Vec<String>>, EngineError> {
        selected_annotations(
            searcher,
            &self.fields,
            self.forward_fields.as_ref(),
            plan,
            selected,
        )
    }
}

#[derive(Debug, ThisError)]
enum CommittedSearchError {
    #[error(transparent)]
    Options(Error),
    #[error(transparent)]
    Index(#[from] EngineError),
}

impl CommittedSearchError {
    fn into_napi(self) -> Error {
        match self {
            Self::Options(error) => error,
            Self::Index(EngineError::StoredInvariant(cause)) => {
                native_error(EngineError::Poisoned(cause))
            }
            Self::Index(error) => native_error(error),
        }
    }
}

/// Search one pinned committed generation, using postings when no matching forward table exists.
pub(crate) fn search_committed(
    searcher: &tantivy::Searcher,
    fields: &Fields,
    forward_fields: Option<&forward_fields::ForwardFields>,
    text: &str,
    options: Option<SearchOptions>,
) -> Result<Vec<SearchHit>, CommittedSearchError> {
    search_committed_impl(
        searcher,
        fields,
        forward_fields,
        text,
        options,
        #[cfg(test)]
        || Ok(()),
    )
}

fn search_committed_impl(
    searcher: &tantivy::Searcher,
    fields: &Fields,
    forward_fields: Option<&forward_fields::ForwardFields>,
    text: &str,
    options: Option<SearchOptions>,
    #[cfg(test)] before_collect: impl FnOnce() -> tantivy::Result<()>,
) -> Result<Vec<SearchHit>, CommittedSearchError> {
    let plan = QueryPlan {
        terms: tokenize(text.trim()),
        options: resolve_options(options).map_err(CommittedSearchError::Options)?,
    };
    if plan.terms.is_empty() || plan.options.limit == 0 {
        return Ok(Vec::new());
    }
    let query = build_query(&plan, fields).expect("non-empty query");
    let live = searcher.num_docs() as usize;
    if live == 0 {
        return Ok(Vec::new());
    }

    let mut fetch = plan
        .options
        .limit
        .saturating_mul(4)
        .max(FETCH_FLOOR)
        .min(live);
    #[cfg(test)]
    before_collect().map_err(EngineError::from)?;
    #[cfg(test)]
    SEARCH_WORK.with(|work| work.borrow_mut().collections += 1);
    let top = searcher
        .search(query.as_ref(), &MatchScores)
        .map_err(EngineError::from)?;
    // Tantivy 0.26.1 sorts by descending score, then DocAddress.
    // Widen the same immutable result, loading only its newly exposed suffix.
    let mut materialized = 0;
    let mut candidates = Vec::with_capacity(fetch.min(top.len()));
    let selected = loop {
        #[cfg(test)]
        SEARCH_WORK.with(|work| work.borrow_mut().materialization_windows += 1);
        let has_more = top.len() > fetch;
        for (score, address) in top.iter().take(fetch).skip(materialized).copied() {
            let record = read_record(searcher, fields, address)?;
            candidates.push(Candidate { score, record });
        }
        materialized = fetch.min(top.len());
        let ranked = collapse(candidates);
        let enough = ranked.len() >= plan.options.limit;
        let boundary = enough.then(|| ranked[plan.options.limit - 1].score);
        let next_score = top.get(fetch).map(|(score, _)| *score);
        let closed = matches!((boundary, next_score), (Some(a), Some(b)) if b < a)
            || matches!((boundary, next_score), (Some(_), None));
        if !has_more || (enough && closed) || fetch >= live {
            break ranked;
        }
        let next = fetch.saturating_mul(2).min(live);
        if next == fetch {
            break ranked;
        }
        // A discarded section cannot beat its document's retained winner later.
        candidates = ranked;
        fetch = next;
    };

    let selected = selected
        .into_iter()
        .take(plan.options.limit)
        .collect::<Vec<_>>();
    let snippet_terms = if selected.is_empty() || !plan.options.fields.contains(&SearchField::Body)
    {
        Vec::new()
    } else {
        #[cfg(test)]
        {
            snippet_terms_counted(&plan)
        }
        #[cfg(not(test))]
        {
            snippet_terms(&plan)
        }
    };

    let annotations = selected_annotations(searcher, fields, forward_fields, &plan, &selected)?;
    Ok(selected
        .into_iter()
        .zip(annotations)
        .map(|(candidate, fields)| to_hit(&plan, &snippet_terms, candidate, fields))
        .collect())
}

fn selected_annotations(
    searcher: &tantivy::Searcher,
    fields: &Fields,
    forward_fields: Option<&forward_fields::ForwardFields>,
    plan: &QueryPlan,
    selected: &[Candidate],
) -> Result<Vec<Vec<String>>, EngineError> {
    forward_fields::validate_selected_addresses(searcher, selected)?;
    if let Some(view) = forward_fields
        && view.matches_searcher(searcher)
    {
        #[cfg(test)]
        SEARCH_WORK.with(|work| work.borrow_mut().forward_dispatches += 1);
        view.matched_fields(searcher, plan, selected)
    } else {
        #[cfg(test)]
        SEARCH_WORK.with(|work| work.borrow_mut().fallback_dispatches += 1);
        forward_fields::batched_matched_fields(searcher, fields, plan, selected)
    }
}

fn validate_set(documents: &[PreparedDocument]) -> Result<(), EngineError> {
    let mut document_ids = HashSet::new();
    let mut paths = HashSet::new();
    let mut section_ids = HashSet::new();

    for document in documents {
        validate_document(document)?;
        if !document_ids.insert(document.document_id.as_str()) {
            return Err(EngineError::Invalid(format!(
                "duplicate documentId `{}`",
                document.document_id
            )));
        }
        if !paths.insert(document.path.as_str()) {
            return Err(EngineError::Invalid(format!(
                "duplicate path `{}`",
                document.path
            )));
        }
        for section in &document.sections {
            if !section_ids.insert(section.section_id.as_str()) {
                return Err(EngineError::Invalid(format!(
                    "duplicate sectionId `{}`",
                    section.section_id
                )));
            }
        }
    }
    Ok(())
}

fn usize_to_js_number(value: usize, metric: &str) -> Result<f64, EngineError> {
    if (value as u128) > MAX_SAFE_INTEGER {
        return Err(EngineError::UnsafeInteger(format!(
            "{metric} exceeds Number.MAX_SAFE_INTEGER: {value}"
        )));
    }
    Ok(value as f64)
}

fn is_valid_line_number(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0 && (1.0..=u32::MAX as f64).contains(&value)
}

fn validate_document(document: &PreparedDocument) -> Result<(), EngineError> {
    if document.document_id.trim().is_empty() {
        return Err(EngineError::Invalid("documentId must not be empty".into()));
    }
    if document.path.trim().is_empty() {
        return Err(EngineError::Invalid(format!(
            "document `{}` has an empty path",
            document.document_id
        )));
    }
    if document.document_type.trim().is_empty() {
        return Err(EngineError::Invalid(format!(
            "document `{}` has an empty type",
            document.document_id
        )));
    }
    if !matches!(document.conformance.as_str(), "strict" | "degraded") {
        return Err(EngineError::Invalid(format!(
            "document `{}` has invalid conformance `{}`",
            document.document_id, document.conformance
        )));
    }
    match document.conformance.as_str() {
        "strict" if !document.diagnostics.is_empty() => {
            return Err(EngineError::Invalid(format!(
                "strict document `{}` must not have diagnostics",
                document.document_id
            )));
        }
        "degraded" if document.diagnostics.is_empty() => {
            return Err(EngineError::Invalid(format!(
                "degraded document `{}` must have at least one diagnostic",
                document.document_id
            )));
        }
        _ => {}
    }
    if let Some(diagnostic) = document.diagnostics.iter().find(|diagnostic| {
        diagnostic.path != document.path
            || !matches!(diagnostic.code.as_str(), "ERR_OKF_PARSE" | "ERR_OKF_FIELD")
    }) {
        return Err(EngineError::Invalid(format!(
            "document `{}` has invalid diagnostic `{}` for path `{}`",
            document.document_id, diagnostic.code, diagnostic.path
        )));
    }
    if let Some(value) = document.stale_after_epoch
        && (!value.is_finite()
            || value.fract() != 0.0
            || value < i64::MIN as f64
            || value > i64::MAX as f64)
    {
        return Err(EngineError::Invalid(format!(
            "document `{}` has an invalid staleAfterEpoch",
            document.document_id
        )));
    }
    if !document.staleness_classified && document.stale_after_epoch.is_some() {
        return Err(EngineError::Invalid(format!(
            "document `{}` has an unclassified staleAfterEpoch",
            document.document_id
        )));
    }
    if document.conformance == "strict"
        && (document.status.is_none()
            || document.trust_tier.is_none()
            || !document.staleness_classified)
    {
        return Err(EngineError::Invalid(format!(
            "strict document `{}` requires classified status, trustTier, and staleness",
            document.document_id
        )));
    }
    if let Some(status) = document.status.as_deref()
        && !matches!(status, "draft" | "stable" | "deprecated")
    {
        return Err(EngineError::Invalid(format!(
            "document `{}` has invalid status `{status}`",
            document.document_id
        )));
    }
    if let Some(tier) = document.trust_tier.as_deref()
        && !matches!(tier, "unverified" | "machine-confirmed" | "human-reviewed")
    {
        return Err(EngineError::Invalid(format!(
            "document `{}` has invalid trustTier `{tier}`",
            document.document_id
        )));
    }
    if document.sections.is_empty() {
        return Err(EngineError::Invalid(format!(
            "document `{}` has no projected sections",
            document.document_id
        )));
    }

    let mut ids = HashSet::new();
    for section in &document.sections {
        if section.section_id.trim().is_empty() {
            return Err(EngineError::Invalid(format!(
                "document `{}` contains an empty sectionId",
                document.document_id
            )));
        }
        if !ids.insert(section.section_id.as_str()) {
            return Err(EngineError::Invalid(format!(
                "document `{}` repeats sectionId `{}`",
                document.document_id, section.section_id
            )));
        }
        if !is_valid_line_number(section.start_line)
            || !is_valid_line_number(section.end_line)
            || section.end_line < section.start_line
        {
            return Err(EngineError::Invalid(format!(
                "section `{}` has invalid line bounds {}..{}",
                section.section_id, section.start_line, section.end_line
            )));
        }
    }
    Ok(())
}

fn add_document(
    writer: &IndexWriter,
    fields: &Fields,
    document: &PreparedDocument,
) -> Result<(), EngineError> {
    for section in &document.sections {
        add_section(writer, fields, document, section)?;
    }
    Ok(())
}

fn add_section(
    writer: &IndexWriter,
    fields: &Fields,
    document: &PreparedDocument,
    section: &PreparedSection,
) -> Result<(), EngineError> {
    writer.add_document(section_document(fields, document, section))?;
    Ok(())
}

fn section_document(
    fields: &Fields,
    document: &PreparedDocument,
    section: &PreparedSection,
) -> TantivyDocument {
    // `validate_document` runs before storage construction in every caller.
    let start_line = section.start_line as u32;
    let end_line = section.end_line as u32;

    let mut doc = TantivyDocument::default();
    doc.add_text(fields.section_id, &section.section_id);
    doc.add_text(fields.document_id, &document.document_id);
    doc.add_text(fields.conformance, &document.conformance);
    doc.add_text(fields.title, &document.title);
    doc.add_text(fields.path, &document.path);
    doc.add_text(fields.type_text, &document.document_type);
    doc.add_text(fields.type_exact, &document.document_type);
    for tag in &document.tags {
        doc.add_text(fields.tags_text, tag);
        doc.add_text(fields.tag_exact, tag);
    }
    if let Some(status) = &document.status {
        doc.add_text(fields.status, status);
    }
    if let Some(epoch) = document.stale_after_epoch {
        doc.add_i64(fields.stale_after_epoch, epoch as i64);
    }
    // The positive marker is sufficient: missing means unclassified. Avoiding
    // a posting for the overwhelmingly uninteresting false value keeps this
    // filter field compact.
    if document.staleness_classified {
        doc.add_u64(fields.staleness_classified, 1);
    }
    if let Some(tier) = &document.trust_tier {
        doc.add_text(fields.trust_tier, tier);
    }
    doc.add_text(fields.resource, &document.resource);
    doc.add_text(fields.heading, &section.heading_path);
    doc.add_text(fields.description, &document.description);
    doc.add_text(fields.sources, &document.source_text);
    doc.add_text(fields.body, &section.text);
    doc.add_u64(fields.start_line, start_line as u64);
    doc.add_u64(fields.end_line, end_line as u64);
    doc
}

fn required_text(doc: &TantivyDocument, field: Field, name: &str) -> Result<String, EngineError> {
    doc.get_first(field)
        .and_then(|value| value.as_value().as_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            EngineError::StoredInvariant(format!(
                "stored Tantivy document is missing or has wrong type for text field `{name}`"
            ))
        })
}

fn required_u64(doc: &TantivyDocument, field: Field, name: &str) -> Result<u64, EngineError> {
    doc.get_first(field)
        .and_then(|value| value.as_value().as_u64())
        .ok_or_else(|| {
            EngineError::StoredInvariant(format!(
                "stored Tantivy document is missing or has wrong type for u64 field `{name}`"
            ))
        })
}

fn read_record(
    searcher: &tantivy::Searcher,
    fields: &Fields,
    address: DocAddress,
) -> Result<Record, EngineError> {
    #[cfg(test)]
    SEARCH_WORK.with(|work| work.borrow_mut().stored_record_reads.push(address));
    let doc = searcher.doc::<TantivyDocument>(address)?;
    let start_line = required_u64(&doc, fields.start_line, "start_line")?;
    let end_line = required_u64(&doc, fields.end_line, "end_line")?;
    Ok(Record {
        address,
        document_id: required_text(&doc, fields.document_id, "document_id")?,
        title: required_text(&doc, fields.title, "title")?,
        section_id: required_text(&doc, fields.section_id, "section_id")?,
        conformance: required_text(&doc, fields.conformance, "conformance")?,
        heading_path: required_text(&doc, fields.heading, "heading")?,
        path: required_text(&doc, fields.path, "path")?,
        start_line: u32::try_from(start_line)
            .map_err(|_| EngineError::StoredInvariant("stored start_line exceeds u32".into()))?,
        end_line: u32::try_from(end_line)
            .map_err(|_| EngineError::StoredInvariant("stored end_line exceeds u32".into()))?,
        text: required_text(&doc, fields.body, "body")?,
    })
}

fn conformance_rank(value: &str) -> u8 {
    if value == "strict" { 0 } else { 1 }
}

fn compare_candidates(left: &Candidate, right: &Candidate) -> std::cmp::Ordering {
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| {
            conformance_rank(&left.record.conformance)
                .cmp(&conformance_rank(&right.record.conformance))
        })
        .then_with(|| left.record.section_id.cmp(&right.record.section_id))
}

fn collapse(mut candidates: Vec<Candidate>) -> Vec<Candidate> {
    candidates.sort_by(compare_candidates);
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|candidate| seen.insert(candidate.record.document_id.clone()))
        .collect()
}

fn floor_char_boundary(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn snippet_start(text: &str, match_position: usize) -> usize {
    let mut start = floor_char_boundary(text, match_position);
    let mut remaining = SNIPPET_LOOKBEHIND;

    while start > 0 {
        let Some((char_start, character)) = text[..start].char_indices().next_back() else {
            break;
        };
        let units = character.len_utf16();
        if units > remaining {
            break;
        }
        start = char_start;
        remaining -= units;
    }

    start
}

fn end_for_utf16_budget(text: &str, start: usize, budget: usize) -> usize {
    let mut end = start;
    let mut remaining = budget;

    for (offset, character) in text[start..].char_indices() {
        let units = character.len_utf16();
        if units > remaining {
            break;
        }
        remaining -= units;
        end = start + offset + character.len_utf8();
    }

    end
}

fn make_snippet(text: &str, anchor: Option<usize>, max_length: usize) -> String {
    let start = anchor.map_or(0, |position| snippet_start(text, position));
    let end = end_for_utf16_budget(text, start, max_length);
    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    snippet.push_str(text[start..end].trim());
    if end < text.len() {
        snippet.push('…');
    }
    snippet
}

fn to_hit(
    plan: &QueryPlan,
    snippet_terms: &[SnippetTerm<'_>],
    candidate: Candidate,
    matched_fields: Vec<String>,
) -> SearchHit {
    let record = candidate.record;
    let anchor = {
        #[cfg(test)]
        {
            snippet_anchor_counted(&record.section_id, &record.text, snippet_terms)
        }
        #[cfg(not(test))]
        {
            snippet_anchor(&record.text, snippet_terms)
        }
    };
    SearchHit {
        document_id: record.document_id,
        title: record.title,
        section_id: record.section_id,
        score: candidate.score as f64,
        conformance: record.conformance,
        matched_fields,
        heading_path: record.heading_path,
        path: record.path,
        start_line: record.start_line,
        end_line: record.end_line,
        snippet: make_snippet(&record.text, anchor, plan.options.snippet_length),
    }
}

fn native_error(error: EngineError) -> Error {
    let status = match &error {
        EngineError::Invalid(_) => Status::InvalidArg,
        EngineError::StoredInvariant(_)
        | EngineError::Poisoned(_)
        | EngineError::UnsafeInteger(_)
        | EngineError::Tantivy(_) => Status::GenericFailure,
    };
    Error::new(status, error.to_string())
}

/// Native search handle for raw Markdown and the existing prepared-document API.
#[napi]
pub struct NativeOkfSearch {
    inner: Mutex<Engine>,
}

#[napi]
impl NativeOkfSearch {
    #[napi(factory, js_name = "fromPrepared")]
    pub fn from_prepared(documents: Vec<PreparedDocument>) -> Result<Self, Error> {
        let engine = Engine::new(documents).map_err(native_error)?;
        Ok(Self {
            inner: Mutex::new(engine),
        })
    }

    #[napi(js_name = "ingestPrepared")]
    pub fn ingest_prepared(&self, document: PreparedDocument) -> Result<(), Error> {
        self.inner.lock().ingest(document).map_err(native_error)
    }

    #[napi(js_name = "removeDocument")]
    pub fn remove_document(&self, document_id: String) -> Result<bool, Error> {
        self.inner.lock().remove(&document_id).map_err(native_error)
    }

    #[napi]
    pub fn search(
        &self,
        query: String,
        #[napi(ts_arg_type = "SearchOptions | undefined | null")] options: Option<Object<'_>>,
    ) -> Result<Vec<SearchHit>, Error> {
        {
            let engine = self.inner.lock();
            engine.usable().map_err(native_error)?;
        }
        let options = parse_search_options(options)?;
        self.inner.lock().search(&query, options)
    }

    #[napi(js_name = "indexStats")]
    pub fn index_stats(&self) -> Result<IndexStats, Error> {
        self.inner.lock().index_stats().map_err(native_error)
    }

    #[napi(js_name = "listTypes")]
    pub fn list_types(&self) -> Result<Vec<String>, Error> {
        self.inner.lock().list_types().map_err(native_error)
    }

    #[napi(js_name = "listDegradedDocuments")]
    pub fn list_degraded_documents(&self) -> Result<Vec<DegradedDocument>, Error> {
        self.inner.lock().list_degraded().map_err(native_error)
    }

    /// Tantivy exposes the pieces needed to build completion, but not the
    /// section-aware MiniSearch `autoSuggest` contract. Returning ordinary
    /// search hits as suggestions would be misleading, so this spike fails
    /// explicitly instead.
    #[napi(js_name = "autoSuggest")]
    pub fn auto_suggest(
        &self,
        _query: String,
        _options: Option<SearchOptions>,
    ) -> Result<Vec<Suggestion>, Error> {
        self.inner.lock().usable().map_err(native_error)?;
        Err(Error::new(
            Status::GenericFailure,
            "[ERR_OKF_UNSUPPORTED] autoSuggest is not implemented by the Tantivy backend",
        ))
    }
}

#[napi]
impl NativeOkfSearch {
    #[napi(js_name = "validateRaw", ts_return_type = "unknown")]
    pub fn validate_raw(env: Env, input: Object<'_>) -> Result<Object<'static>, Error> {
        raw_api::validate_raw(env, input)
    }

    #[napi(js_name = "openRaw", ts_return_type = "Promise<NativeOkfSearch>")]
    pub fn open_raw(
        root: Utf16String,
        cache_path: Option<Utf16String>,
    ) -> napi::bindgen_prelude::AsyncTask<raw_api::OpenTask> {
        raw_api::open_raw(root, cache_path)
    }

    #[napi(ts_return_type = "Promise<void>")]
    pub fn save(
        &self,
        env: Env,
        path: Utf16String,
    ) -> Result<napi::bindgen_prelude::AsyncTask<persistence::SaveTask>, Error> {
        let engine = self.inner.lock();
        engine.usable().map_err(native_error)?;
        let path = persistence::path(&path, "path").map_err(|e| preparation_error(&env, e))?;
        let guard =
            persistence::WriterGuard::acquire(&path).map_err(|e| preparation_error(&env, e))?;
        let snapshot = persistence::Snapshot::capture(&engine);
        Ok(napi::bindgen_prelude::AsyncTask::new(
            persistence::SaveTask::new(snapshot, guard),
        ))
    }

    #[napi(factory, js_name = "fromRaw")]
    pub fn from_raw(env: Env, inputs: Vec<Object<'_>>) -> Result<Self, Error> {
        // Vec conversion copies batch membership before any document getter runs.
        let snapshots = inputs
            .into_iter()
            .map(snapshot)
            .collect::<NapiResult<Vec<_>>>()?;
        let entries = (|| -> std::result::Result<Vec<PreparedEntry>, PreparationError> {
            let mut normalized = Vec::with_capacity(snapshots.len());
            for (path, markdown) in snapshots {
                normalized.push((identity(path)?, markdown));
            }
            normalized.sort_by(|a, b| preparation::compare_paths(&a.0.path, &b.0.path));
            for pair in normalized.windows(2) {
                if pair[0].0.document_id == pair[1].0.document_id {
                    return Err(invalid("ERR_OKF_FIELD", &pair[1].0.path, Some("path")));
                }
            }
            normalized
                .into_iter()
                .map(|(identity, markdown)| {
                    let markdown = decode(&markdown, "ERR_OKF_PARSE", &identity.path, None)?;
                    preparation::prepare_normalized(identity, &markdown)
                })
                .collect()
        })()
        .map_err(|error| preparation_error(&env, error))?;
        let documents = entries
            .into_iter()
            .map(PreparedEntry::into_document)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(native_error)?;
        Self::from_prepared(documents)
    }

    #[napi(js_name = "assertUsable")]
    pub fn assert_usable(&self) -> Result<(), Error> {
        self.inner.lock().usable().map_err(native_error)
    }

    #[napi(js_name = "ingestRaw", ts_return_type = "unknown")]
    pub fn ingest_raw(&self, env: Env, input: Object<'_>) -> Result<Object<'static>, Error> {
        self.inner.lock().usable().map_err(native_error)?;
        // No engine lock survives across caller-owned getters.
        let entry = prepare(snapshot(input)?).map_err(|error| preparation_error(&env, error))?;
        let response = ingest_result(&env, &entry)?;
        let path = entry.identity.path.clone();
        let document = entry.into_document().map_err(native_error)?;
        self.inner
            .lock()
            .ingest(document)
            .map_err(|error| raw_api::mutation_error(&env, error, &path))?;
        Ok(response)
    }

    #[napi(js_name = "removePath")]
    pub fn remove_path(&self, env: Env, path: Utf16String) -> Result<bool, Error> {
        self.inner.lock().usable().map_err(native_error)?;
        let identity = identity(path).map_err(|error| preparation_error(&env, error))?;
        self.inner
            .lock()
            .remove(&identity.document_id)
            .map_err(|error| raw_api::mutation_error(&env, error, &identity.path))
    }
}

#[cfg(feature = "test-fixtures")]
#[path = "../tests/fixtures/poison.rs"]
pub mod poison_fixture;

#[cfg(test)]
mod tests {
    use super::*;

    const BEFORE: i64 = 999;
    const FIRST_DEADLINE: i64 = 1_000;
    const SECOND_DEADLINE: i64 = 3_000;

    fn section(document_id: &str, text: &str) -> PreparedSection {
        PreparedSection {
            section_id: format!("{document_id}#root"),
            heading_path: "Overview".to_owned(),
            text: text.to_owned(),
            start_line: 1.0,
            end_line: 3.0,
        }
    }

    fn document(section: PreparedSection) -> PreparedDocument {
        let document_id = section
            .section_id
            .split_once('#')
            .map_or(section.section_id.as_str(), |(document_id, _)| document_id)
            .to_owned();
        document_with_metadata(
            &document_id,
            "Note",
            "strict",
            &["search"],
            Some("stable"),
            None,
            true,
            Some("human-reviewed"),
            vec![section],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn document_with_metadata(
        document_id: &str,
        document_type: &str,
        conformance: &str,
        tags: &[&str],
        status: Option<&str>,
        stale_after_epoch: Option<i64>,
        staleness_classified: bool,
        trust_tier: Option<&str>,
        sections: Vec<PreparedSection>,
    ) -> PreparedDocument {
        let path = format!("{document_id}.md");
        let diagnostics = if conformance == "degraded" {
            vec![Diagnostic {
                code: "ERR_OKF_FIELD".to_owned(),
                message: "fixture degradation".to_owned(),
                field: Some("stale_after".to_owned()),
                path: path.clone(),
            }]
        } else {
            Vec::new()
        };
        PreparedDocument {
            document_id: document_id.to_owned(),
            path,
            document_type: document_type.to_owned(),
            conformance: conformance.to_owned(),
            diagnostics,
            title: format!("Memory architecture for {document_id}"),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            status: status.map(str::to_owned),
            stale_after_epoch: stale_after_epoch.map(|epoch| epoch as f64),
            staleness_classified,
            trust_tier: trust_tier.map(str::to_owned),
            resource: document_id.to_owned(),
            description: "Memory architecture reference".to_owned(),
            source_text: String::new(),
            sections,
        }
    }

    fn fixture_engine() -> Engine {
        Engine::new(vec![
            document_with_metadata(
                "decision",
                "Decision",
                "strict",
                &["memory", "architecture"],
                Some("stable"),
                Some(FIRST_DEADLINE),
                true,
                Some("human-reviewed"),
                vec![section(
                    "decision",
                    "Memory architecture keeps retrieval predictable.",
                )],
            ),
            document_with_metadata(
                "reference",
                "Reference",
                "strict",
                &["memory", "docs"],
                Some("draft"),
                Some(SECOND_DEADLINE),
                true,
                Some("machine-confirmed"),
                vec![section(
                    "reference",
                    "Memory architecture keeps retrieval predictable.",
                )],
            ),
            document_with_metadata(
                "classified-without-deadline",
                "Note",
                "strict",
                &["memory"],
                Some("stable"),
                None,
                true,
                Some("unverified"),
                vec![section(
                    "classified-without-deadline",
                    "Memory architecture keeps retrieval predictable.",
                )],
            ),
            document_with_metadata(
                "unclassified",
                "Note",
                "degraded",
                &["memory"],
                None,
                None,
                false,
                None,
                vec![section(
                    "unclassified",
                    "Memory architecture keeps retrieval predictable.",
                )],
            ),
        ])
        .expect("fixture should index")
    }

    #[test]
    fn index_stats_count_each_logical_document_and_all_metadata_families() {
        let engine = Engine::new(vec![
            document_with_metadata(
                "draft-machine",
                "Note",
                "strict",
                &[],
                Some("draft"),
                None,
                true,
                Some("machine-confirmed"),
                vec![section("draft-machine", "needle")],
            ),
            document_with_metadata(
                "stable-human",
                "note",
                "strict",
                &[],
                Some("stable"),
                None,
                true,
                Some("human-reviewed"),
                vec![section("stable-human", "needle")],
            ),
            document_with_metadata(
                "deprecated-unverified",
                "Note",
                "strict",
                &[],
                Some("deprecated"),
                None,
                true,
                Some("unverified"),
                vec![section("deprecated-unverified", "needle")],
            ),
            document_with_metadata(
                "unclassified-status",
                "Note",
                "degraded",
                &[],
                None,
                None,
                false,
                Some("human-reviewed"),
                vec![section("unclassified-status", "needle")],
            ),
            document_with_metadata(
                "unclassified-trust",
                "Guide",
                "degraded",
                &[],
                Some("stable"),
                None,
                false,
                None,
                vec![section("unclassified-trust", "needle")],
            ),
        ])
        .expect("stats fixture should index");

        let stats = engine.index_stats().expect("stats should succeed");
        assert_eq!(stats.logical.documents.total, 5.0);
        assert_eq!(stats.logical.documents.strict, 3.0);
        assert_eq!(stats.logical.documents.degraded, 2.0);
        assert_eq!(
            stats
                .logical
                .types
                .iter()
                .map(|item| (item.document_type.as_str(), item.document_count))
                .collect::<Vec<_>>(),
            vec![("Guide", 1.0), ("Note", 3.0), ("note", 1.0)],
        );
        assert_eq!(stats.logical.statuses.draft, 1.0);
        assert_eq!(stats.logical.statuses.stable, 2.0);
        assert_eq!(stats.logical.statuses.deprecated, 1.0);
        assert_eq!(stats.logical.statuses.unclassified, 1.0);
        assert_eq!(stats.logical.trust_tiers.unverified, 1.0);
        assert_eq!(stats.logical.trust_tiers.machine_confirmed, 1.0);
        assert_eq!(stats.logical.trust_tiers.human_reviewed, 2.0);
        assert_eq!(stats.logical.trust_tiers.unclassified, 1.0);
    }

    #[test]
    fn index_stats_samples_the_live_ram_directory_and_tracks_successful_mutations() {
        let mut engine =
            Engine::new(vec![document(strict_section("first", "needle"))]).expect("baseline");
        let initial = engine.index_stats().expect("initial stats");
        assert_eq!(initial.storage.kind, "in-memory-index-files");
        assert_eq!(
            initial.storage.size_in_bytes,
            engine.ram_directory.total_mem_usage() as f64
        );
        assert!(initial.storage.size_in_bytes > 0.0);
        assert_eq!(initial.logical.documents.total, 1.0);

        let mut invalid = document(strict_section("invalid", "needle"));
        invalid.status = Some("future".to_owned());
        engine
            .ingest(invalid)
            .expect_err("invalid document should be rejected");
        let after_failed = engine.index_stats().expect("failed ingest stats");
        assert_eq!(after_failed.logical.documents.total, 1.0);

        let added = document_with_metadata(
            "added",
            "Note",
            "degraded",
            &[],
            None,
            None,
            false,
            None,
            vec![section("added", "needle")],
        );
        engine
            .ingest(added)
            .expect("a valid degraded document should commit");
        let after_ingest = engine.index_stats().expect("ingest stats");
        assert_eq!(after_ingest.logical.documents.total, 2.0);
        assert_eq!(
            after_ingest.storage.size_in_bytes,
            engine.ram_directory.total_mem_usage() as f64
        );

        engine.remove("added").expect("remove should commit");
        let after_remove = engine.index_stats().expect("remove stats");
        assert_eq!(after_remove.logical.documents.total, 1.0);
        assert_eq!(after_remove.logical.documents.degraded, 0.0);
        assert_eq!(
            after_remove.storage.size_in_bytes,
            engine.ram_directory.total_mem_usage() as f64
        );
    }

    fn where_filter() -> SearchWhere {
        SearchWhere {
            types: None,
            tags_any: None,
            bundles_any: None,
            statuses: None,
            trust_tiers: None,
            stale: None,
            conformance: None,
        }
    }

    fn options(where_filter: Option<SearchWhere>, as_of_epoch: i64) -> SearchOptions {
        SearchOptions {
            limit: Some(50.0),
            snippet_length: None,
            where_filter,
            as_of: Some(
                DateTime::<Utc>::from_timestamp_millis(as_of_epoch).expect("fixture timestamp"),
            ),
            match_mode: None,
            fields: Some(vec!["body".to_owned()]),
            boost: None,
            fuzzy: None,
        }
    }

    fn result_ids(
        engine: &Engine,
        where_filter: Option<SearchWhere>,
        as_of_epoch: i64,
    ) -> BTreeSet<String> {
        engine
            .search("memory", Some(options(where_filter, as_of_epoch)))
            .expect("search should succeed")
            .into_iter()
            .map(|hit| hit.document_id)
            .collect()
    }

    #[test]
    fn exact_metadata_filters_are_pushed_into_tantivy() {
        let engine = fixture_engine();

        let mut filter = where_filter();
        filter.types = Some(vec!["Decision".to_owned(), "Reference".to_owned()]);
        assert_eq!(
            result_ids(&engine, Some(filter), BEFORE),
            BTreeSet::from(["decision".to_owned(), "reference".to_owned()]),
        );

        let mut filter = where_filter();
        filter.tags_any = Some(vec!["docs".to_owned(), "missing".to_owned()]);
        assert_eq!(
            result_ids(&engine, Some(filter), BEFORE),
            BTreeSet::from(["reference".to_owned()]),
        );

        let mut filter = where_filter();
        filter.statuses = Some(vec!["stable".to_owned()]);
        assert_eq!(
            result_ids(&engine, Some(filter), BEFORE),
            BTreeSet::from([
                "classified-without-deadline".to_owned(),
                "decision".to_owned(),
            ]),
        );

        let mut filter = where_filter();
        filter.trust_tiers = Some(vec!["human-reviewed".to_owned()]);
        assert_eq!(
            result_ids(&engine, Some(filter), BEFORE),
            BTreeSet::from(["decision".to_owned()]),
        );

        let mut filter = where_filter();
        filter.conformance = Some(vec!["degraded".to_owned()]);
        assert_eq!(
            result_ids(&engine, Some(filter), BEFORE),
            BTreeSet::from(["unclassified".to_owned()]),
        );
    }

    #[test]
    fn filter_dimensions_intersect_and_values_within_a_dimension_union() {
        let engine = fixture_engine();
        let mut filter = where_filter();
        filter.types = Some(vec!["Decision".to_owned(), "Reference".to_owned()]);
        filter.tags_any = Some(vec!["architecture".to_owned(), "missing".to_owned()]);
        filter.statuses = Some(vec!["stable".to_owned()]);
        filter.trust_tiers = Some(vec!["human-reviewed".to_owned()]);
        filter.conformance = Some(vec!["strict".to_owned()]);

        assert_eq!(
            result_ids(&engine, Some(filter), BEFORE),
            BTreeSet::from(["decision".to_owned()]),
        );
    }

    #[test]
    fn empty_filter_arrays_remain_no_ops() {
        let engine = fixture_engine();
        let mut filter = where_filter();
        filter.types = Some(Vec::new());
        filter.tags_any = Some(Vec::new());
        filter.statuses = Some(Vec::new());
        filter.trust_tiers = Some(Vec::new());
        filter.conformance = Some(Vec::new());

        assert_eq!(
            result_ids(&engine, Some(filter), BEFORE),
            result_ids(&engine, None, BEFORE),
        );
    }

    #[test]
    fn stale_filter_preserves_classification_and_boundary_semantics() {
        let engine = fixture_engine();

        let mut stale = where_filter();
        stale.stale = Some(true);
        assert!(result_ids(&engine, Some(stale.clone()), BEFORE).is_empty());
        assert_eq!(
            result_ids(&engine, Some(stale.clone()), FIRST_DEADLINE),
            BTreeSet::from(["decision".to_owned()]),
        );
        assert_eq!(
            result_ids(&engine, Some(stale), SECOND_DEADLINE),
            BTreeSet::from(["decision".to_owned(), "reference".to_owned()]),
        );

        let mut fresh = where_filter();
        fresh.stale = Some(false);
        assert_eq!(
            result_ids(&engine, Some(fresh.clone()), BEFORE),
            BTreeSet::from([
                "classified-without-deadline".to_owned(),
                "decision".to_owned(),
                "reference".to_owned(),
            ]),
        );
        assert_eq!(
            result_ids(&engine, Some(fresh.clone()), FIRST_DEADLINE),
            BTreeSet::from([
                "classified-without-deadline".to_owned(),
                "reference".to_owned(),
            ]),
        );
        assert_eq!(
            result_ids(&engine, Some(fresh), SECOND_DEADLINE),
            BTreeSet::from(["classified-without-deadline".to_owned()]),
        );
    }

    #[test]
    fn pushdown_restricts_the_tantivy_candidate_set_before_document_loading() {
        let engine = fixture_engine();
        let searcher = engine.reader.searcher();

        let unfiltered_plan = QueryPlan {
            terms: tokenize("memory"),
            options: resolve_options(Some(options(None, BEFORE))).expect("unfiltered options"),
        };
        let unfiltered_query =
            build_query(&unfiltered_plan, &engine.fields).expect("unfiltered query");
        assert_eq!(
            searcher
                .search(unfiltered_query.as_ref(), &Count)
                .expect("count"),
            4,
        );

        let mut filter = where_filter();
        filter.types = Some(vec!["Decision".to_owned()]);
        filter.tags_any = Some(vec!["architecture".to_owned()]);
        filter.statuses = Some(vec!["stable".to_owned()]);
        let filtered_plan = QueryPlan {
            terms: tokenize("memory"),
            options: resolve_options(Some(options(Some(filter), BEFORE)))
                .expect("filtered options"),
        };
        let filtered_query = build_query(&filtered_plan, &engine.fields).expect("filtered query");
        assert_eq!(
            searcher
                .search(filtered_query.as_ref(), &Count)
                .expect("count"),
            1,
        );
    }

    #[test]
    fn metadata_filters_do_not_change_text_scores() {
        let engine = fixture_engine();
        let unfiltered = engine
            .search("memory", Some(options(None, BEFORE)))
            .expect("unfiltered search");
        let baseline = unfiltered
            .iter()
            .find(|hit| hit.document_id == "decision")
            .expect("decision hit")
            .score;

        let mut filter = where_filter();
        filter.types = Some(vec!["Decision".to_owned()]);
        filter.tags_any = Some(vec!["architecture".to_owned()]);
        filter.statuses = Some(vec!["stable".to_owned()]);
        filter.trust_tiers = Some(vec!["human-reviewed".to_owned()]);
        filter.conformance = Some(vec!["strict".to_owned()]);
        filter.stale = Some(false);
        let filtered = engine
            .search("memory", Some(options(Some(filter), BEFORE)))
            .expect("filtered search");

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].document_id, "decision");
        assert_eq!(filtered[0].score.to_bits(), baseline.to_bits());
    }

    #[test]
    fn pushed_metadata_terms_follow_replacement_and_removal() {
        let mut engine = fixture_engine();

        let mut old_filter = where_filter();
        old_filter.types = Some(vec!["Decision".to_owned()]);
        old_filter.tags_any = Some(vec!["architecture".to_owned()]);
        old_filter.statuses = Some(vec!["stable".to_owned()]);
        old_filter.trust_tiers = Some(vec!["human-reviewed".to_owned()]);
        assert_eq!(
            result_ids(&engine, Some(old_filter.clone()), BEFORE),
            BTreeSet::from(["decision".to_owned()]),
        );

        engine
            .ingest(document_with_metadata(
                "decision",
                "Guide",
                "strict",
                &["docs", "rust"],
                Some("draft"),
                Some(SECOND_DEADLINE),
                true,
                Some("unverified"),
                vec![section(
                    "decision",
                    "Memory architecture keeps retrieval predictable.",
                )],
            ))
            .expect("replacement should commit");

        assert!(result_ids(&engine, Some(old_filter), BEFORE).is_empty());

        let mut replacement_filter = where_filter();
        replacement_filter.types = Some(vec!["Guide".to_owned()]);
        replacement_filter.tags_any = Some(vec!["rust".to_owned()]);
        replacement_filter.statuses = Some(vec!["draft".to_owned()]);
        replacement_filter.trust_tiers = Some(vec!["unverified".to_owned()]);
        replacement_filter.stale = Some(false);
        assert_eq!(
            result_ids(&engine, Some(replacement_filter.clone()), BEFORE),
            BTreeSet::from(["decision".to_owned()]),
        );

        assert!(engine.remove("decision").expect("remove should commit"));
        assert!(result_ids(&engine, Some(replacement_filter), BEFORE).is_empty());
        assert!(
            !engine
                .remove("decision")
                .expect("repeat removal should be absent")
        );
    }

    #[test]
    fn stored_field_contract_is_exact() {
        let mut value = document(section("stored-fields", "memory body"));
        value.source_text = "source value".to_owned();
        let engine = Engine::new(vec![value]).expect("stored-field fixture");
        let searcher = engine.reader.searcher();
        let query = TermQuery::new(
            Term::from_field_text(engine.fields.body, "memory"),
            IndexRecordOption::WithFreqs,
        );
        let top = searcher
            .search(&query, &TopDocs::with_limit(1).order_by_score())
            .expect("top doc");
        let address = top[0].1;
        let doc = searcher
            .doc::<TantivyDocument>(address)
            .expect("stored document");

        for (field, name) in [
            (engine.fields.type_text, "type_text"),
            (engine.fields.tags_text, "tags_text"),
            (engine.fields.resource, "resource"),
            (engine.fields.description, "description"),
            (engine.fields.sources, "sources"),
        ] {
            assert!(
                doc.get_first(field).is_none(),
                "{name} should not be stored"
            );
        }
        for (field, name) in [
            (engine.fields.section_id, "section_id"),
            (engine.fields.document_id, "document_id"),
            (engine.fields.conformance, "conformance"),
            (engine.fields.title, "title"),
            (engine.fields.path, "path"),
            (engine.fields.heading, "heading"),
            (engine.fields.body, "body"),
        ] {
            assert!(doc.get_first(field).is_some(), "{name} should be stored");
        }
        assert!(doc.get_first(engine.fields.start_line).is_some());
        assert!(doc.get_first(engine.fields.end_line).is_some());
        assert!(doc.get_first(engine.fields.type_exact).is_none());
        assert!(doc.get_first(engine.fields.tag_exact).is_none());
        assert!(doc.get_first(engine.fields.status).is_none());
        assert!(doc.get_first(engine.fields.stale_after_epoch).is_none());
        assert!(doc.get_first(engine.fields.staleness_classified).is_none());
        assert!(doc.get_first(engine.fields.trust_tier).is_none());
    }

    #[test]
    fn omitted_stored_copies_remain_searchable_boostable_filterable_and_returnable() {
        let mut resource = document(section("resource-result", "resource result body"));
        resource.resource = "resourceterm".to_owned();
        let mut document_type = document(section("type-result", "type result body"));
        document_type.document_type = "Typeterm".to_owned();
        let mut tags = document(section("tags-result", "tags result body"));
        tags.tags = vec!["Tagterm".to_owned()];
        let mut description = document(section("description-result", "description result body"));
        description.description = "descriptionterm".to_owned();
        let mut sources = document(section("sources-result", "sources result body"));
        sources.source_text = "sourceterm".to_owned();

        let engine = Engine::new(vec![resource, document_type, tags, description, sources])
            .expect("searchable-field fixture");
        for (term, field) in [
            ("resourceterm", "resource"),
            ("typeterm", "type"),
            ("tagterm", "tags"),
            ("descriptionterm", "description"),
            ("sourceterm", "sources"),
        ] {
            let hits = engine
                .search(term, Some(search_options(&[field], "any")))
                .expect("searchable field search");
            assert_eq!(hits.len(), 1, "{field} search should return one hit");
            assert_eq!(hits[0].matched_fields, vec![field.to_owned()]);
        }

        let result = engine
            .search("resourceterm", Some(search_options(&["resource"], "any")))
            .expect("result search");
        assert_eq!(result[0].path, "resource-result.md");
        assert_eq!(result[0].title, "Memory architecture for resource-result");
        assert_eq!(result[0].heading_path, "Overview");
        assert_eq!(result[0].snippet, "resource result body");
        assert_eq!(result[0].start_line, 1);
        assert_eq!(result[0].end_line, 3);

        let mut filtered = document(section("filtered-result", "filterterm"));
        filtered.document_type = "FilteredType".to_owned();
        filtered.tags = vec!["FilteredTag".to_owned()];
        let filtered_engine = Engine::new(vec![filtered]).expect("filter fixture");
        let mut filter = where_filter();
        filter.types = Some(vec!["FilteredType".to_owned()]);
        filter.tags_any = Some(vec!["FilteredTag".to_owned()]);
        let mut filtered_options = search_options(&["body"], "any");
        filtered_options.where_filter = Some(filter);
        assert_eq!(
            filtered_engine
                .search("filterterm", Some(filtered_options))
                .expect("exact metadata filters")
                .len(),
            1
        );

        let mut resource_rank = document(section("resource-rank", "ordinary body"));
        resource_rank.resource = "boostterm".to_owned();
        let body_rank = document(section("body-rank", "boostterm"));
        let ranking = Engine::new(vec![resource_rank, body_rank]).expect("boost fixture");
        let defaults = ranking
            .search(
                "boostterm",
                Some(search_options(&["resource", "body"], "any")),
            )
            .expect("default boosts");
        assert_eq!(defaults[0].document_id, "resource-rank");
        let mut boosted = search_options(&["resource", "body"], "any");
        boosted.boost = Some(SearchBoost {
            resource: Some(0.1),
            title: None,
            heading: None,
            description: None,
            tags: None,
            document_type: None,
            sources: None,
            body: Some(10.0),
        });
        let boosted = ranking
            .search("boostterm", Some(boosted))
            .expect("custom boosts");
        assert_eq!(boosted[0].document_id, "body-rank");
    }

    fn strict_section(document_id: &str, text: &str) -> PreparedSection {
        section(document_id, text)
    }

    fn search_options(fields: &[&str], match_mode: &str) -> SearchOptions {
        SearchOptions {
            limit: Some(50.0),
            snippet_length: None,
            where_filter: None,
            as_of: Some(DateTime::<Utc>::UNIX_EPOCH),
            match_mode: Some(match_mode.to_owned()),
            fields: Some(fields.iter().map(|field| (*field).to_owned()).collect()),
            boost: None,
            fuzzy: None,
        }
    }

    fn snippet_plan(query: &str, ratio: f64, fields: &[&str], match_mode: &str) -> QueryPlan {
        let mut options = search_options(fields, match_mode);
        options.fuzzy = Some(Either::B(ratio));
        QueryPlan {
            terms: tokenize(query),
            options: resolve_options(Some(options)).expect("valid snippet options"),
        }
    }

    fn raw_fuzzy_accepts(candidate: &str, query: &str, distance: u8, prefix: bool) -> bool {
        let mut schema_builder = Schema::builder();
        let field = schema_builder.add_text_field("candidate", STRING);
        let index = Index::create_in_ram(schema_builder.build());
        let mut writer = index.writer(15_000_000).expect("raw parity writer");
        let mut doc = TantivyDocument::default();
        doc.add_text(field, candidate);
        writer.add_document(doc).expect("raw parity document");
        writer.commit().expect("raw parity commit");

        let term = Term::from_field_text(field, query);
        let query = if prefix {
            FuzzyTermQuery::new_prefix(term, distance, TRANSPOSITION_COST_ONE)
        } else {
            FuzzyTermQuery::new(term, distance, TRANSPOSITION_COST_ONE)
        };
        index
            .reader()
            .expect("raw parity reader")
            .searcher()
            .search(&query, &Count)
            .expect("raw parity search")
            == 1
    }

    fn analyzed_token_info(text: &str) -> Vec<(String, usize, usize)> {
        let mut text_analyzer = analyzer();
        let mut stream = text_analyzer.token_stream(text);
        let mut tokens = Vec::new();
        while stream.advance() {
            let token = stream.token();
            tokens.push((token.text.clone(), token.offset_from, token.offset_to));
        }
        tokens
    }

    fn alphanumeric_token_with_byte_len(length: usize) -> String {
        assert!(length >= 3);
        let mut token = String::from("ret");
        while token.len() + "é".len() <= length {
            token.push('é');
        }
        while token.len() < length {
            token.push('a');
        }
        assert_eq!(token.len(), length);
        token
    }

    fn ascii_token_with_byte_len(length: usize) -> String {
        assert!(length >= 3);
        format!("ret{}", "a".repeat(length - 3))
    }

    #[test]
    fn term_match_policy_and_production_dfas_match_fuzzy_term_query() {
        assert_eq!(fuzzy_distance("éé", 0.2), 1);
        assert_eq!(fuzzy_distance("retrieval", 0.1), 1);
        assert_eq!(fuzzy_distance("retrieval", 0.2), 2);
        assert_eq!(fuzzy_distance("retrieval", 1.0), 2);
        assert_eq!(
            term_match_options("ab", 0.2, true),
            TermMatchOptions {
                distance: 1,
                prefix: false,
            }
        );
        assert_eq!(
            term_match_options("abc", 0.0, true),
            TermMatchOptions {
                distance: 0,
                prefix: true,
            }
        );
        assert_eq!(
            term_match_options("abc", 0.2, false),
            TermMatchOptions {
                distance: 1,
                prefix: false,
            }
        );

        let cases = [
            ("retrieval", "retrieval", 0.0, false, true),
            ("retrieval", "retrieva", 0.1, false, true),
            ("retrieval", "retrievals", 0.1, false, true),
            ("retrieval", "rexrieval", 0.1, false, true),
            ("retrieval", "rertieval", 0.1, false, true),
            ("retrieval", "xetrieval", 0.1, false, true),
            ("retrieval", "retrievalextra", 0.2, false, false),
            ("retrieval", "retrievalextra", 0.0, true, true),
            ("retrieval", "rexrievalextra", 0.1, true, true),
            ("retrieval", "xretrievalextra", 0.2, true, true),
            ("café", "cafe", 0.1, false, true),
            ("naïve", "naive", 0.1, false, true),
            ("東京語", "東京語駅", 0.0, true, true),
        ];

        for (query, candidate, ratio, prefix, expected) in cases {
            let query_text = if prefix {
                query.to_owned()
            } else {
                format!("{query} guard")
            };
            let plan = snippet_plan(&query_text, ratio, &["body"], "any");
            let terms = snippet_terms(&plan);
            let options = term_match_options(&plan.terms[0], ratio, prefix);
            assert_eq!(options.prefix, prefix, "policy prefix for {query}");
            assert_eq!(terms[0].accepts(candidate), expected, "helper {query:?}");
            assert_eq!(
                raw_fuzzy_accepts(candidate, query, options.distance, prefix),
                expected,
                "engine {query:?} against {candidate:?}"
            );
        }

        for candidate in ["retrieval", "retrieva", "retrievals", "rexrieval"] {
            let whole = raw_fuzzy_accepts(candidate, "retrieval", 1, false);
            let prefix = raw_fuzzy_accepts(candidate, "retrieval", 1, true);
            assert!(
                !whole || prefix,
                "whole match must be a prefix match: {candidate}"
            );
        }
    }

    #[test]
    fn snippet_anchors_follow_analyzer_offsets_and_selection_rules() {
        let introduction = "intro ".repeat(40);
        let body = format!("{introduction}retrieval");
        let fuzzy_plan = snippet_plan("rexrieval", 0.1, &["body"], "any");
        let fuzzy_terms = snippet_terms(&fuzzy_plan);
        assert_eq!(
            snippet_anchor(&body, &fuzzy_terms),
            Some(body.find("retrieval").expect("retrieval offset"))
        );
        let exact_plan = snippet_plan("rexrieval", 0.0, &["body"], "any");
        assert_eq!(snippet_anchor(&body, &snippet_terms(&exact_plan)), None);

        let engine =
            Engine::new(vec![document(strict_section("late", &body))]).expect("late fuzzy engine");
        let mut fuzzy_off = search_options(&["body"], "any");
        fuzzy_off.fuzzy = Some(Either::A(false));
        assert!(
            engine
                .search("rexrieval", Some(fuzzy_off))
                .expect("fuzzy-off search")
                .is_empty()
        );
        let mut fuzzy_on = search_options(&["body"], "any");
        fuzzy_on.fuzzy = Some(Either::B(0.1));
        let hit = engine
            .search("rexrieval", Some(fuzzy_on))
            .expect("fuzzy-on search")
            .pop()
            .expect("fuzzy hit");
        assert!(hit.snippet.contains("retrieval"));

        let earlier_fuzzy = format!("{introduction}rexrieval then retrieval");
        assert_eq!(
            snippet_anchor(&earlier_fuzzy, &fuzzy_terms),
            Some(earlier_fuzzy.find("rexrieval").expect("typo offset"))
        );
        let fuzzy_before_exact_plan = snippet_plan("retrieval", 0.1, &["body"], "any");
        assert_eq!(
            snippet_anchor(&earlier_fuzzy, &snippet_terms(&fuzzy_before_exact_plan),),
            Some(
                earlier_fuzzy
                    .find("rexrieval")
                    .expect("earlier fuzzy offset")
            )
        );

        let prefix_body = format!("{introduction}apropos profile");
        let prefix_plan = snippet_plan("pro", 0.0, &["body"], "any");
        assert_eq!(
            snippet_anchor(&prefix_body, &snippet_terms(&prefix_plan)),
            Some(prefix_body.find("profile").expect("profile offset"))
        );

        let multi_term_body = format!("{introduction}alpha middle beta");
        for match_mode in ["any", "all"] {
            let plan = snippet_plan("beta alpha", 0.0, &["body"], match_mode);
            assert_eq!(
                snippet_anchor(&multi_term_body, &snippet_terms(&plan)),
                Some(multi_term_body.find("alpha").expect("alpha offset")),
                "{match_mode} should use the earliest eligible body token"
            );
        }
        let multi_engine = Engine::new(vec![document(strict_section("multi", &multi_term_body))])
            .expect("multi-term engine");
        for match_mode in ["any", "all"] {
            let hits = multi_engine
                .search("beta alpha", Some(search_options(&["body"], match_mode)))
                .expect("multi-term search");
            assert_eq!(hits.len(), 1, "{match_mode} hit");
            assert!(hits[0].snippet.contains("alpha"));
        }

        let mut cross_field = document(strict_section("cross-field-anchor", &body));
        cross_field.title = "titlealpha".to_owned();
        let cross_field_engine = Engine::new(vec![cross_field]).expect("cross-field engine");
        let mut cross_field_options = search_options(&["title", "body"], "all");
        cross_field_options.fuzzy = Some(Either::B(0.1));
        let cross_field_hit = cross_field_engine
            .search("titlealpha rexrieval", Some(cross_field_options))
            .expect("cross-field search")
            .pop()
            .expect("cross-field hit");
        assert!(cross_field_hit.snippet.contains("retrieval"));

        let mut metadata_only = document(strict_section(
            "metadata-only-anchor",
            &format!("{introduction}body content only"),
        ));
        metadata_only.title = "needle".to_owned();
        let metadata_engine = Engine::new(vec![metadata_only]).expect("metadata-only engine");
        let metadata_hit = metadata_engine
            .search("needle", Some(search_options(&["title", "body"], "any")))
            .expect("metadata-only search")
            .pop()
            .expect("metadata-only hit");
        assert!(!metadata_hit.snippet.contains("needle"));

        let mut body_excluded = document(strict_section(
            "body-excluded-anchor",
            &format!("{introduction}needle"),
        ));
        body_excluded.title = "needle".to_owned();
        let excluded_engine = Engine::new(vec![body_excluded]).expect("excluded-body engine");
        let excluded_hit = excluded_engine
            .search("needle", Some(search_options(&["title"], "any")))
            .expect("excluded-body search")
            .pop()
            .expect("excluded-body hit");
        assert!(!excluded_hit.snippet.contains("needle"));

        let unicode = "😀中 İ Σ naïve e\u{301} 東京 retrieval";
        let tokens = analyzed_token_info(unicode);
        let i_offset = unicode.find('İ').expect("capital dotted I");
        let sigma_offset = unicode.find('Σ').expect("capital sigma");
        let accent_offset = unicode.find("naïve").expect("accented token");
        let combining_offset = unicode.find("e\u{301}").expect("combining-mark token");
        let cjk_offset = unicode.find("東京").expect("CJK token");
        assert!(tokens.iter().any(|(text, from, to)| {
            text == "i\u{307}" && *from == i_offset && *to == i_offset + "İ".len()
        }));
        assert!(tokens.iter().any(|(text, from, to)| {
            text == "σ" && *from == sigma_offset && *to == sigma_offset + "Σ".len()
        }));
        assert!(tokens.iter().any(|(text, from, to)| {
            text == "naïve" && *from == accent_offset && *to == accent_offset + "naïve".len()
        }));
        assert!(tokens.iter().any(|(text, from, to)| {
            text == "e" && *from == combining_offset && *to == combining_offset + 1
        }));
        assert!(tokens.iter().any(|(text, from, to)| {
            text == "東京" && *from == cjk_offset && *to == cjk_offset + "東京".len()
        }));
        for (query, offset) in [
            ("İ", i_offset),
            ("σ", sigma_offset),
            ("naïve", accent_offset),
            ("東京", cjk_offset),
        ] {
            let plan = snippet_plan(query, 0.0, &["body"], "any");
            assert_eq!(
                snippet_anchor(unicode, &snippet_terms(&plan)),
                Some(offset),
                "Unicode anchor for {query}"
            );
        }
        let unicode_plan = snippet_plan("retrieval", 0.0, &["body"], "any");
        assert_eq!(
            snippet_anchor(unicode, &snippet_terms(&unicode_plan)),
            Some(unicode.find("retrieval").expect("unicode retrieval offset"))
        );
    }

    #[test]
    fn max_token_len_matches_indexing_and_skips_before_all_matchers() {
        let limit = MAX_TOKEN_LEN;
        let cases = vec![
            ("ascii-below", ascii_token_with_byte_len(limit - 1), true),
            ("ascii-at", ascii_token_with_byte_len(limit), true),
            ("ascii-above", ascii_token_with_byte_len(limit + 1), false),
            (
                "unicode-below",
                alphanumeric_token_with_byte_len(limit - 1),
                true,
            ),
            ("unicode-at", alphanumeric_token_with_byte_len(limit), true),
            (
                "unicode-above",
                alphanumeric_token_with_byte_len(limit + 1),
                false,
            ),
            (
                "lowercase-at",
                format!("ret{}İ", "a".repeat(limit - 6)),
                true,
            ),
            (
                "lowercase-above",
                format!("ret{}İ", "a".repeat(limit - 5)),
                false,
            ),
        ];
        for (name, body, expected) in &cases {
            let tokens = analyzed_token_info(body);
            assert_eq!(tokens.len(), 1, "{name} token count");
            let normalized_len = tokens[0].0.len();
            if name.starts_with("lowercase-at") {
                assert_eq!(normalized_len, limit, "{name} normalized length");
            } else if name.starts_with("lowercase-above") {
                assert_eq!(normalized_len, limit + 1, "{name} normalized length");
            } else {
                assert_eq!(normalized_len, body.len(), "{name} normalized length");
            }
            assert_eq!(tokens[0].1, 0, "{name} source offset_from");
            assert_eq!(tokens[0].2, body.len(), "{name} source offset_to");

            let engine = Engine::new(vec![document(strict_section(name, body))])
                .expect("MAX_TOKEN_LEN engine");
            let mut options = search_options(&["body"], "any");
            options.fuzzy = Some(Either::A(false));
            let hits = engine
                .search("ret", Some(options))
                .expect("MAX_TOKEN_LEN search");
            assert_eq!(hits.len() == 1, *expected, "{name} retrieval acceptance");
            if *expected {
                assert!(hits[0].snippet.starts_with("ret"), "{name} anchor");
            }
        }

        let introduction = "introduction ".repeat(35);
        let families = [
            ("ascii", ascii_token_with_byte_len(limit + 1)),
            ("multibyte", alphanumeric_token_with_byte_len(limit + 1)),
            (
                "lowercase-expansion",
                format!("ret{}İ", "a".repeat(limit - 5)),
            ),
        ];
        let mut metadata_documents = Vec::new();
        let mut metadata_bodies = Vec::new();
        for (family, oversized) in families {
            let no_later_id = format!("oversized-{family}-no-later");
            let later_id = format!("oversized-{family}-later");
            let no_later_body = format!("{introduction}{oversized}");
            let later_body = format!("{introduction}{oversized} retrieval");

            let mut no_later = document(strict_section(&no_later_id, &no_later_body));
            no_later.title = "ret".to_owned();
            let mut later = document(strict_section(&later_id, &later_body));
            later.title = "ret".to_owned();
            metadata_documents.extend([no_later, later]);
            metadata_bodies.push((no_later_id, no_later_body, later_id, later_body));
        }

        let engine = Engine::new(metadata_documents).expect("oversized metadata engine");
        let mut options = search_options(&["title", "body"], "any");
        options.fuzzy = Some(Either::A(false));
        options.snippet_length = Some(DEFAULT_SNIPPET_LENGTH as f64);
        reset_snippet_work();
        let hits = engine
            .search("ret", Some(options))
            .expect("oversized metadata search");
        assert_eq!(hits.len(), metadata_bodies.len() * 2);
        for (no_later_id, no_later_body, later_id, later_body) in &metadata_bodies {
            let no_later_hit = hits
                .iter()
                .find(|hit| hit.document_id == *no_later_id)
                .expect("no-later hit");
            assert_eq!(no_later_hit.matched_fields, vec!["title".to_owned()]);
            assert_eq!(
                no_later_hit.snippet,
                make_snippet(no_later_body, None, DEFAULT_SNIPPET_LENGTH),
                "{no_later_id} must use leading fallback"
            );

            let later_hit = hits
                .iter()
                .find(|hit| hit.document_id == *later_id)
                .expect("later hit");
            assert_eq!(
                later_hit.matched_fields,
                vec!["title".to_owned(), "body".to_owned()]
            );
            let later_anchor = later_body
                .find("retrieval")
                .expect("later retrieval offset");
            assert_eq!(
                later_hit.snippet,
                make_snippet(later_body, Some(later_anchor), DEFAULT_SNIPPET_LENGTH,),
                "{later_id} must skip oversized token and use later anchor"
            );
            assert!(later_hit.snippet.contains("retrieval"));
        }
        let work = snippet_work();
        let expected_sections: BTreeSet<_> = metadata_bodies
            .iter()
            .flat_map(|(no_later_id, _, later_id, _)| {
                [format!("{no_later_id}#root"), format!("{later_id}#root")]
            })
            .collect();
        assert_eq!(work.body_scans, expected_sections.len());
        assert_eq!(
            work.scanned_sections
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>(),
            expected_sections
        );
        let expected_probes: BTreeSet<_> = expected_sections
            .iter()
            .flat_map(|section_id| {
                [
                    (section_id.clone(), "title".to_owned()),
                    (section_id.clone(), "body".to_owned()),
                ]
            })
            .collect();
        assert_eq!(work.matched_field_probes, expected_probes.len());
        assert_eq!(
            work.matched_field_probe_identities
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>(),
            expected_probes
        );

        let oversized_for_guard = ascii_token_with_byte_len(limit + 1);
        for query in ["ret", "ret guard"] {
            let plan = snippet_plan(query, 0.2, &["body"], "any");
            reset_snippet_work();
            assert_eq!(
                snippet_anchor_counted("oversized", &oversized_for_guard, &snippet_terms(&plan),),
                None
            );
            let work = snippet_work();
            assert_eq!(work.body_scans, 1, "{query} scan count");
            assert_eq!(work.scanned_sections, vec!["oversized".to_owned()]);
            assert_eq!(work.token_visits, 1, "{query} token count");
            assert_eq!(work.matcher_evaluations, 0, "{query} guard before matcher");
        }
    }

    #[test]
    fn snippet_work_is_once_per_search_and_only_final_hits_are_scanned() {
        reset_snippet_work();
        let engine = Engine::new(vec![
            document(strict_section("first-snippet", "needle first")),
            document(strict_section("second-snippet", "needle second")),
        ])
        .expect("snippet work engine");
        let mut options = search_options(&["title", "body"], "any");
        options.limit = Some(2.0);
        options.fuzzy = Some(Either::B(0.2));
        let hits = engine
            .search("needle", Some(options))
            .expect("snippet work search");
        assert_eq!(hits.len(), 2);
        let work = snippet_work();
        assert_eq!(work.preparations, 1);
        assert_eq!(work.dfa_builds, 1);
        assert_eq!(work.body_scans, hits.len());
        assert_eq!(
            work.scanned_sections,
            hits.iter()
                .map(|hit| hit.section_id.clone())
                .collect::<Vec<_>>()
        );
        let mut expected_probe_identities = Vec::new();
        for hit in &hits {
            for field in ["title", "body"] {
                expected_probe_identities.push((hit.section_id.clone(), field.to_owned()));
            }
        }
        assert_eq!(work.matched_field_probes, expected_probe_identities.len());
        assert_eq!(
            work.matched_field_probe_identities, expected_probe_identities,
            "each selected section keeps one probe per requested field"
        );
        assert!(work.token_visits >= hits.len());
        assert!(work.matcher_evaluations >= hits.len());

        reset_snippet_work();
        let mut collapsed = document(strict_section("collapsed", "needle retained"));
        let mut discarded = section("collapsed", "needle retained");
        discarded.section_id = "collapsed#zz-discarded".to_owned();
        collapsed.sections.push(discarded);
        let collapsed_engine = Engine::new(vec![collapsed]).expect("collapsed work engine");
        let mut collapsed_options = search_options(&["title", "body"], "any");
        collapsed_options.limit = Some(1.0);
        collapsed_options.fuzzy = Some(Either::B(0.2));
        let collapsed_hits = collapsed_engine
            .search("needle", Some(collapsed_options))
            .expect("collapsed work search");
        assert_eq!(collapsed_hits.len(), 1);
        assert_eq!(collapsed_hits[0].section_id, "collapsed#root");
        let work = snippet_work();
        assert_eq!(work.preparations, 1);
        assert_eq!(work.dfa_builds, 1);
        assert_eq!(work.body_scans, 1);
        assert_eq!(work.scanned_sections, vec!["collapsed#root".to_owned()]);
        assert_eq!(work.matched_field_probes, 2);
        assert_eq!(
            work.matched_field_probe_identities,
            vec![
                ("collapsed#root".to_owned(), "title".to_owned()),
                ("collapsed#root".to_owned(), "body".to_owned()),
            ]
        );

        reset_snippet_work();
        let mut body_excluded = search_options(&["title"], "any");
        body_excluded.fuzzy = Some(Either::B(0.2));
        let body_excluded_hits = engine
            .search("Memory", Some(body_excluded))
            .expect("body-excluded work search");
        assert_eq!(body_excluded_hits.len(), 2);
        let work = snippet_work();
        assert_eq!(work.preparations, 0);
        assert_eq!(work.dfa_builds, 0);
        assert_eq!(work.body_scans, 0);
        assert_eq!(work.scanned_sections, Vec::<String>::new());
        assert_eq!(work.token_visits, 0);
        assert_eq!(work.matcher_evaluations, 0);
        assert_eq!(work.matched_field_probes, 2);
        assert_eq!(
            work.matched_field_probe_identities
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                ("first-snippet#root".to_owned(), "title".to_owned()),
                ("second-snippet#root".to_owned(), "title".to_owned()),
            ])
        );

        reset_snippet_work();
        let mut no_hit = search_options(&["body"], "any");
        no_hit.fuzzy = Some(Either::A(false));
        assert!(
            engine
                .search("missing", Some(no_hit))
                .expect("no-hit work search")
                .is_empty()
        );
        assert_eq!(snippet_work(), SnippetWorkCounters::default());
    }

    #[test]
    fn snippet_formatting_uses_explicit_anchor_without_changing_utf16_budget() {
        let text = format!("{}retrieval{}", "x".repeat(90), "y".repeat(200));
        let anchor = text.find("retrieval").expect("retrieval anchor");
        let tiny = make_snippet(&text, Some(anchor), 4);
        assert_eq!(tiny, format!("…{}…", "x".repeat(4)));
        assert!(!tiny.contains("retrieval"));

        assert_eq!(
            make_snippet("prefix needle suffix", Some(7), 13),
            "prefix needle…"
        );
        assert_eq!(make_snippet("prefix text", None, 4), "pref…");
    }

    fn assert_invalid(error: EngineError) {
        assert!(
            error
                .to_string()
                .contains("[ERR_OKF_INVALID_PREPARED_DOCUMENT]"),
            "unexpected error: {error}"
        );
    }

    fn count_term(engine: &Engine, field: Field, term: &str) -> usize {
        let query = TermQuery::new(Term::from_field_text(field, term), IndexRecordOption::Basic);
        engine
            .reader
            .searcher()
            .search(&query, &Count)
            .expect("term count")
    }

    #[test]
    fn strict_and_unclassified_staleness_contracts_are_enforced() {
        let mut cases = Vec::new();
        let mut missing_status = document(strict_section("missing-status", "needle"));
        missing_status.status = None;
        cases.push(("missing status", missing_status));
        let mut missing_trust = document(strict_section("missing-trust", "needle"));
        missing_trust.trust_tier = None;
        cases.push(("missing trust", missing_trust));
        let mut unclassified = document(strict_section("unclassified-strict", "needle"));
        unclassified.staleness_classified = false;
        cases.push(("unclassified strict staleness", unclassified));
        cases.push((
            "unclassified deadline",
            document_with_metadata(
                "unclassified-deadline",
                "Note",
                "degraded",
                &[],
                None,
                Some(FIRST_DEADLINE),
                false,
                None,
                vec![section("unclassified-deadline", "needle")],
            ),
        ));

        for (name, invalid) in cases {
            let error = Engine::new(vec![invalid]).err().expect(name);
            assert_invalid(error);
        }

        let classified_degraded = document_with_metadata(
            "classified-degraded",
            "Note",
            "degraded",
            &[],
            Some("draft"),
            Some(FIRST_DEADLINE),
            true,
            Some("unverified"),
            vec![section("classified-degraded", "needle")],
        );
        let unclassified_degraded = document_with_metadata(
            "unclassified-degraded",
            "Note",
            "degraded",
            &[],
            None,
            None,
            false,
            None,
            vec![section("unclassified-degraded", "needle")],
        );
        Engine::new(vec![classified_degraded, unclassified_degraded])
            .expect("valid degraded classifications should remain indexable");
    }

    #[test]
    fn parent_metadata_is_indexed_into_every_section_and_replacement_updates_it() {
        let mut initial = document(strict_section("metadata", "first section text"));
        let mut second = section("metadata", "second section text");
        second.section_id = "metadata#second".to_owned();
        initial.sections.push(second);
        initial.title = "Initial shared title".to_owned();
        initial.tags = vec!["initial-shared".to_owned()];

        let mut engine = Engine::new(vec![initial]).expect("initial document");
        assert_eq!(count_term(&engine, engine.fields.title, "initial"), 2);
        assert_eq!(
            count_term(&engine, engine.fields.tag_exact, "initial-shared"),
            2
        );

        let mut replacement = document(strict_section("metadata", "replacement section text"));
        let mut second = section("metadata", "replacement second section text");
        second.section_id = "metadata#second".to_owned();
        replacement.sections.push(second);
        replacement.title = "Replacement shared title".to_owned();
        replacement.tags = vec!["replacement-shared".to_owned()];
        engine.ingest(replacement).expect("replacement document");

        assert_eq!(count_term(&engine, engine.fields.title, "initial"), 0);
        assert_eq!(count_term(&engine, engine.fields.title, "replacement"), 2);
        assert_eq!(
            count_term(&engine, engine.fields.tag_exact, "replacement-shared"),
            2
        );
    }

    #[test]
    fn invalid_initial_sets_are_rejected_at_the_prepared_boundary() {
        let valid = document(strict_section("valid", "state needle"));
        let mut cases = Vec::new();

        for (name, change) in [
            ("empty documentId", 0),
            ("empty path", 1),
            ("empty type", 2),
            ("invalid conformance", 3),
        ] {
            let mut invalid = valid.clone();
            match change {
                0 => invalid.document_id = " ".to_owned(),
                1 => invalid.path = " ".to_owned(),
                2 => invalid.document_type = "".to_owned(),
                3 => invalid.conformance = "unknown".to_owned(),
                _ => unreachable!(),
            }
            cases.push((name, vec![invalid]));
        }

        let mut strict_diagnostic = valid.clone();
        strict_diagnostic.diagnostics.push(Diagnostic {
            code: "ERR_OKF_FIELD".to_owned(),
            message: "not allowed on strict".to_owned(),
            field: None,
            path: strict_diagnostic.path.clone(),
        });
        cases.push(("strict diagnostics", vec![strict_diagnostic]));

        let mut degraded_without_diagnostics = document_with_metadata(
            "degraded",
            "Note",
            "degraded",
            &[],
            None,
            None,
            false,
            None,
            vec![section("degraded", "state needle")],
        );
        degraded_without_diagnostics.diagnostics.clear();
        cases.push((
            "missing degraded diagnostics",
            vec![degraded_without_diagnostics],
        ));

        for (name, change) in [("diagnostic code", 0), ("diagnostic path", 1)] {
            let mut invalid = document_with_metadata(
                "diagnostic",
                "Note",
                "degraded",
                &[],
                None,
                None,
                false,
                None,
                vec![section("diagnostic", "state needle")],
            );
            if change == 0 {
                invalid.diagnostics[0].code = "ERR_OTHER".to_owned();
            } else {
                invalid.diagnostics[0].path = "other.md".to_owned();
            }
            cases.push((name, vec![invalid]));
        }

        let mut invalid_status = valid.clone();
        invalid_status.status = Some("future".to_owned());
        cases.push(("invalid status", vec![invalid_status]));
        let mut invalid_trust = valid.clone();
        invalid_trust.trust_tier = Some("manual".to_owned());
        cases.push(("invalid trust tier", vec![invalid_trust]));
        let mut invalid_deadline = valid.clone();
        invalid_deadline.stale_after_epoch = Some(f64::NAN);
        cases.push(("invalid staleAfterEpoch", vec![invalid_deadline]));
        let mut fractional_deadline = valid.clone();
        fractional_deadline.stale_after_epoch = Some(FIRST_DEADLINE as f64 + 0.5);
        cases.push(("fractional staleAfterEpoch", vec![fractional_deadline]));
        let mut unclassified_deadline = valid.clone();
        unclassified_deadline.staleness_classified = false;
        unclassified_deadline.stale_after_epoch = Some(FIRST_DEADLINE as f64);
        cases.push(("unclassified staleAfterEpoch", vec![unclassified_deadline]));

        let mut zero_start = valid.clone();
        zero_start.sections[0].start_line = 0.0;
        cases.push(("zero start line", vec![zero_start]));
        let mut reversed_bounds = valid.clone();
        reversed_bounds.sections[0].start_line = 3.0;
        reversed_bounds.sections[0].end_line = 2.0;
        cases.push(("reversed line bounds", vec![reversed_bounds]));
        let mut repeated = valid.clone();
        repeated.sections.push(repeated.sections[0].clone());
        cases.push(("repeated section id", vec![repeated]));

        let duplicate_document = {
            let mut other = valid.clone();
            other.path = "other.md".to_owned();
            vec![valid.clone(), other]
        };
        cases.push(("duplicate document ownership", duplicate_document));
        let duplicate_path = {
            let mut other = document(strict_section("other", "state needle"));
            other.path = valid.path.clone();
            vec![valid.clone(), other]
        };
        cases.push(("duplicate path ownership", duplicate_path));
        let duplicate_section = {
            let mut other = document(strict_section("other", "state needle"));
            other.sections[0].section_id = valid.sections[0].section_id.clone();
            vec![valid.clone(), other]
        };
        cases.push(("duplicate section ownership", duplicate_section));

        for (name, documents) in cases {
            let error = Engine::new(documents).err().expect(name);
            assert_invalid(error);
        }
    }

    #[test]
    fn rejected_ingest_keeps_search_and_inventory_unchanged() {
        let baseline = vec![
            document(strict_section("first", "baseline needle")),
            document(strict_section("second", "baseline needle")),
        ];
        let baseline_ids = BTreeSet::from(["first".to_owned(), "second".to_owned()]);

        let mut invalid_status = document(strict_section("new-status-value", "new needle"));
        invalid_status.status = Some("future".to_owned());
        let mut diagnostics = document(strict_section("new-diagnostic", "new needle"));
        diagnostics.diagnostics.push(Diagnostic {
            code: "ERR_OKF_FIELD".to_owned(),
            message: "invalid strict diagnostic".to_owned(),
            field: None,
            path: diagnostics.path.clone(),
        });
        let mut bounds = document(strict_section("new-bounds", "new needle"));
        bounds.sections[0].end_line = 0.0;
        let mut repeated = document(strict_section("new-repeat", "new needle"));
        repeated.sections.push(repeated.sections[0].clone());
        let mut missing_status = document(strict_section("new-status", "new needle"));
        missing_status.status = None;
        let mut missing_trust = document(strict_section("new-trust", "new needle"));
        missing_trust.trust_tier = None;
        let mut unclassified = document(strict_section("new-staleness", "new needle"));
        unclassified.staleness_classified = false;
        let unclassified_deadline = document_with_metadata(
            "new-deadline",
            "Note",
            "degraded",
            &[],
            None,
            Some(FIRST_DEADLINE),
            false,
            None,
            vec![section("new-deadline", "new needle")],
        );
        let mut path_conflict = document(strict_section("new-path", "new needle"));
        path_conflict.path = "first.md".to_owned();
        let mut section_conflict = document(strict_section("new-section", "new needle"));
        section_conflict.sections[0].section_id = "first#root".to_owned();
        let mut replacement_conflict = document(strict_section("first", "new needle"));
        replacement_conflict.path = "changed.md".to_owned();

        for (name, invalid) in [
            ("invalid status", invalid_status),
            ("diagnostics", diagnostics),
            ("line bounds", bounds),
            ("repeated section id", repeated),
            ("missing strict status", missing_status),
            ("missing strict trust", missing_trust),
            ("unclassified strict staleness", unclassified),
            ("unclassified staleAfterEpoch", unclassified_deadline),
            ("path ownership", path_conflict),
            ("section ownership", section_conflict),
            ("replacement ownership", replacement_conflict),
        ] {
            let mut engine = Engine::new(baseline.clone()).expect("baseline");
            let error = engine.ingest(invalid).expect_err(name);
            assert_invalid(error);
            let ids: BTreeSet<String> = engine
                .search("baseline", Some(search_options(&["body"], "any")))
                .expect("baseline search")
                .into_iter()
                .map(|hit| hit.document_id)
                .collect();
            assert_eq!(ids, baseline_ids, "search state changed after {name}");
            assert_eq!(engine.list_types().expect("inventory"), vec!["Note"]);
            assert!(
                engine
                    .list_degraded()
                    .expect("degraded inventory")
                    .is_empty()
            );
        }
    }

    fn assert_napi_unusable<T>(result: NapiResult<T>) {
        let error = match result {
            Ok(_) => panic!("operation unexpectedly succeeded"),
            Err(error) => error,
        };
        assert!(
            error.reason.starts_with("[ERR_OKF_INDEX_UNUSABLE]"),
            "unexpected error: {}",
            error.reason
        );
    }

    fn add_record_without_title(engine: &mut Engine) {
        let mut doc = TantivyDocument::default();
        doc.add_text(engine.fields.section_id, "corrupt#root");
        doc.add_text(engine.fields.document_id, "corrupt");
        doc.add_text(engine.fields.conformance, "strict");
        doc.add_text(engine.fields.path, "corrupt.md");
        doc.add_text(engine.fields.heading, "Corrupt");
        doc.add_text(engine.fields.body, "corruptneedle");
        doc.add_u64(engine.fields.start_line, 1);
        doc.add_u64(engine.fields.end_line, 1);
        engine
            .writer
            .add_document(doc)
            .expect("corrupt fixture should stage");
        engine.commit("corrupt fixture").expect("fixture commit");
    }

    #[test]
    fn missing_or_wrong_stored_fields_are_private_invariant_errors() {
        let (_, fields) = schema();
        let mut doc = TantivyDocument::default();

        assert!(matches!(
            required_text(&doc, fields.title, "title"),
            Err(EngineError::StoredInvariant(_))
        ));

        doc.add_u64(fields.title, 1);
        assert!(matches!(
            required_text(&doc, fields.title, "title"),
            Err(EngineError::StoredInvariant(_))
        ));
    }

    #[test]
    fn stored_record_invariant_failure_poisons_every_later_native_operation() {
        let native = NativeOkfSearch::from_prepared(vec![document(strict_section(
            "first",
            "healthy needle",
        ))])
        .expect("baseline");
        add_record_without_title(&mut native.inner.lock());

        // JS error projection requires a live Env; the addon fixture test checks
        // these exported methods. Keep the corruption/state transition proof here.
        assert_napi_unusable(native.inner.lock().search("corruptneedle", None));
        assert_napi_unusable(native.inner.lock().search("healthy", None));
        assert_napi_unusable(native.inner.lock().index_stats().map_err(native_error));
        assert_napi_unusable(native.inner.lock().list_types().map_err(native_error));
        assert_napi_unusable(native.inner.lock().list_degraded().map_err(native_error));
        assert_napi_unusable(native.auto_suggest("healthy".to_owned(), None));
        assert_napi_unusable(native.ingest_prepared(document(strict_section("second", "healthy"))));
        assert_napi_unusable(native.remove_document("first".to_owned()));
    }

    #[test]
    fn search_option_and_query_failures_do_not_poison_the_engine() {
        let engine = Engine::new(vec![document(strict_section("first", "healthy needle"))])
            .expect("baseline");

        let mut invalid = search_options(&["body"], "any");
        invalid.match_mode = Some("invalid".to_owned());
        let error = engine
            .search("healthy", Some(invalid))
            .expect_err("invalid options");
        assert!(error.reason.starts_with("[ERR_OKF_INVALID_SEARCH_OPTIONS]"));
        assert!(engine.poisoned.lock().is_none());

        engine
            .query_results
            .lock()
            .push_back(Err(tantivy::TantivyError::InvalidArgument(
                "query failed".to_owned(),
            )));
        let error = engine
            .search("healthy", Some(search_options(&["body"], "any")))
            .expect_err("query failure");
        assert!(error.reason.starts_with("[ERR_OKF_NATIVE]"));
        assert!(engine.poisoned.lock().is_none());

        assert_eq!(engine.list_types().expect("still usable"), ["Note"]);
        assert_eq!(
            engine
                .search("healthy", Some(search_options(&["body"], "any")))
                .expect("later search")
                .len(),
            1
        );
    }

    #[test]
    fn count_verification_errors_follow_the_mutation_lifecycle() {
        let count_error = || tantivy::TantivyError::InvalidArgument("count failed".to_owned());

        let mut precommit = Engine::new(vec![document(strict_section("first", "needle"))])
            .expect("precommit baseline");
        precommit.count_results.push_back(Err(count_error()));
        let error = precommit
            .ingest(document(strict_section("second", "needle")))
            .expect_err("precommit count error");
        assert!(matches!(error, EngineError::Tantivy(_)));
        assert!(precommit.poisoned.lock().is_none());
        assert_eq!(precommit.list_types().expect("still usable"), ["Note"]);
        assert!(
            precommit
                .search("needle", Some(search_options(&["body"], "any")))
                .expect("unchanged search")
                .iter()
                .all(|hit| hit.document_id == "first")
        );

        let mut ingest = Engine::new(vec![document(strict_section("first", "needle"))])
            .expect("ingest baseline");
        ingest.count_results.push_back(Ok(0));
        ingest.count_results.push_back(Err(count_error()));
        let error = ingest
            .ingest(document(strict_section("second", "needle")))
            .expect_err("post-commit count error");
        assert!(matches!(error, EngineError::Poisoned(_)));
        assert!(matches!(ingest.list_types(), Err(EngineError::Poisoned(_))));

        let mut remove = Engine::new(vec![document(strict_section("first", "needle"))])
            .expect("remove baseline");
        remove.count_results.push_back(Ok(1));
        remove.count_results.push_back(Ok(1));
        let error = remove
            .remove("first")
            .expect_err("post-commit count mismatch");
        assert!(matches!(error, EngineError::Poisoned(_)));
        assert!(matches!(remove.list_types(), Err(EngineError::Poisoned(_))));
    }

    #[test]
    fn text_options_change_retrieval_and_ranking() {
        let mut both = document(strict_section("both", "alpha beta"));
        both.title = "plain".to_owned();
        let mut alpha = document(strict_section("alpha", "alpha"));
        alpha.title = "plain".to_owned();
        let engine = Engine::new(vec![both, alpha]).expect("engine");
        assert_eq!(
            engine
                .search("alpha beta", Some(search_options(&["body"], "any")))
                .expect("any")
                .len(),
            2
        );
        assert_eq!(
            engine
                .search("alpha beta", Some(search_options(&["body"], "all")))
                .expect("all")[0]
                .document_id,
            "both"
        );

        let mut cross_field = document(strict_section("cross-field", "beta"));
        cross_field.title = "alpha".to_owned();
        let cross_field = Engine::new(vec![cross_field]).expect("cross-field engine");
        assert_eq!(
            cross_field
                .search(
                    "alpha beta",
                    Some(search_options(&["title", "body"], "all")),
                )
                .expect("cross-field all")
                .len(),
            1
        );

        let mut title_hit = document(strict_section("title-hit", "plain body"));
        title_hit.title = "exclusive needle".to_owned();
        let fields = Engine::new(vec![title_hit]).expect("fields engine");
        assert_eq!(
            fields
                .search("exclusive", Some(search_options(&["title"], "any")))
                .expect("included field")
                .len(),
            1
        );
        assert!(
            fields
                .search("exclusive", Some(search_options(&["body"], "any")))
                .expect("excluded field")
                .is_empty()
        );

        let mut title_rank = document(strict_section("title-rank", "plain"));
        title_rank.title = "rankneedle".to_owned();
        let mut body_rank = document(strict_section("body-rank", "rankneedle"));
        body_rank.title = "plain".to_owned();
        let ranking = Engine::new(vec![title_rank, body_rank]).expect("ranking");
        let default = ranking
            .search(
                "rankneedle",
                Some(search_options(&["title", "body"], "any")),
            )
            .expect("default ranking");
        assert_eq!(default[0].document_id, "title-rank");
        let mut boosted = search_options(&["title", "body"], "any");
        boosted.boost = Some(SearchBoost {
            resource: None,
            title: Some(0.1),
            heading: None,
            description: None,
            tags: None,
            document_type: None,
            sources: None,
            body: Some(10.0),
        });
        let boosted = ranking
            .search("rankneedle", Some(boosted))
            .expect("boosted ranking");
        assert_eq!(boosted[0].document_id, "body-rank");
    }

    #[test]
    fn matched_fields_handles_nonmatching_probes_after_removal() {
        let mut kept = document(strict_section("kept", "a md inventoryneedle"));
        kept.title = "kept".to_owned();
        let removed = document(strict_section("removed", "nested removedneedle"));
        let mut engine = Engine::new(vec![kept, removed]).expect("engine");

        assert!(engine.remove("removed").expect("remove"));

        let hits = engine
            .search(
                "a nested md",
                Some(search_options(
                    &[
                        "resource",
                        "title",
                        "heading",
                        "description",
                        "tags",
                        "type",
                        "sources",
                        "body",
                    ],
                    "any",
                )),
            )
            .expect("search after removal");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].document_id, "kept");
        assert_eq!(hits[0].matched_fields, vec!["body"]);
    }

    #[test]
    fn prefix_fuzzy_matched_fields_and_snippets_use_production_search() {
        let mut value = document(strict_section(
            "search-contract",
            "alpha architecture retrieval",
        ));
        value.title = "alpha architecture retrieval".to_owned();
        value.description = "alpha architecture retrieval".to_owned();
        let engine = Engine::new(vec![value]).expect("engine");

        assert_eq!(
            engine
                .search("arc", Some(search_options(&["body"], "any")))
                .expect("three character prefix")
                .len(),
            1
        );
        assert!(
            engine
                .search("ar", Some(search_options(&["body"], "any")))
                .expect("short prefix guard")
                .is_empty()
        );
        assert!(
            engine
                .search("arc alpha", Some(search_options(&["body"], "all")))
                .expect("non-final prefix guard")
                .is_empty()
        );

        let mut fuzzy = search_options(&["body"], "any");
        fuzzy.fuzzy = Some(Either::A(false));
        assert!(
            engine
                .search("rexxieval", Some(fuzzy))
                .expect("fuzzy off")
                .is_empty()
        );
        let mut fuzzy = search_options(&["body"], "any");
        fuzzy.fuzzy = Some(Either::A(true));
        assert_eq!(
            engine
                .search("rexrieval", Some(fuzzy))
                .expect("fuzzy on")
                .len(),
            1
        );
        let mut fuzzy = search_options(&["body"], "any");
        fuzzy.fuzzy = Some(Either::B(0.1));
        assert!(
            engine
                .search("rexxieval", Some(fuzzy))
                .expect("distance one")
                .is_empty()
        );
        let mut fuzzy = search_options(&["body"], "any");
        fuzzy.fuzzy = Some(Either::B(0.2));
        assert!(
            engine
                .search("rexxieval", Some(fuzzy))
                .expect("nine scalars at .2 allow only one edit")
                .is_empty()
        );

        let hit = engine
            .search(
                "retrieval",
                Some(search_options(&["title", "description", "body"], "any")),
            )
            .expect("matched fields")
            .remove(0);
        assert_eq!(hit.matched_fields, ["title", "description", "body"]);

        let long_text = format!("{} exactsnippet {}", "x".repeat(190), "y".repeat(190));
        let snippet_engine = Engine::new(vec![document(strict_section("snippet", &long_text))])
            .expect("snippet engine");
        let snippet = &snippet_engine
            .search("exactsnippet", Some(search_options(&["body"], "any")))
            .expect("snippet search")[0]
            .snippet;
        assert!(snippet.contains("exactsnippet"));
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        let snippet_units = snippet
            .chars()
            .map(|character| character.len_utf16())
            .sum::<usize>();
        assert!(
            snippet_units <= 242,
            "snippet was {snippet_units} UTF-16 units"
        );
    }

    #[test]
    fn snippets_keep_ascii_windows_and_ellipsis_outside_budget() {
        assert_eq!(
            make_snippet("prefix needle suffix", Some(7), 13),
            "prefix needle…"
        );
        assert_eq!(make_snippet("prefix text", None, 4), "pref…");

        let text = format!("{}needle{}", "x".repeat(90), "y".repeat(200));
        let snippet = make_snippet(&text, Some(90), 100);
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));
        let window = snippet
            .strip_prefix('…')
            .and_then(|value| value.strip_suffix('…'))
            .expect("snippet should have both ellipses");
        assert_eq!(
            window
                .chars()
                .map(|character| character.len_utf16())
                .sum::<usize>(),
            100
        );
        assert_eq!(
            snippet
                .chars()
                .map(|character| character.len_utf16())
                .sum::<usize>(),
            102
        );
    }

    #[test]
    fn snippets_count_cjk_as_utf16_units() {
        let text = format!("{}tail", "中".repeat(300));
        let default = make_snippet(&text, None, 240);
        assert_eq!(
            default.strip_suffix('…').expect("truncated CJK snippet"),
            "中".repeat(240)
        );
        assert_eq!(default.len(), 240 * 3 + "…".len());
        assert_eq!(
            make_snippet(&text, None, 80)
                .strip_suffix('…')
                .expect("short CJK snippet"),
            "中".repeat(80)
        );
    }

    #[test]
    fn snippets_count_emoji_as_two_units_without_splitting_scalars() {
        assert_eq!(make_snippet("a😀z", None, 1), "a…");
        assert_eq!(make_snippet("😀a😀z", None, 3), "😀a…");
        assert_eq!(make_snippet("ab😀z", None, 3), "ab…");
    }

    #[test]
    fn snippets_count_combining_marks_as_separate_units() {
        assert_eq!(make_snippet("e\u{301}x", None, 1), "e…");
        assert_eq!(make_snippet("e\u{301}x", None, 2), "e\u{301}…");
    }

    #[test]
    fn snippets_keep_ascii_matches_after_non_ascii_lookbehind() {
        let text = format!("{}needle{}", "中".repeat(100), "x".repeat(200));
        let snippet = make_snippet(&text, Some("中".repeat(100).len()), 240);

        assert_eq!(
            snippet,
            format!("…{}needle{}…", "中".repeat(80), "x".repeat(154))
        );
    }

    #[test]
    fn snippet_length_validation_uses_positive_safe_integer_counts() {
        let default = resolve_options(Some(search_options(&["body"], "any")))
            .expect("default snippet length");
        assert_eq!(default.snippet_length, DEFAULT_SNIPPET_LENGTH);

        let mut one_unit = search_options(&["body"], "any");
        one_unit.snippet_length = Some(1.0);
        assert_eq!(
            resolve_options(Some(one_unit))
                .expect("one-unit snippet length")
                .snippet_length,
            1,
        );

        for value in [
            0.0,
            -1.0,
            1.5,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            MAX_SAFE_INTEGER as f64 + 1.0,
        ] {
            let mut invalid = search_options(&["body"], "any");
            invalid.snippet_length = Some(value);
            let error = resolve_options(Some(invalid)).expect_err("invalid snippet length");
            assert!(
                error
                    .to_string()
                    .contains("[ERR_OKF_INVALID_SEARCH_OPTIONS] snippetLength must be a finite positive integer"),
                "unexpected error: {error}"
            );
        }
    }

    fn reset_search_work() {
        SEARCH_WORK.with(|work| *work.borrow_mut() = SearchWorkCounters::default());
        reset_snippet_work();
    }

    fn assert_current_view(engine: &Engine) {
        assert!(
            engine
                .forward_fields
                .as_ref()
                .expect("automatic view")
                .matches_searcher(&engine.reader.searcher())
        );
        assert!(engine.poisoned.lock().is_none());
    }

    fn assert_annotation_route(engine: &Engine, query: &str, forward: bool) {
        reset_search_work();
        let hits = engine
            .search(query, Some(search_options(&["body"], "any")))
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].matched_fields, ["body"]);
        assert!(hits[0].snippet.contains(query));
        SEARCH_WORK.with(|work| {
            let work = work.borrow();
            assert_eq!(work.forward_dispatches, usize::from(forward));
            assert_eq!(work.fallback_dispatches, usize::from(!forward));
        });
        assert!(engine.poisoned.lock().is_none());
    }

    #[test]
    fn committed_search_reuses_pipeline_and_keeps_its_pinned_generation() {
        let mut accepted = document(strict_section("accepted", "needle retrieval"));
        let mut other_section = strict_section("accepted", "needle retrieval extra");
        other_section.section_id = "accepted#other".into();
        accepted.sections.push(other_section);
        let mut rejected = document(strict_section("rejected", "needle retrieval"));
        rejected.document_type = "Decision".into();
        let mut engine = Engine::new(vec![accepted, rejected]).unwrap();
        let pinned = engine.reader.searcher();
        let mut cases = Vec::new();
        for mode in ["any", "all"] {
            for query in ["needle retrieval", "needle retr", "needle rexrieval"] {
                let mut options = search_options(&["body"], mode);
                options.fuzzy = Some(Either::B(0.2));
                options.limit = Some(1.0);
                options.snippet_length = Some(12.0);
                let mut filter = where_filter();
                filter.types = Some(vec!["Note".into()]);
                options.where_filter = Some(filter);
                let expected = engine.search(query, Some(options.clone())).unwrap();
                assert_eq!(expected.len(), 1);
                for view in [engine.forward_fields.as_ref(), None] {
                    reset_search_work();
                    let actual = search_committed(
                        &pinned,
                        &engine.fields,
                        view,
                        query,
                        Some(options.clone()),
                    )
                    .unwrap();
                    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
                    SEARCH_WORK.with(|work| {
                        assert_eq!(
                            work.borrow().fallback_dispatches,
                            usize::from(view.is_none())
                        );
                    });
                }
                cases.push((query, options, format!("{expected:?}")));
            }
        }
        engine
            .ingest(document(strict_section("accepted", "replacement")))
            .unwrap();
        for (query, options, expected) in cases {
            let actual =
                search_committed(&pinned, &engine.fields, None, query, Some(options.clone()))
                    .unwrap();
            assert_eq!(format!("{actual:?}"), expected);
            assert!(engine.search(query, Some(options)).unwrap().is_empty());
        }
    }

    #[test]
    fn match_score_storage_grows_only_with_actual_matches() {
        let mut documents = (0..512)
            .map(|i| document(section(&format!("unmatched{i}"), "plain")))
            .collect::<Vec<_>>();
        documents.push(document(section("matched", "needle")));
        let engine = Engine::new(documents).unwrap();
        let searcher = engine.reader.searcher();
        assert_eq!(searcher.num_docs(), 513);

        for (text, expected) in [("needle", 1), ("absent", 0)] {
            let plan = snippet_plan(text, 0.0, &["body"], "any");
            let query = build_query(&plan, &engine.fields).unwrap();
            let weight = query
                .weight(tantivy::query::EnableScoring::enabled_from_searcher(
                    &searcher,
                ))
                .unwrap();
            let mut fruits = Vec::new();
            for (ordinal, reader) in searcher.segment_readers().iter().enumerate() {
                let child = MatchScores.for_segment(ordinal as u32, reader).unwrap();
                assert_eq!(child.matches.capacity(), 0, "no corpus-sized reservation");
                let matches = MatchScores
                    .collect_segment(weight.as_ref(), ordinal as u32, reader)
                    .unwrap();
                assert!(matches.capacity() <= 4 * matches.len());
                fruits.push(matches);
            }
            let matches = MatchScores.merge_fruits(fruits).unwrap();
            assert_eq!(matches.len(), expected);
            assert!(matches.capacity() <= 4 * expected);
            assert_eq!(
                matches,
                searcher.search(query.as_ref(), &MatchScores).unwrap()
            );
        }
    }

    #[test]
    fn match_scores_preserve_topdocs_score_bits_ties_filters_and_deletions() {
        let (schema, fields) = schema();
        let index = Index::create_in_ram(schema);
        index.tokenizers().register(TOKENIZER, analyzer());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        let mut id = 0;
        for _ in 0..2 {
            // Keep the singleton DisMax score-path discrepancy fixture, plus ties
            // across physical segments and genuine text matches rejected by type.
            for (title, body) in [("ev", "ev"), ("ev", "plain"), ("plain", "ev")] {
                for document_type in ["Note", "Article"] {
                    let mut doc = TantivyDocument::default();
                    doc.add_text(fields.section_id, id.to_string());
                    doc.add_text(fields.title, title);
                    doc.add_text(fields.body, body);
                    doc.add_text(fields.type_exact, document_type);
                    writer.add_document(doc).unwrap();
                    id += 1;
                }
            }
            writer.commit().unwrap();
        }
        writer.delete_term(Term::from_field_text(fields.section_id, "0"));
        writer.commit().unwrap();
        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.segment_readers().len(), 2);
        assert_eq!(searcher.num_docs(), 11);
        assert!(
            searcher
                .segment_readers()
                .iter()
                .any(|r| r.num_deleted_docs() > 0)
        );

        for mode in ["any", "all"] {
            for text in ["ev", "ev plain", "ev plaim"] {
                for document_type in [None, Some("Note"), Some("missing")] {
                    let mut plan = snippet_plan(text, 0.2, &["title", "body"], mode);
                    if let Some(document_type) = document_type {
                        plan.options.where_filter.types = Some([document_type.to_owned()].into());
                    }
                    let query = build_query(&plan, &fields).unwrap();
                    let expected = searcher
                        .search(
                            query.as_ref(),
                            &TopDocs::with_limit(searcher.num_docs() as usize).order_by_score(),
                        )
                        .unwrap();
                    let actual = searcher.search(query.as_ref(), &MatchScores).unwrap();
                    let bits = |hits: &[(Score, DocAddress)]| {
                        hits.iter()
                            .map(|(score, address)| (score.to_bits(), *address))
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(
                        bits(&actual),
                        bits(&expected),
                        "{mode} {text} {document_type:?}"
                    );
                    assert!(actual.iter().all(|(_, address)| {
                        !searcher
                            .segment_reader(address.segment_ord)
                            .is_deleted(address.doc_id)
                    }));
                    if document_type == Some("missing") {
                        assert!(actual.is_empty());
                        assert_eq!(actual.capacity(), 0);
                    } else {
                        assert!(!actual.is_empty());
                        assert!(actual.windows(2).any(|pair| pair[0].0 == pair[1].0));
                        assert!(actual.windows(2).all(|pair| {
                            pair[0].0 > pair[1].0
                                || (pair[0].0 == pair[1].0 && pair[0].1 < pair[1].1)
                        }));
                    }
                }
            }
        }
    }

    #[test]
    fn one_collection_survives_crowding_equal_scores_and_all_limit_prefixes() {
        let mut crowded = document(strict_section("crowded", "needle"));
        crowded.sections = (0..140)
            .map(|i| {
                let mut value = section("crowded", "needle");
                value.section_id = format!("crowded#{i:03}");
                value
            })
            .collect();
        let mut documents = vec![crowded];
        documents
            .extend((0..105).map(|i| document(strict_section(&format!("doc{i:03}"), "needle"))));
        let mut degraded = document(strict_section("000-degraded", "needle"));
        degraded.conformance = "degraded".into();
        degraded.status = None;
        degraded.trust_tier = None;
        degraded.staleness_classified = false;
        degraded.diagnostics.push(Diagnostic {
            code: "ERR_OKF_FIELD".into(),
            message: "fixture".into(),
            field: Some("status".into()),
            path: degraded.path.clone(),
        });
        documents.push(degraded);
        // The lexically first section arrives last, after several fetch windows.
        documents.push(document(strict_section("000-winner", "needle")));
        let mut engine = Engine::new(documents).unwrap();
        let mut options = search_options(&["body"], "any");
        options.limit = Some(1000.0);
        let full = engine.search("needle", Some(options)).unwrap();
        assert_eq!(full.len(), 108);
        assert_eq!(full[0].document_id, "000-winner");
        assert_eq!(full.last().unwrap().document_id, "000-degraded");
        assert_eq!(full[1].section_id, "crowded#000");
        assert!(full.iter().all(|hit| hit.score == full[0].score));
        for limit in [1, 2, 5, 10, 100] {
            for mode in ["any", "all"] {
                let view = if mode == "all" {
                    engine.forward_fields.take()
                } else {
                    None
                };
                reset_search_work();
                let mut options = search_options(&["body"], mode);
                options.limit = Some(limit as f64);
                let hits = engine.search("needle", Some(options)).unwrap();
                assert_eq!(format!("{hits:?}"), format!("{:?}", &full[..limit]));
                SEARCH_WORK.with(|work| {
                    let work = work.borrow();
                    assert_eq!(work.collections, 1);
                    assert!(work.materialization_windows >= if limit == 100 { 1 } else { 2 });
                    assert_eq!(
                        work.stored_record_reads.len(),
                        engine.reader.searcher().num_docs() as usize
                    );
                    // Every score ties, so Tantivy's output is in DocAddress order.
                    // Strict ordering also proves no record was read twice across windows.
                    assert!(
                        work.stored_record_reads
                            .windows(2)
                            .all(|pair| pair[0] < pair[1])
                    );
                    assert_eq!(work.forward_dispatches, usize::from(mode == "any"));
                    assert_eq!(work.fallback_dispatches, usize::from(mode == "all"));
                });
                if mode == "all" {
                    engine.forward_fields = view;
                }
                let work = snippet_work();
                assert_eq!(work.body_scans, limit);
                assert_eq!(work.matched_field_probes, limit);
                assert_eq!(
                    work.scanned_sections,
                    hits.iter()
                        .map(|hit| hit.section_id.clone())
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn widening_reads_a_corrupt_record_only_when_its_prefix_is_exposed() {
        let mut crowded = document(strict_section("crowded", "corruptneedle corruptneedle"));
        crowded.sections = (0..FETCH_FLOOR)
            .map(|i| {
                let mut value = section("crowded", "corruptneedle corruptneedle");
                value.section_id = format!("crowded#{i:03}");
                value
            })
            .collect();
        let mut engine = Engine::new(vec![crowded]).unwrap();
        add_record_without_title(&mut engine);
        let mut options = search_options(&["body"], "any");
        options.limit = Some(1.0);
        reset_search_work();
        let hits = engine
            .search("corruptneedle", Some(options.clone()))
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].section_id, "crowded#000");
        assert!(engine.poisoned.lock().is_none());
        SEARCH_WORK.with(|work| {
            let work = work.borrow();
            assert_eq!(work.materialization_windows, 1);
            assert_eq!(work.stored_record_reads.len(), FETCH_FLOOR);
        });

        options.limit = Some(2.0);
        reset_search_work();
        assert_napi_unusable(engine.search("corruptneedle", Some(options)));
        assert!(engine.poisoned.lock().is_some());
        SEARCH_WORK.with(|work| {
            let work = work.borrow();
            assert_eq!(work.collections, 1);
            assert_eq!(work.materialization_windows, 2);
            assert_eq!(work.stored_record_reads.len(), FETCH_FLOOR + 1);
            assert_eq!(
                work.stored_record_reads
                    .iter()
                    .collect::<HashSet<_>>()
                    .len(),
                FETCH_FLOOR + 1
            );
            assert_eq!(work.forward_dispatches, 0);
            assert_eq!(work.fallback_dispatches, 0);
        });
        assert_eq!(snippet_work(), SnippetWorkCounters::default());
    }

    #[test]
    fn matching_type_rejections_do_no_annotation_work_or_change_survivor_scores() {
        let accepted = document(strict_section("accepted", "needle retrieval"));
        let mut rejected = document(strict_section("rejected", "needle retrieval"));
        rejected.document_type = "Decision".into();
        let mut engine = Engine::new(vec![accepted, rejected]).unwrap();
        for forward in [true, false] {
            let view = if forward {
                None
            } else {
                engine.forward_fields.take()
            };
            for mode in ["any", "all"] {
                // Two occurrences exercise fused scoring, including fuzzy expansion.
                // The singleton can match only through fuzzy expansion, not exact/prefix.
                for (query, ratio) in [
                    ("needle retrieval", 0.0),
                    ("needle rexrieval", 0.2),
                    ("rexrieval", 0.2),
                ] {
                    let mut options = search_options(&["body"], mode);
                    options.fuzzy = Some(Either::B(ratio));
                    let baseline = engine.search(query, Some(options.clone())).unwrap();
                    assert_eq!(
                        baseline
                            .iter()
                            .map(|hit| hit.document_id.as_str())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from(["accepted", "rejected"]),
                        "both types must match {query:?} in {mode} mode"
                    );
                    let survivor = baseline
                        .iter()
                        .find(|hit| hit.document_id == "accepted")
                        .unwrap();
                    let mut filter = where_filter();
                    filter.types = Some(vec!["Note".into()]);
                    options.where_filter = Some(filter);
                    reset_search_work();
                    let hits = engine.search(query, Some(options.clone())).unwrap();
                    assert_eq!(hits.len(), 1);
                    assert_eq!(hits[0].score.to_bits(), survivor.score.to_bits());
                    assert_eq!(format!("{:?}", hits[0]), format!("{survivor:?}"));
                    let work = snippet_work();
                    assert_eq!(work.body_scans, 1);
                    assert_eq!(work.scanned_sections, ["accepted#root"]);
                    assert_eq!(work.matched_field_probes, 1);
                    assert_eq!(
                        work.matched_field_probe_identities,
                        [("accepted#root".into(), "body".into())]
                    );
                    SEARCH_WORK.with(|work| {
                        let work = work.borrow();
                        assert_eq!(work.collections, 1);
                        assert_eq!(work.stored_record_reads.len(), 1);
                        assert_eq!(work.forward_dispatches, usize::from(forward));
                        assert_eq!(work.fallback_dispatches, usize::from(!forward));
                    });

                    options.where_filter.as_mut().unwrap().types = Some(vec!["missing".into()]);
                    reset_search_work();
                    assert!(engine.search(query, Some(options)).unwrap().is_empty());
                    assert_eq!(snippet_work(), SnippetWorkCounters::default());
                    SEARCH_WORK.with(|work| {
                        let work = work.borrow();
                        assert_eq!(work.collections, 1);
                        assert!(work.stored_record_reads.is_empty());
                    });
                }
            }
            if !forward {
                engine.forward_fields = view;
            }
        }
    }

    #[test]
    fn empty_filtered_and_zero_limit_searches_do_no_selected_hit_work() {
        for documents in [vec![], vec![document(strict_section("only", "needle"))]] {
            let engine = Engine::new(documents).unwrap();
            assert_current_view(&engine);
            for query in ["", "absent"] {
                reset_search_work();
                let mut options = search_options(&["body"], "all");
                let mut filter = where_filter();
                filter.types = Some(vec!["missing".into()]);
                options.where_filter = Some(filter);
                assert!(engine.search(query, Some(options)).unwrap().is_empty());
                assert_eq!(snippet_work(), SnippetWorkCounters::default());
                SEARCH_WORK.with(|work| {
                    assert_eq!(
                        work.borrow().collections,
                        usize::from(!query.is_empty() && !engine.documents.is_empty())
                    )
                });
            }
            reset_search_work();
            let mut options = search_options(&["body"], "any");
            options.limit = Some(0.0);
            options.where_filter = Some(where_filter());
            assert!(engine.search("needle", Some(options)).unwrap().is_empty());
            SEARCH_WORK.with(|work| assert_eq!(work.borrow().collections, 0));
            assert_eq!(snippet_work(), SnippetWorkCounters::default());
        }
    }

    #[test]
    fn central_dispatch_uses_absent_or_stale_view_and_checks_addresses_first() {
        let mut engine = Engine::new(vec![document(strict_section("selected", "needle"))]).unwrap();
        assert_annotation_route(&engine, "needle", true);
        let stale = engine.forward_fields.take();
        assert_annotation_route(&engine, "needle", false);
        engine
            .ingest(document(strict_section("selected", "replacementneedle")))
            .unwrap();
        assert_current_view(&engine);
        engine.forward_fields = stale;
        assert!(
            !engine
                .forward_fields
                .as_ref()
                .unwrap()
                .matches_searcher(&engine.reader.searcher())
        );
        assert_annotation_route(&engine, "replacementneedle", false);

        let searcher = engine.reader.searcher();
        let plan = snippet_plan("replacementneedle", 0.2, &["body"], "any");
        let query = build_query(&plan, &engine.fields).unwrap();
        let (score, address) = searcher
            .search(query.as_ref(), &TopDocs::with_limit(1).order_by_score())
            .unwrap()[0];
        let candidate = Candidate {
            score,
            record: read_record(&searcher, &engine.fields, address).unwrap(),
        };
        let expected = engine
            .selected_annotations(&searcher, &plan, std::slice::from_ref(&candidate))
            .unwrap();
        assert_eq!(expected, [vec!["body".to_owned()]]);
        for route in 0..3 {
            engine.forward_fields = match route {
                0 => None,
                1 => build_forward_fields(&engine.reader, &engine.fields, None).ok(),
                _ => {
                    let other = Engine::new(vec![]).unwrap();
                    other.forward_fields
                }
            };
            reset_search_work();
            assert_eq!(
                engine
                    .selected_annotations(&searcher, &plan, std::slice::from_ref(&candidate))
                    .unwrap(),
                expected
            );
            SEARCH_WORK.with(|work| {
                assert_eq!(work.borrow().forward_dispatches, usize::from(route == 1));
                assert_eq!(work.borrow().fallback_dispatches, usize::from(route != 1));
            });
            for address in [
                DocAddress::new(u32::MAX, 0),
                DocAddress::new(candidate.record.address.segment_ord, u32::MAX),
            ] {
                let mut invalid = candidate.clone();
                invalid.record.address = address;
                reset_search_work();
                assert!(matches!(
                    engine.selected_annotations(&searcher, &plan, &[invalid]),
                    Err(EngineError::StoredInvariant(_))
                ));
                SEARCH_WORK.with(|work| {
                    assert_eq!(work.borrow().forward_dispatches, 0);
                    assert_eq!(work.borrow().fallback_dispatches, 0);
                });
            }
        }
    }

    #[test]
    fn automatic_view_tracks_mutations_deleted_slots_merge_and_reload() {
        let mut engine = Engine::new(vec![
            document(strict_section("changing", "oldneedle")),
            document(strict_section("retained", "retainedneedle")),
        ])
        .unwrap();
        engine
            .writer
            .set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        let segments = engine._index.searchable_segment_ids().unwrap();
        if segments.len() > 1 {
            engine.writer.merge(&segments).wait().unwrap();
            engine.commit("initial fixture merge").unwrap();
        }
        assert_current_view(&engine);
        let old_searcher = engine.reader.searcher();
        let old_view = engine.forward_fields.take().unwrap();
        engine
            .ingest(document(strict_section("changing", "newneedle")))
            .unwrap();
        assert_current_view(&engine);
        assert!(!old_view.matches_searcher(&engine.reader.searcher()));
        assert!(old_view.matches_searcher(&old_searcher));
        let searcher = engine.reader.searcher();
        assert!(
            searcher
                .segment_readers()
                .iter()
                .map(|r| u64::from(r.max_doc()))
                .sum::<u64>()
                > searcher.num_docs()
        );
        let deleted = searcher
            .segment_readers()
            .iter()
            .enumerate()
            .find_map(|(ord, reader)| {
                (0..reader.max_doc())
                    .find(|doc| reader.is_deleted(*doc))
                    .map(|doc| DocAddress::new(ord as u32, doc))
            })
            .unwrap();
        let invalid = Candidate {
            score: 1.0,
            record: read_record(&searcher, &engine.fields, deleted).unwrap(),
        };
        let plan = snippet_plan("oldneedle", 0.0, &["body"], "any");
        let view = engine.forward_fields.take();
        assert!(matches!(
            engine.selected_annotations(&searcher, &plan, std::slice::from_ref(&invalid)),
            Err(EngineError::StoredInvariant(_))
        ));
        engine.forward_fields = view;
        assert!(matches!(
            engine.selected_annotations(&searcher, &plan, &[invalid]),
            Err(EngineError::StoredInvariant(_))
        ));
        assert_annotation_route(&engine, "newneedle", true);
        assert!(
            engine
                .search("oldneedle", Some(search_options(&["body"], "any")))
                .unwrap()
                .is_empty()
        );
        let builds = FORWARD_BUILD_COUNT.with(|count| count.get());
        assert!(!engine.remove("absent").unwrap());
        let mut rejected = document(strict_section("changing", "rejectedneedle"));
        rejected.path = "changed-path.md".into();
        assert!(matches!(
            engine.ingest(rejected),
            Err(EngineError::Invalid(_))
        ));
        assert_eq!(FORWARD_BUILD_COUNT.with(|count| count.get()), builds);
        assert_current_view(&engine);
        assert_annotation_route(&engine, "newneedle", true);
        assert!(engine.remove("changing").unwrap());
        assert_current_view(&engine);
        assert!(
            engine
                .search("newneedle", Some(search_options(&["body"], "any")))
                .unwrap()
                .is_empty()
        );
        engine
            .ingest(document(strict_section("changing", "reinsertedneedle")))
            .unwrap();
        assert_current_view(&engine);
        assert_annotation_route(&engine, "reinsertedneedle", true);
        let stale = engine.forward_fields.take().unwrap();
        let segments = engine._index.searchable_segment_ids().unwrap();
        assert!(segments.len() > 1);
        engine.writer.merge(&segments).wait().unwrap();
        engine.commit("merge and reload").unwrap();
        assert_current_view(&engine);
        assert!(!stale.matches_searcher(&engine.reader.searcher()));
        assert_annotation_route(&engine, "reinsertedneedle", true);
        assert_annotation_route(&engine, "retainedneedle", true);
        engine.commit("manual reload without writes").unwrap();
        assert_current_view(&engine);
        assert_annotation_route(&engine, "reinsertedneedle", true);
    }

    #[test]
    fn optional_view_failure_discards_old_view_without_new_poison_and_recovers() {
        FORWARD_BUILD_FAILURE.with(|fail| fail.set(true));
        let mut engine =
            Engine::new(vec![document(strict_section("changing", "firstneedle"))]).unwrap();
        assert!(engine.forward_fields.is_none());
        assert_annotation_route(&engine, "firstneedle", false);
        engine
            .ingest(document(strict_section("changing", "secondneedle")))
            .unwrap();
        assert_current_view(&engine);
        assert_annotation_route(&engine, "secondneedle", true);
        FORWARD_BUILD_FAILURE.with(|fail| fail.set(true));
        engine
            .ingest(document(strict_section("changing", "thirdneedle")))
            .unwrap();
        assert!(
            engine.forward_fields.is_none(),
            "failed build must discard the previous view"
        );
        assert_annotation_route(&engine, "thirdneedle", false);
        assert!(
            engine
                .search("secondneedle", Some(search_options(&["body"], "any")))
                .unwrap()
                .is_empty()
        );
        engine
            .ingest(document(strict_section("retained", "retainedneedle")))
            .unwrap();
        assert_current_view(&engine);
        FORWARD_BUILD_FAILURE.with(|fail| fail.set(true));
        assert!(engine.remove("changing").unwrap());
        assert!(engine.forward_fields.is_none());
        assert_annotation_route(&engine, "retainedneedle", false);
        engine
            .ingest(document(strict_section("changing", "recoveredneedle")))
            .unwrap();
        assert_current_view(&engine);
        assert_annotation_route(&engine, "recoveredneedle", true);
    }

    #[test]
    fn raw_and_directory_preparation_get_automatic_views_including_empty_directory() {
        let root = tempfile::tempdir().unwrap();
        let empty = filesystem::prepare_directory(root.path()).unwrap();
        let engine = Engine::new(
            empty
                .into_iter()
                .map(PreparedEntry::into_document)
                .collect::<Result<_, _>>()
                .unwrap(),
        )
        .unwrap();
        assert_current_view(&engine);
        let markdown = "---\ntype: note\nstatus: invalid\n---\n# Raw\n\nrawneedle";
        std::fs::write(root.path().join("raw.md"), markdown).unwrap();
        let entries = filesystem::prepare_directory(root.path()).unwrap();
        let engine = Engine::new(
            entries
                .into_iter()
                .map(PreparedEntry::into_document)
                .collect::<Result<_, _>>()
                .unwrap(),
        )
        .unwrap();
        assert_current_view(&engine);
        assert_annotation_route(&engine, "rawneedle", true);
        let raw = prepare(("raw.md".to_owned().into(), markdown.to_owned().into()))
            .unwrap()
            .into_document()
            .unwrap();
        let native = NativeOkfSearch::from_prepared(vec![raw]).unwrap();
        assert_current_view(&native.inner.lock());
        assert_annotation_route(&native.inner.lock(), "rawneedle", true);
    }

    #[test]
    fn collapse_ties_and_adaptive_overfetch_use_production_code() {
        let record = |document_id: &str, section_id: &str, conformance: &str| Record {
            address: DocAddress::new(0, 0),
            document_id: document_id.to_owned(),
            title: String::new(),
            section_id: section_id.to_owned(),
            conformance: conformance.to_owned(),
            heading_path: String::new(),
            path: String::new(),
            start_line: 1,
            end_line: 1,
            text: String::new(),
        };
        let collapsed = collapse(vec![
            Candidate {
                score: 1.0,
                record: record("same", "z", "degraded"),
            },
            Candidate {
                score: 1.0,
                record: record("same", "y", "strict"),
            },
            Candidate {
                score: 1.0,
                record: record("same", "a", "strict"),
            },
            Candidate {
                score: 2.0,
                record: record("higher", "higher", "degraded"),
            },
        ]);
        assert_eq!(
            collapsed
                .iter()
                .map(|candidate| candidate.record.section_id.as_str())
                .collect::<Vec<_>>(),
            ["higher", "a"]
        );

        let mut crowded = document(strict_section("crowded", "crowdterm crowdterm"));
        crowded.sections = (0..40)
            .map(|index| {
                let mut section = crowded.sections[0].clone();
                section.section_id = format!("crowded#{index:02}");
                section.heading_path = format!("Section {index}");
                section.start_line = index as f64 + 1.0;
                section.end_line = index as f64 + 1.0;
                section
            })
            .collect();
        let other = document(strict_section("other", "crowdterm"));
        let engine = Engine::new(vec![crowded, other]).expect("crowded engine");
        let mut options = search_options(&["body"], "any");
        options.limit = Some(2.0);
        let hits = engine
            .search("crowdterm", Some(options))
            .expect("adaptive search");
        assert_eq!(
            hits.iter()
                .map(|hit| hit.document_id.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["crowded", "other"])
        );
    }
}
