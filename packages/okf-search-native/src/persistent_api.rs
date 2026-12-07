//! Raw-source persistent handles. Blocking opens, preparation, writes, refreshes,
//! and cleanup run on workers. The root facade orders submissions per handle.
use std::path::Path;
use std::sync::Arc;

use napi::bindgen_prelude::{
    AsyncTask, Either4, External, ExternalRef, JsObjectValue, Object, Utf16String,
};
use napi::{Env, Error, Result, Task};
use napi_derive::napi;
use parking_lot::{Mutex, RwLock};
use sha2::{Digest, Sha256};

use crate::persistent::{
    BatchOperation, CommitOutcome, InventoryEntry, PersistentError, PersistentReader,
    PersistentView, PersistentWriter, WriteDocument,
};
use crate::preparation::PreparationError;
use crate::{LogicalIndexStats, NativeOkfSearch, SearchHit, preparation, raw_api};

pub struct WriterHandle {
    path: String,
    writer: Mutex<Option<PersistentWriter>>,
}

// A forgotten JS handle must not join Tantivy's workers on the event loop.
impl Drop for WriterHandle {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.get_mut().take() {
            std::thread::spawn(move || drop(writer));
        }
    }
}

struct InstalledView {
    view: Arc<PersistentView>,
    bytes: f64,
}

pub struct ReaderHandle {
    path: String,
    reader: Mutex<Option<PersistentReader>>,
    installed: RwLock<Option<Arc<InstalledView>>>,
}

impl Drop for ReaderHandle {
    fn drop(&mut self) {
        let reader = self.reader.get_mut().take();
        let view = self.installed.get_mut().take();
        if reader.is_some() || view.is_some() {
            std::thread::spawn(move || drop((reader, view)));
        }
    }
}

impl ReaderHandle {
    fn view(&self, env: &Env) -> Result<Arc<InstalledView>> {
        self.installed
            .read()
            .clone()
            .ok_or_else(|| raw_api::preparation_error(env, closed(&self.path)))
    }
}

fn closed(path: &str) -> PreparationError {
    raw_api::invalid("ERR_OKF_HANDLE_CLOSED", path, None)
}

fn project_error(error: PersistentError, path: &str, writing: bool) -> PreparationError {
    let code = match &error {
        PersistentError::WriterBusy => "ERR_OKF_CACHE_BUSY",
        PersistentError::NotInitialized => "ERR_OKF_READ",
        PersistentError::Invalid(_) => "ERR_OKF_CACHE_INVALID",
        PersistentError::Unusable(_) => "ERR_OKF_WRITER_UNUSABLE",
        PersistentError::Uncertain(_) => "ERR_OKF_COMMIT_UNCERTAIN",
        PersistentError::Io(_) | PersistentError::Tantivy(_) if writing => "ERR_OKF_WRITE",
        PersistentError::Io(_) | PersistentError::Tantivy(_) => "ERR_OKF_READ",
    };
    PreparationError::caused(code, path, error)
}

fn installed(
    reader: &PersistentReader,
    path: &str,
) -> std::result::Result<Arc<InstalledView>, PreparationError> {
    let view = reader.view();
    let bytes = view
        .storage_bytes()
        .map_err(|e| project_error(e, path, false))?;
    if u128::from(bytes) > crate::MAX_SAFE_INTEGER {
        return Err(raw_api::invalid("ERR_OKF_CACHE_INVALID", path, None));
    }
    Ok(Arc::new(InstalledView {
        view,
        bytes: bytes as f64,
    }))
}

enum RawOperation {
    Upsert(Utf16String, Utf16String),
    Remove(Utf16String),
}

