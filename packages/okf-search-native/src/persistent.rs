//! Opt-in local-filesystem core, deliberately not exported to Node yet.
//!
//! A writer owns the root lock before resolving CURRENT. Batches are synchronous,
//! preflight all touched ownership against one committed view, then stage and
//! commit once. Conflicts are conservative: removing another document in the
//! same batch does not authorize taking its path or section IDs. Replacements
//! keep their path. No corpus-sized ownership map is retained.
//!
//! Views pin both a Searcher and an OS lease. Refresh builds a complete candidate
//! before replacing a view; old clones remain usable. Logical stats scan live
//! inventory markers only on request. There are no synthetic search documents.
//!
//! Stage failure rolls back, or invalidates the writer if rollback fails. Any
//! commit error invalidates it and reports uncertainty: reopen and reconcile the
//! touched documents/fingerprints before retrying. A successful commit remains
//! success even if refreshing the writer's view fails (the writer then requires
//! reopen). Close never commits. No abandoned directory reclamation is attempted.
#![allow(dead_code)] // Internal phase-1 API, consumer handles arrive separately.

use super::persistent_root as root;
use super::*;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tantivy::directory::MmapDirectory;

mod view;
#[allow(unused_imports)] // Cursor/page types are part of the phase-2 Rust API.
pub(crate) use view::{
    InventoryCursor, InventoryEntry, InventoryPage, PersistentReader, PersistentView,
};

#[derive(Debug, ThisError)]
pub(crate) enum PersistentError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid persistent index: {0}")]
    Invalid(String),
    #[error("persistent index writer is already open")]
    WriterBusy,
    #[error("persistent index is not initialized")]
    NotInitialized,
    #[error(transparent)]
    Tantivy(#[from] tantivy::TantivyError),
    #[error("writer must be reopened: {0}")]
    Unusable(String),
    #[error("commit outcome uncertain, reopen and reconcile touched documents: {0}")]
    Uncertain(String),
}

type Result<T> = std::result::Result<T, PersistentError>;

impl From<EngineError> for PersistentError {
    fn from(error: EngineError) -> Self {
        match error {
            EngineError::Tantivy(error) => Self::Tantivy(error),
            error => Self::Invalid(error.to_string()),
        }
    }
}

#[derive(Clone)]
struct PersistentFields {
    search: Fields,
    marker: Field,
    inventory: Field,
}

fn persistent_schema() -> (Schema, PersistentFields) {
    let (base, search) = schema_with_path_options(STRING | STORED);
    let mut builder = Schema::builder();
    for (_, entry) in base.fields() {
        builder.add_field(entry.clone());
    }
    let marker = builder.add_u64_field("inventory_marker", INDEXED);
    let inventory = builder.add_text_field("inventory", STORED);
    (
        builder.build(),
        PersistentFields {
            search,
            marker,
            inventory,
        },
    )
}

fn open_index(path: &Path) -> Result<(Index, PersistentFields)> {
    root::check_format(path)?;
    let directory =
        MmapDirectory::open(path).map_err(|error| PersistentError::Invalid(error.to_string()))?;
    let index = Index::open(directory)?;
    let (schema, fields) = persistent_schema();
    if index.schema() != schema {
        return Err(PersistentError::Invalid(
            "incompatible persistent schema".into(),
        ));
    }
    index.tokenizers().register(TOKENIZER, analyzer());
    Ok((index, fields))
}

/// Caller-provided versioned fingerprint belongs to the exact accepted source,
/// not a projection of prepared fields. The raw Node adapter will compute it.
#[derive(Clone)]
pub(crate) struct WriteDocument {
    pub(crate) document: PreparedDocument,
    pub(crate) fingerprint: String,
}

pub(crate) enum BatchOperation {
    Upsert(Box<WriteDocument>),
    Remove(String),
}

impl BatchOperation {
    fn document_id(&self) -> &str {
        match self {
            Self::Upsert(input) => &input.document.document_id,
            Self::Remove(id) => id,
        }
    }
}

/// Successful publication is never downgraded to rejection by a later refresh.
#[derive(Debug)]
pub(crate) struct CommitOutcome {
    pub(crate) opstamp: u64,
    pub(crate) refresh_error: Option<String>,
}

pub(crate) struct PersistentWriter {
    writer: Option<IndexWriter>,
    reader: PersistentReader,
    fields: PersistentFields,
    // Drop all index handles before releasing the root writer lock.
    _lock: File,
    #[cfg(test)]
    fault: Option<Fault>,
}

