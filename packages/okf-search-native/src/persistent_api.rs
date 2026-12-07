//! Raw-source persistent handles. Blocking opens, preparation, writes, refreshes,
//! and cleanup run on workers. The root facade orders submissions per handle.
use std::path::PathBuf;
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
use crate::{LogicalIndexStats, SearchHit, preparation, raw_api};

#[napi]
pub struct PersistentBridge;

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
    root: Mutex<Option<PathBuf>>,
    installed: RwLock<Option<Arc<InstalledView>>>,
}

impl Drop for ReaderHandle {
    fn drop(&mut self) {
        let view = self.installed.get_mut().take();
        if view.is_some() {
            std::thread::spawn(move || drop(view));
        }
    }
}

impl ReaderHandle {
    fn install(&self, reader: PersistentReader) -> std::result::Result<(), PreparationError> {
        let view = installed(reader, &self.path)?;
        // Fallible sampling finishes before the only installed view is replaced.
        // Both rejected candidates and replaced views drop on this worker.
        let old = self.installed.write().replace(view);
        drop(old);
        Ok(())
    }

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
        PersistentError::BuildFailed(_) => "ERR_OKF_WRITE",
        PersistentError::RebuildRequired(_) => "ERR_OKF_REBUILD_REQUIRED",
        PersistentError::Unusable(_) => "ERR_OKF_WRITER_UNUSABLE",
        PersistentError::Uncertain(_) => "ERR_OKF_COMMIT_UNCERTAIN",
        PersistentError::Io(_) | PersistentError::Tantivy(_) if writing => "ERR_OKF_WRITE",
        PersistentError::Io(_) | PersistentError::Tantivy(_) => "ERR_OKF_READ",
    };
    PreparationError::caused(code, path, error)
}

fn installed(
    reader: PersistentReader,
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
            RawOperation::Upsert(path, markdown) => prepare_document(path, markdown)
                .map(|document| BatchOperation::Upsert(Box::new(document))),
            RawOperation::Remove(id) => Ok(BatchOperation::Remove(raw_api::decode(
                &id,
                "ERR_OKF_FIELD",
                "<input>",
                Some("documentId"),
            )?)),
        })
        .collect()
}

fn prepare_document(
    path: Utf16String,
    markdown: Utf16String,
) -> std::result::Result<WriteDocument, PreparationError> {
    let identity = raw_api::identity(path)?;
    let markdown = raw_api::decode(&markdown, "ERR_OKF_PARSE", &identity.path, None)?;
    // Version 1: SHA-256 of the exact accepted UTF-8 source, not the
    // normalized path, parsed YAML, projected fields, or sections.
    let fingerprint = format!("sha256:{:x}", Sha256::digest(markdown.as_bytes()));
    let entry = preparation::prepare_normalized(identity, &markdown)?;
    let document = entry
        .into_document()
        .map_err(|e| PreparationError::caused("ERR_OKF_FIELD", "<input>", e))?;
    Ok(WriteDocument {
        document,
        fingerprint,
    })
}

fn prepare_documents(
    inputs: Vec<(Utf16String, Utf16String)>,
) -> std::result::Result<Vec<WriteDocument>, PreparationError> {
    inputs
        .into_iter()
        .map(|(path, markdown)| prepare_document(path, markdown))
        .collect()
}

fn snapshot_documents(inputs: Vec<Object<'_>>) -> Result<Vec<(Utf16String, Utf16String)>> {
    inputs.into_iter().map(raw_api::snapshot).collect()
}

