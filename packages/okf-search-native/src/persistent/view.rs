use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use tantivy::collector::TopDocs;

static NEXT_VIEW: AtomicU64 = AtomicU64::new(1);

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

/// Cursor is valid only for this exact installed view, never across refresh.
#[derive(Clone, Copy)]
pub(crate) struct InventoryCursor {
    view: u64,
    after: DocAddress,
}

pub(crate) struct InventoryPage {
    pub(crate) entries: Vec<InventoryEntry>,
    pub(crate) next: Option<InventoryCursor>,
}

pub(crate) struct PersistentView {
    searcher: tantivy::Searcher,
    _reader: IndexReader,
    pub(super) index: Index,
    pub(super) fields: PersistentFields,
    pub(crate) directory: String,
    identity: u64,
    // Must drop after the searcher, reader and index. Every Arc clone pins this.
    _lease: File,
}

pub(crate) struct PersistentReader {
    root: PathBuf,
    installed: Arc<PersistentView>,
}

impl PersistentReader {
    pub(crate) fn open(root_path: &Path) -> Result<Self> {
        let (name, path, lease) = root::open_leased(root_path)?;
        Self::from_target(root_path, name, &path, lease)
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
                identity: NEXT_VIEW.fetch_add(1, Ordering::Relaxed),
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

impl PersistentView {
    pub(crate) fn search(
        &self,
        text: &str,
        options: Option<SearchOptions>,
    ) -> NapiResult<Vec<SearchHit>> {
        search_committed(&self.searcher, &self.fields.search, None, text, options)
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
            return Err(PersistentError::Invalid(format!(
                "duplicate inventory marker for `{document_id}`"
            )));
        }
        matches
            .first()
            .map(|(_, address)| self.read_inventory(*address))
            .transpose()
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
        let json = required_text(&row, self.fields.inventory, "inventory")?;
        let entry: InventoryEntry = serde_json::from_str(&json).map_err(|error| {
            PersistentError::Invalid(format!("invalid inventory marker: {error}"))
        })?;
        if entry.document_id != required_text(&row, self.fields.search.document_id, "document_id")?
            || entry.path != required_text(&row, self.fields.search.path, "path")?
            || entry.section_count == 0
        {
            return Err(PersistentError::Invalid(
                "inventory marker disagrees with search row".into(),
            ));
        }
        Ok(entry)
    }

    fn visit_markers(
        &self,
        after: Option<DocAddress>,
        mut visit: impl FnMut(DocAddress) -> Result<bool>,
    ) -> Result<()> {
        let term = Term::from_field_u64(self.fields.marker, 1);
        for (ordinal, segment) in self.searcher.segment_readers().iter().enumerate() {
            if after.is_some_and(|address| ordinal < address.segment_ord as usize) {
                continue;
            }
            let inverted = segment.inverted_index(self.fields.marker)?;
            let Some(mut postings) = inverted.read_postings(&term, IndexRecordOption::Basic)?
            else {
                continue;
            };
            let mut doc = postings.doc();
            while doc != tantivy::TERMINATED {
                let address = DocAddress::new(ordinal as u32, doc);
                if after.is_none_or(|after| address > after)
                    && !segment.is_deleted(doc)
                    && !visit(address)?
                {
                    return Ok(());
                }
                doc = postings.advance();
            }
        }
        Ok(())
    }

    /// Bounded materialization: never collect the entire inventory to page it.
    pub(crate) fn inventory_page(
        &self,
        limit: usize,
        cursor: Option<InventoryCursor>,
    ) -> Result<InventoryPage> {
        if limit == 0 {
            return Err(PersistentError::Invalid(
                "inventory page limit must be positive".into(),
            ));
        }
        if cursor.is_some_and(|cursor| cursor.view != self.identity) {
            return Err(PersistentError::Invalid(
                "inventory cursor belongs to another view".into(),
            ));
        }
        let mut entries = Vec::new();
        let mut last = None;
        let mut more = false;
        self.visit_markers(cursor.map(|cursor| cursor.after), |address| {
            if entries.len() == limit {
                more = true;
                return Ok(false);
            }
            entries.push(self.read_inventory(address)?);
            last = Some(address);
            Ok(true)
        })?;
        Ok(InventoryPage {
            entries,
            next: if more {
                last.map(|after| InventoryCursor {
                    view: self.identity,
                    after,
                })
            } else {
                None
            },
        })
    }

    /// Live marker scan is on-demand, never part of open or refresh.
    pub(crate) fn logical_stats(&self) -> Result<LogicalIndexStats> {
        let mut total = 0;
        let mut strict = 0;
        let mut types = BTreeMap::<String, usize>::new();
        let mut statuses = [0usize; 4];
        let mut tiers = [0usize; 4];
        self.visit_markers(None, |address| {
            let entry = self.read_inventory(address)?;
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
            Ok(true)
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
