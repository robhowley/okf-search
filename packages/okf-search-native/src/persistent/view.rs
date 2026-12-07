use super::*;
use sha2::{Digest, Sha256};
use std::ops::ControlFlow;
use tantivy::DocSet;
use tantivy::collector::TopDocs;
use tantivy::index::{SegmentComponent, SegmentId};

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct InventoryEntry {
    pub(crate) document_id: String,
    pub(crate) path: String,
    pub(crate) fingerprint: String,
    pub(crate) document_type: String,
    pub(crate) conformance: String,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) status: Option<String>,
    pub(crate) trust_tier: Option<String>,
    pub(crate) section_count: usize,
}

impl From<&WriteDocument> for InventoryEntry {
    fn from(input: &WriteDocument) -> Self {
        let document = &input.document;
        Self {
            document_id: document.document_id.clone(),
            path: document.path.clone(),
            fingerprint: input.fingerprint.clone(),
            document_type: document.document_type.clone(),
            conformance: document.conformance.clone(),
            diagnostics: document.diagnostics.clone(),
            status: document.status.clone(),
            trust_tier: document.trust_tier.clone(),
            section_count: document.sections.len(),
        }
    }
}

pub(crate) struct PersistentView {
    searcher: tantivy::Searcher,
    _reader: IndexReader,
    pub(super) index: Index,
    pub(super) fields: PersistentFields,
    pub(crate) directory: String,
    target: PathBuf,
    cursor_secret: String,
    // Must drop after the searcher, reader and index. Every Arc clone pins this.
    _lease: File,
}

pub(crate) struct PersistentReader {
    root: PathBuf,
    installed: Arc<PersistentView>,
}

impl PersistentReader {
    pub(crate) fn open(root_path: &Path) -> Result<Self> {
        let root_path = std::path::absolute(root_path)?;
        let (name, path, lease) = root::open_leased(&root_path)?;
        Self::from_target(&root_path, name, &path, lease)
    }

    pub(super) fn from_target(
        root_path: &Path,
        name: String,
        path: &Path,
        lease: File,
    ) -> Result<Self> {
        let (index, fields) = open_index(path)?;
        let reader: IndexReader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let searcher = reader.searcher();
        Ok(Self {
            root: root_path.to_owned(),
            installed: Arc::new(PersistentView {
                searcher,
                _reader: reader,
                index,
                fields,
                directory: name,
                target: path.to_owned(),
                cursor_secret: SegmentId::generate_random().uuid_string(),
                _lease: lease,
            }),
        })
    }

    pub(crate) fn view(&self) -> Arc<PersistentView> {
        Arc::clone(&self.installed)
    }

    /// Opening a candidate cannot disturb the previously installed view.
    pub(crate) fn refresh(&mut self) -> Result<()> {
        let candidate = Self::open(&self.root)?;
        self.installed = candidate.installed;
        Ok(())
    }
}

fn search_error(error: CommittedSearchError) -> Error {
    let cause = match error {
        CommittedSearchError::Index(EngineError::StoredInvariant(cause)) => cause,
        CommittedSearchError::Index(EngineError::Tantivy(
            error @ tantivy::TantivyError::DataCorruption(_),
        )) => error.to_string(),
        error => return error.into_napi(),
    };
    Error::new(
        Status::GenericFailure,
        format!(
            "[ERR_OKF_REBUILD_REQUIRED] {}",
            PersistentError::RebuildRequired(cause)
        ),
    )
}

impl PersistentView {
    pub(crate) fn search(
        &self,
        text: &str,
        options: Option<SearchOptions>,
    ) -> NapiResult<Vec<SearchHit>> {
        search_committed(&self.searcher, &self.fields.search, None, text, options)
            .map_err(search_error)
    }

    pub(crate) fn section_count(&self) -> u64 {
        self.searcher.num_docs()
    }

    pub(crate) fn lookup(&self, document_id: &str) -> Result<Option<InventoryEntry>> {
        let query = BooleanQuery::intersection(vec![
            Box::new(TermQuery::new(
                Term::from_field_text(self.fields.search.document_id, document_id),
                IndexRecordOption::Basic,
            )) as Box<dyn Query>,
            Box::new(TermQuery::new(
                Term::from_field_u64(self.fields.marker, 1),
                IndexRecordOption::Basic,
            )),
        ]);
        let matches = self
            .searcher
            .search(&query, &TopDocs::with_limit(2).order_by_score())?;
        if matches.len() > 1 {
            return Err(PersistentError::RebuildRequired(format!(
                "duplicate inventory marker for `{document_id}`"
            )));
        }
        matches
            .first()
            .map(|(_, address)| self.read_inventory(*address))
            .transpose()
    }