enum Action {
    OpenWriter {
        path: String,
        root: PathBuf,
        create: bool,
    },
    OpenReader {
        path: String,
        root: PathBuf,
    },
    Recover {
        path: String,
        root: PathBuf,
        inputs: Vec<(Utf16String, Utf16String)>,
    },
    Rebuild(Arc<WriterHandle>, Vec<(Utf16String, Utf16String)>),
    Reclaim(Arc<WriterHandle>),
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
    Rebuild {
        opstamp: String,
        retirement_error: Option<String>,
    },
    Reclaim {
        removed: u32,
        retained: u32,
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
                Action::OpenWriter { path, root, create } => {
                    let writer = if create {
                        PersistentWriter::create(&root, vec![])
                    } else {
                        PersistentWriter::open(&root)
                    }
                    .map_err(|e| project_error(e, &path, true))?;
                    Ok(TaskOutput::Writer(Arc::new(WriterHandle {
                        path,
                        writer: Mutex::new(Some(writer)),
                    })))
                }
                Action::Recover { path, root, inputs } => {
                    let documents = prepare_documents(inputs)?;
                    let writer = PersistentWriter::recover(&root, documents)
                        .map_err(|e| project_error(e, &path, true))?;
                    Ok(TaskOutput::Writer(Arc::new(WriterHandle {
                        path,
                        writer: Mutex::new(Some(writer)),
                    })))
                }
                Action::Rebuild(handle, inputs) => {
                    let documents = prepare_documents(inputs)?;
                    let mut writer = handle.writer.lock();
                    let writer = writer.as_mut().ok_or_else(|| closed(&handle.path))?;
                    let outcome = writer
                        .rebuild(documents)
                        .map_err(|e| project_error(e, &handle.path, true))?;
                    Ok(TaskOutput::Rebuild {
                        opstamp: outcome.opstamp.to_string(),
                        retirement_error: outcome.retirement_error,
                    })
                }
                Action::Reclaim(handle) => {
                    let mut writer = handle.writer.lock();
                    let writer = writer.as_mut().ok_or_else(|| closed(&handle.path))?;
                    let outcome = writer
                        .reclaim_retired()
                        .map_err(|e| project_error(e, &handle.path, true))?;
                    Ok(TaskOutput::Reclaim {
                        removed: outcome.removed,
                        retained: outcome.retained,
                    })
                }
                Action::OpenReader { path, root } => {
                    let reader = PersistentReader::open(&root)
                        .map_err(|e| project_error(e, &path, false))?;
                    let view = installed(reader, &path)?;
                    Ok(TaskOutput::Reader(Arc::new(ReaderHandle {
                        path,
                        root: Mutex::new(Some(root)),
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
                    let guard = handle.root.lock();
                    let root = guard.as_ref().ok_or_else(|| closed(&handle.path))?;
                    let candidate = PersistentReader::open(root)
                        .map_err(|e| project_error(e, &handle.path, false))?;
                    handle.install(candidate)?;
                    Ok(TaskOutput::Done)
                }
                Action::CloseReader(handle) => {
                    let mut root = handle.root.lock();
                    root.take();
                    let view = handle.installed.write().take();
                    drop(view);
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
            TaskOutput::Rebuild {
                opstamp,
                retirement_error,
            } => {
                let mut value = Object::new(&env)?;
                value.set("opstamp", opstamp)?;
                if let Some(warning) = retirement_error {
                    value.set("retirementError", warning)?;
                }
                Ok(Either4::C(value))
            }
            TaskOutput::Reclaim { removed, retained } => {
                let mut value = Object::new(&env)?;
                value.set("removed", removed)?;
                value.set("retained", retained)?;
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
impl PersistentBridge {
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
        let root = std::path::absolute(&path)
            .map_err(|e| raw_api::preparation_error(&env, project_error(e.into(), &path, true)))?;
        Ok(PersistentTask::new(Action::OpenWriter {
            path,
            root,
            create,
        }))
    }

    #[napi(
        js_name = "recoverPersistentWriterRaw",
        ts_return_type = "Promise<unknown>"
    )]
    pub fn recover_persistent_writer_raw(
        env: Env,
        path: Utf16String,
        inputs: Vec<Object<'_>>,
    ) -> Result<AsyncTask<PersistentTask>> {
        let path = crate::persistence::path(&path, "indexPath")
            .map_err(|e| raw_api::preparation_error(&env, e))?;
        let root = std::path::absolute(&path)
            .map_err(|e| raw_api::preparation_error(&env, project_error(e.into(), &path, true)))?;
        let inputs = snapshot_documents(inputs)?;
        Ok(PersistentTask::new(Action::Recover { path, root, inputs }))
    }

    #[napi(
        js_name = "rebuildPersistentWriterRaw",
        ts_return_type = "Promise<unknown>"
    )]
    pub fn rebuild_persistent_writer_raw(
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<WriterHandle>>,
        inputs: Vec<Object<'_>>,
    ) -> Result<AsyncTask<PersistentTask>> {
        let inputs = snapshot_documents(inputs)?;
        Ok(PersistentTask::new(Action::Rebuild(
            Arc::clone(handle),
            inputs,
        )))
    }

    #[napi(
        js_name = "reclaimPersistentRetiredRaw",
        ts_return_type = "Promise<unknown>"
    )]
    pub fn reclaim_persistent_retired_raw(
        #[napi(ts_arg_type = "unknown")] handle: &External<Arc<WriterHandle>>,
    ) -> AsyncTask<PersistentTask> {
        PersistentTask::new(Action::Reclaim(Arc::clone(handle)))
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
        let root = std::path::absolute(&path)
            .map_err(|e| raw_api::preparation_error(&env, project_error(e.into(), &path, false)))?;
        Ok(PersistentTask::new(Action::OpenReader { path, root }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn document(id: &str) -> WriteDocument {
        let identity = preparation::normalize_identity(&format!("{id}.md")).unwrap();
        let entry =
            preparation::prepare_normalized(identity, &format!("---\ntype: note\n---\n{id}"))
                .unwrap();
        WriteDocument {
            document: entry.into_document().unwrap(),
            fingerprint: format!("fixture:{id}"),
        }
    }

    #[test]
    fn candidate_build_failure_is_a_write_error_not_live_corruption() {
        let error = project_error(
            PersistentError::BuildFailed("candidate corrupted".into()),
            "index",
            true,
        );
        assert_eq!(error.code, "ERR_OKF_WRITE");
        assert_eq!(error.path, "index");
        assert!(
            error
                .cause
                .unwrap()
                .to_string()
                .contains("candidate corrupted")
        );
        for (error, code) in [
            (
                PersistentError::RebuildRequired("live corruption".into()),
                "ERR_OKF_REBUILD_REQUIRED",
            ),
            (
                PersistentError::Invalid("invalid source".into()),
                "ERR_OKF_CACHE_INVALID",
            ),
            (
                PersistentError::Unusable("closed writer".into()),
                "ERR_OKF_WRITER_UNUSABLE",
            ),
            (
                PersistentError::Uncertain("publication".into()),
                "ERR_OKF_COMMIT_UNCERTAIN",
            ),
        ] {
            assert_eq!(project_error(error, "index", true).code, code);
        }
    }

    #[test]
    fn failed_sampling_releases_candidate_and_preserves_every_served_projection() {
        let root = tempfile::tempdir().unwrap();
        let mut writer =
            PersistentWriter::create(root.path(), vec![document("old"), document("other")])
                .unwrap();
        let handle = ReaderHandle {
            path: root.path().to_str().unwrap().into(),
            root: Mutex::new(Some(root.path().to_owned())),
            installed: RwLock::new(Some(
                installed(PersistentReader::open(root.path()).unwrap(), "<test>").unwrap(),
            )),
        };
        let before = handle.installed.read().clone().unwrap();
        let logical = before.view.logical_stats().unwrap();
        let entry = before.view.lookup("old").unwrap().unwrap();
        let (_, cursor) = before.view.inventory_page(1, None).unwrap();
        let cursor = cursor.unwrap();

        writer
            .apply_batch(vec![BatchOperation::Upsert(Box::new(document("new")))])
            .unwrap();
        let candidate = PersistentReader::open(root.path()).unwrap();
        let candidate_view = candidate.view();
        let rejected = Arc::downgrade(&candidate_view);
        let target = root.path().join(&candidate_view.directory);
        let component = fs::read_dir(target)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|extension| extension == "idx"))
            .unwrap();
        let saved = component.with_extension("saved");
        fs::rename(&component, &saved).unwrap();
        fs::create_dir(&component).unwrap();
        drop(candidate_view);
        let error = handle.install(candidate).unwrap_err();
        assert_eq!(error.code, "ERR_OKF_REBUILD_REQUIRED");
        assert!(
            rejected.upgrade().is_none(),
            "rejected view and its lease must be released"
        );
        let after = handle.installed.read().clone().unwrap();
        assert!(Arc::ptr_eq(&before, &after));
        assert_eq!(after.bytes, before.bytes);
        assert_eq!(
            format!("{:?}", after.view.logical_stats().unwrap()),
            format!("{logical:?}")
        );
        assert_eq!(
            after.view.lookup("old").unwrap().unwrap().fingerprint,
            entry.fingerprint
        );
        assert!(after.view.lookup("new").unwrap().is_none());
        assert_eq!(after.view.search("old", None).unwrap().len(), 1);
        assert_eq!(after.view.search("new", None).unwrap().len(), 0);
        assert_eq!(
            after.view.inventory_page(1, Some(&cursor)).unwrap().0.len(),
            1
        );

        fs::remove_dir(&component).unwrap();
        fs::rename(saved, component).unwrap();
        handle
            .install(PersistentReader::open(root.path()).unwrap())
            .unwrap();
        let after = handle.installed.read().clone().unwrap();
        assert!(after.view.lookup("new").unwrap().is_some());
        assert_eq!(after.view.logical_stats().unwrap().documents.total, 3.0);
        assert!(after.view.inventory_page(1, Some(&cursor)).is_err());
        writer.close().unwrap();
    }
}