fn prepare_operations(
    operations: Vec<RawOperation>,
) -> std::result::Result<Vec<BatchOperation>, PreparationError> {
    operations
        .into_iter()
        .map(|operation| match operation {
            RawOperation::Upsert(path, markdown) => {
                let identity = raw_api::identity(path)?;
                let markdown = raw_api::decode(&markdown, "ERR_OKF_PARSE", &identity.path, None)?;
                // Version 1: SHA-256 of the exact accepted UTF-8 source, not the
                // normalized path, parsed YAML, projected fields, or sections.
                let fingerprint = format!("sha256:{:x}", Sha256::digest(markdown.as_bytes()));
                let entry = preparation::prepare_normalized(identity, &markdown)?;
                let document = entry
                    .into_document()
                    .map_err(|e| PreparationError::caused("ERR_OKF_FIELD", "<input>", e))?;
                Ok(BatchOperation::Upsert(Box::new(WriteDocument {
                    document,
                    fingerprint,
                })))
            }
            RawOperation::Remove(id) => Ok(BatchOperation::Remove(raw_api::decode(
                &id,
                "ERR_OKF_FIELD",
                "<input>",
                Some("documentId"),
            )?)),
        })
        .collect()
}

enum Action {
    OpenWriter { path: String, create: bool },
    OpenReader(String),
    Apply(Arc<WriterHandle>, Vec<RawOperation>),
    CloseWriter(Arc<WriterHandle>),
    Refresh(Arc<ReaderHandle>),
    CloseReader(Arc<ReaderHandle>),
}

pub enum TaskOutput {
    Writer(Arc<WriterHandle>),
    Reader(Arc<ReaderHandle>),
    Commit {
        opstamp: String,
        refresh_error: Option<String>,
    },
    Done,
}

pub struct PersistentTask {
    action: Option<Action>,
}

impl PersistentTask {
    fn new(action: Action) -> AsyncTask<Self> {
        AsyncTask::new(Self {
            action: Some(action),
        })
    }
}

impl Task for PersistentTask {
    type Output = std::result::Result<TaskOutput, PreparationError>;
    type JsValue = Either4<
        ExternalRef<Arc<WriterHandle>>,
        ExternalRef<Arc<ReaderHandle>>,
        Object<'static>,
        (),
    >;

    fn compute(&mut self) -> Result<Self::Output> {
        Ok(
            (|| match self.action.take().expect("persistent task runs once") {
                Action::OpenWriter { path, create } => {
                    let writer = if create {
                        PersistentWriter::create(Path::new(&path), vec![])
                    } else {
                        PersistentWriter::open(Path::new(&path))
                    }
                    .map_err(|e| project_error(e, &path, true))?;
                    Ok(TaskOutput::Writer(Arc::new(WriterHandle {
                        path,
                        writer: Mutex::new(Some(writer)),
                    })))
                }
                Action::OpenReader(path) => {
                    let reader = PersistentReader::open(Path::new(&path))
                        .map_err(|e| project_error(e, &path, false))?;
                    let view = installed(&reader, &path)?;
                    Ok(TaskOutput::Reader(Arc::new(ReaderHandle {
                        path,
                        reader: Mutex::new(Some(reader)),
                        installed: RwLock::new(Some(view)),
                    })))
                }
                Action::Apply(handle, operations) => {
                    let operations = prepare_operations(operations)?;
                    let mut writer = handle.writer.lock();
                    let writer = writer.as_mut().ok_or_else(|| closed(&handle.path))?;
                    writer
                        .apply_batch(operations)
                        .map(
                            |CommitOutcome {
                                 opstamp,
                                 refresh_error,
                             }| TaskOutput::Commit {
                                opstamp: opstamp.to_string(),
                                refresh_error,
                            },
                        )
                        .map_err(|e| project_error(e, &handle.path, true))
                }
                Action::CloseWriter(handle) => {
                    if let Some(writer) = handle.writer.lock().take() {
                        writer
                            .close()
                            .map_err(|e| project_error(e, &handle.path, true))?;
                    }
                    Ok(TaskOutput::Done)
                }
                Action::Refresh(handle) => {
                    let mut guard = handle.reader.lock();
                    let reader = guard.as_mut().ok_or_else(|| closed(&handle.path))?;
                    reader
                        .refresh()
                        .map_err(|e| project_error(e, &handle.path, false))?;
                    let view = installed(reader, &handle.path)?;
                    // Only this short Arc swap shares a lock with synchronous reads.
                    // Fallible work and old-view destruction happen off the JS thread.
                    let old = handle.installed.write().replace(view);
                    drop(old);
                    Ok(TaskOutput::Done)
                }
                Action::CloseReader(handle) => {
                    let reader = handle.reader.lock().take();
                    let view = handle.installed.write().take();
                    drop((reader, view));
                    Ok(TaskOutput::Done)
                }
            })(),
        )
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        match output.map_err(|e| raw_api::preparation_error(&env, e))? {
            TaskOutput::Writer(handle) => Ok(Either4::A(ExternalRef::new(&env, handle)?)),
            TaskOutput::Reader(handle) => Ok(Either4::B(ExternalRef::new(&env, handle)?)),
            TaskOutput::Commit {
                opstamp,
                refresh_error,
            } => {
                let mut value = Object::new(&env)?;
                value.set("opstamp", opstamp)?;
                if let Some(warning) = refresh_error {
                    value.set("refreshError", warning)?;
                }
                Ok(Either4::C(value))
            }
            TaskOutput::Done => Ok(Either4::D(())),
        }
    }
}