    /// Pages exact live markers in pinned segment/document order, not identity order.
    /// Limits are 1..=10_000. A cursor belongs only to this installed view (or its
    /// Arc clones), never an independently opened or refreshed view. Old views
    /// remain pageable across writer flushes, commits and merges.
    pub(crate) fn inventory_page(
        &self,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<(Vec<InventoryEntry>, Option<String>)> {
        if !(1..=10_000).contains(&limit) {
            return Err(PersistentError::Invalid(
                "inventory page limit must be in 1..=10000".into(),
            ));
        }
        let start = cursor.map(|value| self.decode_cursor(value)).transpose()?;
        let mut entries = Vec::new();
        let mut next = None;
        self.visit_live_markers(start, |address| {
            if entries.len() == limit {
                next = Some(self.encode_cursor(address));
                return Ok(ControlFlow::Break(()));
            }
            entries.push(self.read_inventory(address)?);
            Ok(ControlFlow::Continue(()))
        })?;
        Ok((entries, next))
    }

    fn visit_live_markers(
        &self,
        start: Option<DocAddress>,
        mut visit: impl FnMut(DocAddress) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        let term = Term::from_field_u64(self.fields.marker, 1);
        for (ordinal, segment) in self.searcher.segment_readers().iter().enumerate() {
            let ordinal = ordinal as u32;
            if start.is_some_and(|address| ordinal < address.segment_ord) {
                continue;
            }
            let inverted = segment.inverted_index(self.fields.marker)?;
            let Some(mut postings) = inverted.read_postings(&term, IndexRecordOption::Basic)?
            else {
                continue;
            };
            let mut doc = match start {
                Some(address) if address.segment_ord == ordinal => postings.seek(address.doc_id),
                _ => postings.doc(),
            };
            while doc != tantivy::TERMINATED {
                if !segment.is_deleted(doc) && visit(DocAddress::new(ordinal, doc))?.is_break() {
                    return Ok(());
                }
                doc = postings.advance();
            }
        }
        Ok(())
    }

    fn encode_cursor(&self, address: DocAddress) -> String {
        // The per-view random secret is never exposed. Fixed-width digest plus
        // canonical numeric encoding rejects altered offsets as well as other views.
        let position = format!("v1:{}:{}", address.segment_ord, address.doc_id);
        let mut digest = Sha256::new();
        digest.update(self.cursor_secret.as_bytes());
        digest.update(position.as_bytes());
        format!("{position}:{:x}", digest.finalize())
    }

    fn decode_cursor(&self, cursor: &str) -> Result<DocAddress> {
        let invalid = || PersistentError::Invalid("invalid inventory cursor for this view".into());
        if cursor.len() > 100 {
            return Err(invalid());
        }
        let mut parts = cursor.split(':');
        if parts.next() != Some("v1") {
            return Err(invalid());
        }
        let segment_ord: u32 = parts
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        let doc_id: u32 = parts
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        let address = DocAddress::new(segment_ord, doc_id);
        if self.encode_cursor(address) != cursor
            || self
                .searcher
                .segment_readers()
                .get(segment_ord as usize)
                .is_none_or(|segment| doc_id >= segment.max_doc())
        {
            return Err(invalid());
        }
        Ok(address)
    }

    /// Logical lengths of still-linked committed segment files in this view's
    /// leased target. Excludes control files, other views' segments and staged
    /// files. Not allocated disk blocks, mapped bytes or reader memory.
    ///
    /// Independent directory instances may unlink old mapped files after merge;
    /// missing paths count as zero, while old mappings remain usable. This
    /// on-demand sum is not atomic against concurrent unlink. Other I/O errors
    /// and overflow fail rather than reporting a partial sum.
    pub(crate) fn storage_bytes(&self) -> Result<u64> {
        let mut total = 0u64;
        for segment in self.searcher.segment_readers() {
            let mut meta = self
                .index
                .new_segment_meta(segment.segment_id(), segment.max_doc());
            if let Some(opstamp) = segment.delete_opstamp() {
                meta = meta.with_delete_meta(segment.num_deleted_docs(), opstamp);
            }
            for component in SegmentComponent::iterator() {
                if *component == SegmentComponent::Delete && segment.delete_opstamp().is_none() {
                    continue;
                }
                let path = self.target.join(meta.relative_path(*component));
                let metadata = match std::fs::metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                if !metadata.is_file() {
                    return Err(PersistentError::RebuildRequired(format!(
                        "segment component is not a regular file: {}",
                        path.display()
                    )));
                }
                total = total.checked_add(metadata.len()).ok_or_else(|| {
                    PersistentError::Invalid("persistent storage byte count overflow".into())
                })?;
            }
        }
        Ok(total)
    }

    pub(super) fn check_owner(&self, field: Field, value: &str, owner: &str) -> Result<()> {
        // Exact terms, including deleted-row filtering in the pinned Searcher.
        // Do not scan markers or build an in-memory corpus ownership table.
        let query = BooleanQuery::new(vec![
            (
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(field, value),
                    IndexRecordOption::Basic,
                )),
            ),
            (
                Occur::MustNot,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.fields.search.document_id, owner),
                    IndexRecordOption::Basic,
                )),
            ),
        ]);
        if self.searcher.search(&query, &Count)? != 0 {
            return Err(PersistentError::Invalid(format!(
                "`{value}` is owned by another document"
            )));
        }
        Ok(())
    }

    fn read_inventory(&self, address: DocAddress) -> Result<InventoryEntry> {
        let row: TantivyDocument = self.searcher.doc(address)?;
        let required = |field, name| {
            required_text(&row, field, name)
                .map_err(|error| PersistentError::RebuildRequired(error.to_string()))
        };
        let json = required(self.fields.inventory, "inventory")?;
        let entry: InventoryEntry = serde_json::from_str(&json).map_err(|error| {
            PersistentError::RebuildRequired(format!("invalid inventory marker: {error}"))
        })?;
        if entry.document_id != required(self.fields.search.document_id, "document_id")?
            || entry.path != required(self.fields.search.path, "path")?
            || entry.section_count == 0
        {
            return Err(PersistentError::RebuildRequired(
                "inventory marker disagrees with search row".into(),
            ));
        }
        Ok(entry)
    }

    /// Streams live inventory without retaining a corpus-sized table.
    pub(crate) fn visit_inventory(
        &self,
        mut visit: impl FnMut(InventoryEntry) -> Result<()>,
    ) -> Result<()> {
        self.visit_live_markers(None, |address| {
            visit(self.read_inventory(address)?)?;
            Ok(ControlFlow::Continue(()))
        })
    }

    /// Live marker scan is on-demand, never part of open or refresh.
    pub(crate) fn logical_stats(&self) -> Result<LogicalIndexStats> {
        let mut total = 0;
        let mut strict = 0;
        let mut types = BTreeMap::<String, usize>::new();
        let mut statuses = [0usize; 4];
        let mut tiers = [0usize; 4];
        self.visit_inventory(|entry| {
            total += 1;
            strict += usize::from(entry.conformance == "strict");
            *types.entry(entry.document_type).or_default() += 1;
            statuses[match entry.status.as_deref() {
                Some("draft") => 0,
                Some("stable") => 1,
                Some("deprecated") => 2,
                _ => 3,
            }] += 1;
            tiers[match entry.trust_tier.as_deref() {
                Some("unverified") => 0,
                Some("machine-confirmed") => 1,
                Some("human-reviewed") => 2,
                _ => 3,
            }] += 1;
            Ok(())
        })?;
        let number = |count| {
            usize_to_js_number(count, "persistent logical count").map_err(PersistentError::from)
        };
        Ok(LogicalIndexStats {
            documents: IndexDocumentStats {
                total: number(total)?,
                strict: number(strict)?,
                degraded: number(total - strict)?,
            },
            types: types
                .into_iter()
                .map(|(document_type, count)| {
                    Ok(IndexTypeStats {
                        document_type,
                        document_count: number(count)?,
                    })
                })
                .collect::<Result<_>>()?,
            statuses: IndexStatusStats {
                draft: number(statuses[0])?,
                stable: number(statuses[1])?,
                deprecated: number(statuses[2])?,
                unclassified: number(statuses[3])?,
            },
            trust_tiers: IndexTrustTierStats {
                unverified: number(tiers[0])?,
                machine_confirmed: number(tiers[1])?,
                human_reviewed: number(tiers[2])?,
                unclassified: number(tiers[3])?,
            },
        })
    }
}
