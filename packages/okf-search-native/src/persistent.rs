//! Opt-in local-filesystem persistent index core.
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
//! Stage failure invalidates the writer without replacing its updater. Any
//! commit error invalidates it and reports uncertainty: reopen and reconcile the
//! touched documents/fingerprints before retrying. A successful commit remains
//! success even if refreshing the writer's view fails (the writer then requires
//! reopen). Close never commits. Rebuild publishes a fresh complete target, and
//! explicit reclamation retries abandoned/retired targets under the writer lock.
#![allow(dead_code)]

use super::persistent_root as root;
use super::*;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tantivy::directory::{Directory, MmapDirectory};

mod view;
pub(crate) use view::{InventoryEntry, PersistentReader, PersistentView};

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
    Tantivy(tantivy::TantivyError),
    #[error("unpublished persistent index build failed: {0}")]
    BuildFailed(String),
    #[error("writer must be reopened: {0}")]
    Unusable(String),
    #[error(
        "publication outcome uncertain, reopen and inspect CURRENT and inventory before retrying: {0}"
    )]
    Uncertain(String),
    #[error(
        "persistent index requires rebuild from source documents (use recover/rebuildPersistentIndex): {0}"
    )]
    RebuildRequired(String),
}

type Result<T> = std::result::Result<T, PersistentError>;

impl PersistentError {
    pub(super) fn for_candidate(self) -> Self {
        match self {
            Self::RebuildRequired(cause) => Self::BuildFailed(cause),
            error => error,
        }
    }
}

impl From<tantivy::TantivyError> for PersistentError {
    fn from(error: tantivy::TantivyError) -> Self {
        use tantivy::TantivyError::*;
        use tantivy::directory::error::{OpenDirectoryError, OpenReadError};
        let corrupt = match &error {
            DataCorruption(_) | IncompatibleIndex(_) | SchemaError(_) | DeserializeError(_) => true,
            OpenReadError(
                OpenReadError::FileDoesNotExist(_) | OpenReadError::IncompatibleIndex(_),
            ) => true,
            OpenReadError(OpenReadError::IoError { io_error, .. }) | IoError(io_error) => {
                matches!(
                    io_error.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::InvalidData
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::IsADirectory
                        | std::io::ErrorKind::NotADirectory
                )
            }
            OpenDirectoryError(
                OpenDirectoryError::DoesNotExist(_) | OpenDirectoryError::NotADirectory(_),
            ) => true,
            _ => false,
        };
        if corrupt {
            Self::RebuildRequired(error.to_string())
        } else {
            Self::Tantivy(error)
        }
    }
}