fn inventory(env: &Env, entry: InventoryEntry) -> Result<Object<'static>> {
    let mut value = Object::new(env)?;
    value.set("documentId", entry.document_id)?;
    value.set("path", entry.path)?;
    value.set("fingerprint", entry.fingerprint)?;
    Ok(value)
}

#[napi]
impl NativeOkfSearch {
    #[napi(
        js_name = "openPersistentWriterRaw",
        ts_return_type = "Promise<unknown>"
    )]
    pub fn open_persistent_writer_raw(
        env: Env,
        path: Utf16String,
        create: bool,
    ) -> Result<AsyncTask<PersistentTask>> {
        let path = crate::persistence::path(&path, "indexPath")
            .map_err(|e| raw_api::preparation_error(&env, e))?;
        Ok(PersistentTask::new(Action::OpenWriter { path, create }))
    }

    #[napi(
        js_name = "openPersistentReaderRaw",
        ts_return_type = "Promise<unknown>"
    )]
    pub fn open_persistent_reader_raw(
        env: Env,
        path: Utf16String,
    ) -> Result<AsyncTask<PersistentTask>> {
        let path = crate::persistence::path(&path, "indexPath")
            .map_err(|e| raw_api::preparation_error(&env, e))?;
        Ok(PersistentTask::new(Action::OpenReader(path)))
    }

    #[napi(
        js_name = "applyPersistentBatchRaw",
        ts_return_type = "Promise<unknown>"
    )]
    pub fn apply_persistent_batch_raw(
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<WriterHandle>>,
        operations: Vec<Object<'_>>,
    ) -> Result<AsyncTask<PersistentTask>> {
        let operations = operations
            .into_iter()
            .map(|operation| {
                let kind: String = operation.get_named_property("type")?;
                match kind.as_str() {
                    "upsert" => {
                        let (path, markdown) =
                            raw_api::snapshot(operation.get_named_property("input")?)?;
                        Ok(RawOperation::Upsert(path, markdown))
                    }
                    "remove" => Ok(RawOperation::Remove(
                        operation.get_named_property("documentId")?,
                    )),
                    _ => Err(Error::new(
                        napi::Status::InvalidArg,
                        "Invalid persistent operation type",
                    )),
                }
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(PersistentTask::new(Action::Apply(
            Arc::clone(handle),
            operations,
        )))
    }

    #[napi(js_name = "closePersistentWriterRaw", ts_return_type = "Promise<void>")]
    pub fn close_persistent_writer_raw(
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<WriterHandle>>,
    ) -> AsyncTask<PersistentTask> {
        PersistentTask::new(Action::CloseWriter(Arc::clone(handle)))
    }

    #[napi(
        js_name = "refreshPersistentReaderRaw",
        ts_return_type = "Promise<void>"
    )]
    pub fn refresh_persistent_reader_raw(
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<ReaderHandle>>,
    ) -> AsyncTask<PersistentTask> {
        PersistentTask::new(Action::Refresh(Arc::clone(handle)))
    }

    #[napi(js_name = "closePersistentReaderRaw", ts_return_type = "Promise<void>")]
    pub fn close_persistent_reader_raw(
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<ReaderHandle>>,
    ) -> AsyncTask<PersistentTask> {
        PersistentTask::new(Action::CloseReader(Arc::clone(handle)))
    }

    #[napi(js_name = "searchPersistentRaw")]
    pub fn search_persistent_raw(
        env: Env,
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<ReaderHandle>>,
        text: String,
        #[napi(ts_arg_type = "SearchOptions | undefined | null")] options: Option<Object<'_>>,
    ) -> Result<Vec<SearchHit>> {
        let view = handle.view(&env)?;
        view.view
            .search(&text, crate::parse_search_options(options)?)
    }

    #[napi(js_name = "lookupPersistentRaw", ts_return_type = "unknown")]
    pub fn lookup_persistent_raw(
        env: Env,
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<ReaderHandle>>,
        document_id: Utf16String,
    ) -> Result<Option<Object<'static>>> {
        let view = handle.view(&env)?;
        let id = raw_api::decode(
            &document_id,
            "ERR_OKF_FIELD",
            &handle.path,
            Some("documentId"),
        )
        .map_err(|e| raw_api::preparation_error(&env, e))?;
        view.view
            .lookup(&id)
            .map_err(|e| raw_api::preparation_error(&env, project_error(e, &handle.path, false)))?
            .map(|entry| inventory(&env, entry))
            .transpose()
    }

    #[napi(js_name = "inventoryPersistentRaw", ts_return_type = "unknown")]
    pub fn inventory_persistent_raw(
        env: Env,
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<ReaderHandle>>,
        limit: f64,
        cursor: Option<Utf16String>,
    ) -> Result<Object<'static>> {
        let view = handle.view(&env)?;
        if !limit.is_finite() || limit.fract() != 0.0 || !(1.0..=1000.0).contains(&limit) {
            return Err(Error::new(
                napi::Status::InvalidArg,
                "Inventory limit must be an integer from 1 to 1000",
            ));
        }
        let cursor = cursor
            .as_ref()
            .map(|cursor| raw_api::decode(cursor, "ERR_OKF_FIELD", &handle.path, Some("cursor")))
            .transpose()
            .map_err(|e| raw_api::preparation_error(&env, e))?;
        let (entries, cursor) = view
            .view
            .inventory_page(limit as usize, cursor.as_deref())
            .map_err(|e| raw_api::preparation_error(&env, project_error(e, &handle.path, false)))?;
        let entries = entries
            .into_iter()
            .map(|entry| inventory(&env, entry))
            .collect::<Result<Vec<_>>>()?;
        let mut value = Object::new(&env)?;
        value.set("entries", entries)?;
        if let Some(cursor) = cursor {
            value.set("nextCursor", cursor)?;
        }
        Ok(value)
    }

    #[napi(js_name = "statsPersistentRaw", ts_return_type = "unknown")]
    pub fn stats_persistent_raw(
        env: Env,
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<ReaderHandle>>,
    ) -> Result<Object<'static>> {
        let view = handle.view(&env)?;
        let logical: LogicalIndexStats = view
            .view
            .logical_stats()
            .map_err(|e| raw_api::preparation_error(&env, project_error(e, &handle.path, false)))?;
        let mut storage = Object::new(&env)?;
        storage.set("kind", "persistent-index-files")?;
        storage.set("sizeInBytes", view.bytes)?;
        let mut stats = Object::new(&env)?;
        stats.set("logical", logical)?;
        stats.set("storage", storage)?;
        Ok(stats)
    }
}