impl PersistentWriter {
    /// Explicit initialization. Failed builds stay unpublished and are retained
    /// for phase-3 cleanup. Existing roots are never silently replaced.
    pub(crate) fn create(root_path: &Path, documents: Vec<WriteDocument>) -> Result<Self> {
        let lock = root::lock_writer(root_path)?;
        if root::read_current(root_path)?.is_some() {
            return Err(PersistentError::Invalid("already initialized".into()));
        }
        validate_inputs(documents.iter())?;
        let name = root::allocate_index(root_path)?;
        let path = root::index_path(root_path, &name);
        let (schema, fields) = persistent_schema();
        let index = Index::create_in_dir(&path, schema)?;
        index.tokenizers().register(TOKENIZER, analyzer());
        let mut writer = index.writer(WRITER_HEAP_BYTES)?;
        for document in &documents {
            stage_document(&writer, &fields, document)?;
        }
        writer.commit()?;
        // Build the complete leased view before publication. No fallible work
        // follows publish_current, so confirmed initialization stays success.
        let lease = File::open(path.join("LEASE"))?;
        fs4::fs_std::FileExt::lock_shared(&lease)?;
        let reader = PersistentReader::from_target(root_path, name.clone(), &path, lease)?;
        root::publish_current(root_path, &name)?;
        Ok(Self {
            writer: Some(writer),
            reader,
            fields,
            _lock: lock,
            #[cfg(test)]
            fault: None,
        })
    }

    pub(crate) fn open(root_path: &Path) -> Result<Self> {
        let lock = root::lock_writer(root_path)?;
        let reader = PersistentReader::open(root_path)?;
        let view = reader.view();
        let fields = view.fields.clone();
        let writer = view.index.writer(WRITER_HEAP_BYTES)?;
        Ok(Self {
            writer: Some(writer),
            reader,
            fields,
            _lock: lock,
            #[cfg(test)]
            fault: None,
        })
    }

    pub(crate) fn view(&self) -> Arc<PersistentView> {
        self.reader.view()
    }

    pub(crate) fn apply_batch(&mut self, operations: Vec<BatchOperation>) -> Result<CommitOutcome> {
        if self.writer.is_none() {
            return Err(PersistentError::Unusable(
                "previous staging, commit or refresh failure".into(),
            ));
        }
        self.preflight(&operations)?;
        if operations.is_empty() {
            return Ok(CommitOutcome {
                opstamp: self.writer.as_ref().unwrap().commit_opstamp(),
                refresh_error: None,
            });
        }
        let staged = self.stage(&operations);
        if let Err(error) = staged {
            if self.writer.as_mut().unwrap().rollback().is_err() {
                self.writer.take();
                return Err(PersistentError::Unusable(format!(
                    "staging failed and rollback failed: {error}"
                )));
            }
            return Err(error);
        }
        #[cfg(test)]
        if self.fault == Some(Fault::CommitBefore) {
            self.fault = None;
            self.writer.take();
            return Err(PersistentError::Uncertain("injected before commit".into()));
        }
        let opstamp = match self.writer.as_mut().unwrap().commit() {
            Ok(opstamp) => opstamp,
            Err(error) => {
                self.writer.take();
                return Err(PersistentError::Uncertain(error.to_string()));
            }
        };
        #[cfg(test)]
        if self.fault == Some(Fault::CommitAfter) {
            self.fault = None;
            self.writer.take();
            return Err(PersistentError::Uncertain("injected after commit".into()));
        }
        let refresh = self.refresh_after_commit();
        let refresh_error = refresh.err().map(|error| {
            self.writer.take();
            error.to_string()
        });
        Ok(CommitOutcome {
            opstamp,
            refresh_error,
        })
    }

    fn refresh_after_commit(&mut self) -> Result<()> {
        #[cfg(test)]
        if self.fault == Some(Fault::Refresh) {
            self.fault = None;
            return Err(PersistentError::Invalid("injected refresh failure".into()));
        }
        self.reader.refresh()
    }