impl From<EngineError> for PersistentError {
    fn from(error: EngineError) -> Self {
        match error {
            EngineError::Tantivy(error) => error.into(),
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
    let directory = MmapDirectory::open(path).map_err(tantivy::TantivyError::from)?;
    let index = Index::open(directory)?;
    let (schema, fields) = persistent_schema();
    if index.schema() != schema {
        return Err(PersistentError::RebuildRequired(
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

#[derive(Debug)]
pub(crate) struct RebuildOutcome {
    pub(crate) opstamp: u64,
    pub(crate) retirement_error: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct ReclaimOutcome {
    pub(crate) removed: u32,
    pub(crate) retained: u32,
}

pub(crate) struct PersistentWriter {
    writer: Option<IndexWriter>,
    root: PathBuf,
    lock: Option<Arc<root::WriterGuard>>,
    target_release: Arc<root::WriterRelease>,
    reader: PersistentReader,
    fields: PersistentFields,
    release: Arc<root::WriterRelease>,
    #[cfg(test)]
    gate: Arc<std::sync::Mutex<Option<tests::PublicationGate>>>,
    #[cfg(test)]
    fail_write: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    fault: Option<Fault>,
}

impl PersistentWriter {
    /// Explicit initialization. Failed builds stay unpublished until explicit
    /// reclamation. Existing roots are never silently replaced.
    pub(crate) fn create(root_path: &Path, documents: Vec<WriteDocument>) -> Result<Self> {
        let root_path = &std::path::absolute(root_path)?;
        std::fs::create_dir_all(root_path)?;
        let root_path = &std::fs::canonicalize(root_path)?;
        let lock = Arc::new(root::lock_writer(root_path)?);
        if root::read_current(root_path)?.is_some() {
            return Err(PersistentError::Invalid("already initialized".into()));
        }
        let (candidate, _) = Self::build_target(root_path, documents, lock)?;
        root::publish_current(root_path, &candidate.reader.view().directory)?;
        Ok(candidate)
    }

    /// Repair requires a published entry, but never parses its broken contents
    /// or opens the old target. Missing indexes must use create.
    pub(crate) fn recover(root_path: &Path, documents: Vec<WriteDocument>) -> Result<Self> {
        let root_path = &std::path::absolute(root_path)?;
        match std::fs::symlink_metadata(root_path.join("CURRENT")) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(PersistentError::NotInitialized);
            }
            Err(error) => return Err(error.into()),
        }
        let root_path = &std::fs::canonicalize(root_path)?;
        let lock = Arc::new(root::lock_writer(root_path)?);
        // Recheck after acquiring exclusivity. No read of malformed metadata.
        std::fs::symlink_metadata(root_path.join("CURRENT"))?;
        root::check_current_obstruction(root_path)?;
        let (candidate, _) = Self::build_target(root_path, documents, lock)?;
        root::publish_current(root_path, &candidate.reader.view().directory)?;
        Ok(candidate)
    }

    fn build_target(
        root_path: &Path,
        documents: Vec<WriteDocument>,
        lock: Arc<root::WriterGuard>,
    ) -> Result<(Self, u64)> {
        validate_inputs(documents.iter())?;
        (|| {
            let release = Arc::clone(&lock.release);
            let name = root::allocate_index(root_path)?;
            let path = root::index_path(root_path, &name);
            let (schema, fields) = persistent_schema();
            let directory = WriterDirectory::new(&path, Arc::clone(&lock))?;
            let target_release = Arc::clone(&directory.guard.release);
            #[cfg(test)]
            let gate = Arc::clone(&directory.gate);
            #[cfg(test)]
            let fail_write = Arc::clone(&directory.fail_write);
            let index = Index::create(directory, schema, Default::default())?;
            index.tokenizers().register(TOKENIZER, analyzer());
            let mut writer = index.writer(WRITER_HEAP_BYTES)?;
            for document in &documents {
                stage_document(&writer, &fields, document)?;
            }
            let opstamp = writer.commit()?;
            #[cfg(test)]
            root::test_pause(root_path, "build");
            // Validate a complete leased view before publication without scanning
            // the active corpus or creating a heap forward table.
            let lease = root::open_regular(&path.join("LEASE"))?;
            fs4::fs_std::FileExt::lock_shared(&lease)?;
            let reader = PersistentReader::from_target(root_path, name.clone(), &path, lease)?;
            Ok((
                Self {
                    writer: Some(writer),
                    root: root_path.to_owned(),
                    lock: Some(lock),
                    target_release,
                    reader,
                    fields,
                    release,
                    #[cfg(test)]
                    fail_write,
                    #[cfg(test)]
                    gate,
                    #[cfg(test)]
                    fault: None,
                },
                opstamp,
            ))
        })()
        .map_err(PersistentError::for_candidate)
    }

    pub(crate) fn open(root_path: &Path) -> Result<Self> {
        let root_path = &std::path::absolute(root_path)?;
        std::fs::create_dir_all(root_path)?;
        let root_path = &std::fs::canonicalize(root_path)?;
        let lock = Arc::new(root::lock_writer(root_path)?);
        let release = Arc::clone(&lock.release);
        let reader = PersistentReader::open(root_path)?;
        let view = reader.view();
        let fields = view.fields.clone();
        let path = root::index_path(root_path, &view.directory);
        let directory = WriterDirectory::new(&path, Arc::clone(&lock))?;
        let target_release = Arc::clone(&directory.guard.release);
        #[cfg(test)]
        let gate = Arc::clone(&directory.gate);
        #[cfg(test)]
        let fail_write = Arc::clone(&directory.fail_write);
        // Reader views use independent directories and never retain writer ownership.
        let index = Index::open(directory)?;
        index.tokenizers().register(TOKENIZER, analyzer());
        let writer = index.writer(WRITER_HEAP_BYTES)?;
        Ok(Self {
            writer: Some(writer),
            root: root_path.to_owned(),
            lock: Some(lock),
            target_release,
            reader,
            fields,
            release,
            #[cfg(test)]
            fail_write,
            #[cfg(test)]
            gate,
            #[cfg(test)]
            fault: None,
        })
    }

    pub(crate) fn rebuild(&mut self, documents: Vec<WriteDocument>) -> Result<RebuildOutcome> {
        if self.writer.is_none() {
            return Err(PersistentError::Unusable("reopen before rebuilding".into()));
        }
        let (candidate, opstamp) = Self::build_target(
            &self.root,
            documents,
            Arc::clone(self.lock.as_ref().unwrap()),
        )?;
        // Local rename failure means no switch; preserve the old writer. On
        // success install the validated writer before any fallible drain.
        root::publish_current(&self.root, &candidate.reader.view().directory)?;
        let mut retired = std::mem::replace(self, candidate);
        let retirement_error = retired.drain().err().map(|error| error.to_string());
        Ok(RebuildOutcome {
            opstamp,
            retirement_error,
        })
    }

    pub(crate) fn reclaim_retired(&mut self) -> Result<ReclaimOutcome> {
        let lock = self.lock.as_ref().ok_or_else(|| {
            PersistentError::Unusable("reopen before reclaiming retired indexes".into())
        })?;
        root::reclaim_retired(&self.root, lock)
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
            let _ = self.drain();
            return Err(PersistentError::Unusable(format!(
                "staging failed: {error}"
            )));
        }
        #[cfg(test)]
        if self.fault == Some(Fault::CommitBefore) {
            self.fault = None;
            let _ = self.drain();
            return Err(PersistentError::Uncertain("injected before commit".into()));
        }
        let opstamp = match self.writer.as_mut().unwrap().commit() {
            Ok(opstamp) => opstamp,
            Err(error) => {
                let _ = self.drain();
                return Err(PersistentError::Uncertain(error.to_string()));
            }
        };
        #[cfg(test)]
        if self.fault == Some(Fault::CommitAfter) {
            self.fault = None;
            let _ = self.drain();
            return Err(PersistentError::Uncertain("injected after commit".into()));
        }
        let refresh = self.refresh_after_commit();
        let refresh_error = refresh.err().map(|error| {
            let _ = self.drain();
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

    // Drain the original updater, never rollback into a replacement. If joining
    // fails early, its Directory clones still pin the root lock and target lease.
    fn drain(&mut self) -> Result<()> {
        let result = if let Some(writer) = self.writer.take() {
            let result = writer.wait_merging_threads().map_err(PersistentError::from);
            if result.is_ok() {
                // Wait for this target, not the shared root guard. A replacement
                // may own that guard. Failed joins leave directory clones pinning
                // both the old lease and root lock until they exit.
                self.target_release.wait();
            }
            result
        } else {
            Ok(())
        };
        self.lock.take();
        result
    }

    /// Finishes pending work without publishing staged additions or deletions.
    pub(crate) fn close(mut self) -> Result<()> {
        self.drain()
    }
}

impl Drop for PersistentWriter {
    fn drop(&mut self) {
        let _ = self.drain();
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

/// Every writer-side Index/SegmentUpdater clone owns this directory. Ownership
/// therefore survives even an early indexing-worker join error. Reader directories
/// are opened separately, so pinned views retain only their shared target lease.
#[derive(Clone, Debug)]
struct WriterDirectory {
    inner: MmapDirectory,
    guard: Arc<WriterTargetGuard>,
    #[cfg(test)]
    gate: Arc<std::sync::Mutex<Option<tests::PublicationGate>>>,
    #[cfg(test)]
    fail_write: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Debug)]
struct WriterTargetGuard {
    lease: Option<File>,
    lock: Option<Arc<root::WriterGuard>>,
    release: Arc<root::WriterRelease>,
}

impl Drop for WriterTargetGuard {
    fn drop(&mut self) {
        self.lease.take();
        self.lock.take();
        self.release.signal();
    }
}

impl WriterDirectory {
    fn new(path: &Path, lock: Arc<root::WriterGuard>) -> Result<Self> {
        let lease = root::open_regular(&path.join("LEASE"))?;
        fs4::fs_std::FileExt::lock_shared(&lease)?;
        Ok(Self {
            inner: MmapDirectory::open(path).map_err(tantivy::TantivyError::from)?,
            guard: Arc::new(WriterTargetGuard {
                lease: Some(lease),
                lock: Some(lock),
                release: Arc::default(),
            }),
            #[cfg(test)]
            gate: Arc::default(),
            #[cfg(test)]
            fail_write: Arc::default(),
        })
    }
}

impl Directory for WriterDirectory {
    fn get_file_handle(
        &self,
        path: &Path,
    ) -> std::result::Result<
        Arc<dyn tantivy::directory::FileHandle>,
        tantivy::directory::error::OpenReadError,
    > {
        self.inner.get_file_handle(path)
    }

    fn delete(
        &self,
        path: &Path,
    ) -> std::result::Result<(), tantivy::directory::error::DeleteError> {
        self.inner.delete(path)
    }

    fn exists(
        &self,
        path: &Path,
    ) -> std::result::Result<bool, tantivy::directory::error::OpenReadError> {
        self.inner.exists(path)
    }

    fn open_write(
        &self,
        path: &Path,
    ) -> std::result::Result<tantivy::directory::WritePtr, tantivy::directory::error::OpenWriteError>
    {
        #[cfg(test)]
        if self
            .fail_write
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(tantivy::directory::error::OpenWriteError::wrap_io_error(
                std::io::Error::other("injected indexing-worker write failure"),
                path.to_owned(),
            ));
        }
        self.inner.open_write(path)
    }

    fn atomic_read(
        &self,
        path: &Path,
    ) -> std::result::Result<Vec<u8>, tantivy::directory::error::OpenReadError> {
        self.inner.atomic_read(path)
    }

    fn atomic_write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        #[cfg(test)]
        let gate = if path == Path::new("meta.json") {
            self.gate.lock().unwrap().take()
        } else {
            None
        };
        #[cfg(test)]
        if let Some(gate) = &gate {
            gate.pause(false);
        }
        self.inner.atomic_write(path, data)?;
        #[cfg(test)]
        if let Some(gate) = &gate {
            gate.pause(true);
        }
        Ok(())
    }

    fn sync_directory(&self) -> std::io::Result<()> {
        self.inner.sync_directory()
    }

    fn acquire_lock(
        &self,
        lock: &tantivy::directory::Lock,
    ) -> std::result::Result<tantivy::directory::DirectoryLock, tantivy::directory::error::LockError>
    {
        self.inner.acquire_lock(lock)
    }

    fn watch(
        &self,
        callback: tantivy::directory::WatchCallback,
    ) -> tantivy::Result<tantivy::directory::WatchHandle> {
        self.inner.watch(callback)
    }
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