    fn preflight(&self, operations: &[BatchOperation]) -> Result<()> {
        let mut touched = HashSet::new();
        for operation in operations {
            let id = operation.document_id();
            validate_identity_term("documentId", id)?;
            if !touched.insert(id) {
                return Err(PersistentError::Invalid(format!(
                    "repeated documentId `{id}`"
                )));
            }
        }
        validate_inputs(operations.iter().filter_map(|operation| match operation {
            BatchOperation::Upsert(input) => Some(input.as_ref()),
            BatchOperation::Remove(_) => None,
        }))?;
        let view = self.reader.view();
        for operation in operations {
            let BatchOperation::Upsert(input) = operation else {
                continue;
            };
            let document = &input.document;
            if let Some(existing) = view.lookup(&document.document_id)?
                && existing.path != document.path
            {
                return Err(PersistentError::Invalid(format!(
                    "replacement `{}` changed path",
                    document.document_id
                )));
            }
            view.check_owner(
                self.fields.search.path,
                &document.path,
                &document.document_id,
            )?;
            for section in &document.sections {
                view.check_owner(
                    self.fields.search.section_id,
                    &section.section_id,
                    &document.document_id,
                )?;
            }
        }
        Ok(())
    }

    fn stage(&mut self, operations: &[BatchOperation]) -> Result<()> {
        for (position, operation) in operations.iter().enumerate() {
            let writer = self.writer.as_ref().unwrap();
            writer.delete_term(Term::from_field_text(
                self.fields.search.document_id,
                operation.document_id(),
            ));
            if let BatchOperation::Upsert(input) = operation {
                stage_document(writer, &self.fields, input)?;
            }
            #[cfg(test)]
            if self.fault == Some(Fault::StageAfter(position + 1)) {
                self.fault = None;
                return Err(PersistentError::Invalid("injected staging failure".into()));
            }
            #[cfg(not(test))]
            let _ = position;
        }
        Ok(())
    }

    /// Synchronous calls finish before close can take ownership. Discard pending
    /// Tantivy work, then join merges, never invoke commit here.
    pub(crate) fn close(mut self) -> Result<()> {
        if let Some(mut writer) = self.writer.take() {
            writer.rollback()?;
            writer.wait_merging_threads()?;
        }
        Ok(())
    }
}

fn validate_identity_term(name: &str, value: &str) -> Result<()> {
    // Tantivy silently drops overlong raw tokens. Ownership/deletion terms must
    // always survive indexing, including paths and caller-provided section IDs.
    if value.trim().is_empty() || value.len() > MAX_TOKEN_LEN {
        return Err(PersistentError::Invalid(format!(
            "{name} must be nonempty and at most {MAX_TOKEN_LEN} UTF-8 bytes"
        )));
    }
    Ok(())
}

fn validate_inputs<'a>(inputs: impl Iterator<Item = &'a WriteDocument>) -> Result<()> {
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    let mut sections = HashSet::new();
    for input in inputs {
        let document = &input.document;
        validate_document(document)?;
        validate_identity_term("documentId", &document.document_id)?;
        validate_identity_term("path", &document.path)?;
        for section in &document.sections {
            validate_identity_term("sectionId", &section.section_id)?;
        }
        if input
            .fingerprint
            .split_once(':')
            .is_none_or(|(version, value)| version.is_empty() || value.is_empty())
        {
            return Err(PersistentError::Invalid(
                "source fingerprint must be versioned (algorithm:value)".into(),
            ));
        }
        if !ids.insert(&document.document_id) || !paths.insert(&document.path) {
            return Err(PersistentError::Invalid(
                "batch repeats documentId or path".into(),
            ));
        }
        for section in &document.sections {
            if !sections.insert(&section.section_id) {
                return Err(PersistentError::Invalid(format!(
                    "batch repeats sectionId `{}`",
                    section.section_id
                )));
            }
        }
    }
    Ok(())
}

fn stage_document(
    writer: &IndexWriter,
    fields: &PersistentFields,
    input: &WriteDocument,
) -> Result<()> {
    let inventory = serde_json::to_string(&InventoryEntry::from(input))
        .map_err(|error| PersistentError::Invalid(error.to_string()))?;
    for (position, section) in input.document.sections.iter().enumerate() {
        let mut row = section_document(&fields.search, &input.document, section);
        if position == 0 {
            row.add_u64(fields.marker, 1);
            row.add_text(fields.inventory, &inventory);
        }
        writer.add_document(row)?;
    }
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    StageAfter(usize),
    CommitBefore,
    CommitAfter,
    Refresh,
}

#[cfg(test)]
mod tests;
