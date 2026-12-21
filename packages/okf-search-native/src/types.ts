export type IsoDateTime = string;

export type OkfStatus = "draft" | "stable" | "deprecated";

export type OkfTrustTier =
  | "unverified"
  | "machine-confirmed"
  | "human-reviewed";

export interface OkfTimeWindow {
  from: IsoDateTime;
  to: IsoDateTime;
}

export interface OkfSource {
  id?: string;
  resource: string;
  title?: string;
  author?: string;
  usageCount?: number;
  lastModified?: IsoDateTime;
  usageWindow?: OkfTimeWindow;
}

export interface OkfGeneration {
  by: string;
  at?: IsoDateTime;
}

export interface OkfVerification {
  by: string;
  at: IsoDateTime;
}

export interface OkfParameter {
  name: string;
  type: string;
  required: boolean;
}

export interface OkfExecutor {
  resource: string;
  receipt: string[];
}

export interface OkfAttester {
  resource: string;
}

export interface OkfDocument {
  id: string;
  type: string;
  title: string;
  description?: string;
  resource?: string;
  tags: string[];
  sources: OkfSource[];
  usageWindow?: OkfTimeWindow;
  generated?: OkfGeneration;
  verified: OkfVerification[];
  status: OkfStatus;
  staleAfter?: IsoDateTime;
  runtime?: string;
  parameters?: OkfParameter[];
  computation?: string;
  executor?: OkfExecutor;
  attester?: OkfAttester;
  body: string;
  extensions: Record<string, unknown>;
}

export interface OkfDocumentInput {
  /**
   * Relative POSIX identity. Empty and `.` segments normalize away;
   * case and `\\` remain significant.
   */
  path: string;
  markdown: string;
}

export interface OkfOpenOptions {
  readonly cachePath?: string;
}

export type OkfDiagnosticCode = "ERR_OKF_PARSE" | "ERR_OKF_FIELD";

export type OkfErrorCode =
  | "ERR_OKF_READ"
  | "ERR_OKF_PARSE"
  | "ERR_OKF_FIELD"
  | "ERR_OKF_CACHE_INVALID"
  | "ERR_OKF_CACHE_INCOMPATIBLE"
  | "ERR_OKF_WRITE"
  | "ERR_OKF_CACHE_BUSY"
  | "ERR_OKF_INDEX_UNUSABLE"
  | "ERR_OKF_UNSUPPORTED";

export interface OkfDiagnostic {
  code: OkfDiagnosticCode;
  path: string;
  field?: string;
  message: string;
}

export type OkfValidationResult =
  | {
      readonly isValid: true;
      readonly isIndexable: true;
      readonly errors: readonly [];
    }
  | {
      readonly isValid: false;
      readonly isIndexable: true;
      readonly errors: readonly [OkfDiagnostic, ...OkfDiagnostic[]];
    }
  | {
      readonly isValid: false;
      readonly isIndexable: false;
      readonly errors: readonly [OkfDiagnostic, ...OkfDiagnostic[]];
    };

export interface OkfDegradedDocument {
  readonly documentId: string;
  readonly path: string;
  readonly diagnostics: readonly [OkfDiagnostic, ...OkfDiagnostic[]];
}

export interface OkfLogicalIndexStats {
  readonly documents: {
    readonly total: number;
    readonly strict: number;
    readonly degraded: number;
  };
  readonly types: readonly {
    readonly type: string;
    readonly documentCount: number;
  }[];
  readonly statuses: {
    readonly draft: number;
    readonly stable: number;
    readonly deprecated: number;
    readonly unclassified: number;
  };
  readonly trustTiers: {
    readonly unverified: number;
    readonly machineConfirmed: number;
    readonly humanReviewed: number;
    readonly unclassified: number;
  };
}

export type OkfIndexStorageStats =
  | {
      readonly kind: "in-memory-index-files";
      readonly sizeInBytes: number;
    }
  | {
      readonly kind: "serialized-index";
      readonly format: "minisearch-json-utf8";
      readonly sizeInBytes: number;
    };

export interface OkfIndexStats {
  readonly logical: OkfLogicalIndexStats;
  readonly storage: OkfIndexStorageStats;
}

export type OkfConformance = "strict" | "degraded";

export type OkfIngestResult =
  | { readonly conformance: "strict"; readonly document: OkfDocument }
  | ({ readonly conformance: "degraded" } & OkfDegradedDocument);

export type OkfSearchField =
  | "resource"
  | "title"
  | "heading"
  | "description"
  | "tags"
  | "type"
  | "sources"
  | "body";

export interface OkfSearchOptions {
  limit?: number;
  /** Maximum section-text window in UTF-16 code units, like String.length. */
  snippetLength?: number;
  where?: {
    types?: readonly string[];
    tagsAny?: readonly string[];
    /** Exact first components of slash-delimited document IDs. Empty matches nothing. */
    bundlesAny?: readonly string[];
    statuses?: readonly OkfStatus[];
    trustTiers?: readonly OkfTrustTier[];
    stale?: boolean;
    conformance?: readonly OkfConformance[];
  };
  asOf?: Date;
  match?: "any" | "all";
  fields?: readonly OkfSearchField[];
  boost?: Readonly<Partial<Record<OkfSearchField, number>>>;
  fuzzy?: boolean | number;
}

export interface OkfSearchHit {
  documentId: string;
  title: string;
  sectionId: string;
  score: number;
  conformance: OkfConformance;
  matchedFields: OkfSearchField[];
  headingPath: string;
  path: string;
  startLine: number;
  endLine: number;
  snippet: string;
}

/** Persistent-only failures, separate from the existing OkfErrorCode union. */
export type OkfPersistentErrorCode =
  | "ERR_OKF_COMMIT_UNCERTAIN"
  | "ERR_OKF_WRITER_UNUSABLE"
  | "ERR_OKF_HANDLE_CLOSED"
  | "ERR_OKF_REBUILD_REQUIRED";

export type OkfPersistentBatchOperation =
  | { readonly type: "upsert"; readonly input: OkfDocumentInput }
  | { readonly type: "remove"; readonly documentId: string };

export interface OkfPersistentCommit {
  /** Decimal opstamp, never rounded through a JavaScript number. */
  readonly opstamp: string;
  /** The commit succeeded, but this writer must be closed and reopened. */
  readonly refreshError?: string;
}

export interface OkfPersistentRebuild {
  /** Decimal opstamp of the published replacement. */
  readonly opstamp: string;
  /** Publication succeeded; retry cleanup explicitly with reclaimRetired(). */
  readonly retirementError?: string;
}

export interface OkfPersistentReclaim {
  readonly removed: number;
  /** Busy leases or platform errors prevented removal; retry explicitly. */
  readonly retained: number;
}

export interface OkfPersistentWriter {
  applyBatch(ops: readonly OkfPersistentBatchOperation[]): Promise<OkfPersistentCommit>;
  /** Replace all documents, preserving accepted submission order. */
  rebuild(inputs: readonly OkfDocumentInput[]): Promise<OkfPersistentRebuild>;
  /** Retry removal of non-current directories under the root writer lock. */
  reclaimRetired(): Promise<OkfPersistentReclaim>;
  /** Fence new submissions and drain accepted work, without an implicit commit. */
  close(): Promise<void>;
}

export interface OkfPersistentInventoryEntry {
  readonly documentId: string;
  readonly path: string;
  /** Version 1: sha256:<lowercase hex> of the exact accepted raw UTF-8 source. */
  readonly fingerprint: string;
}

export interface OkfPersistentInventoryPage {
  readonly entries: readonly OkfPersistentInventoryEntry[];
  /** Valid only for the currently installed reader view. */
  readonly nextCursor?: string;
}

export interface OkfPersistentStats {
  readonly logical: OkfLogicalIndexStats;
  readonly storage: {
    readonly kind: "persistent-index-files";
    /**
     * Bytes sampled when this view was opened/refreshed, not reader memory.
     * Includes only still-linked committed segment components and pinned delete
     * generations in this view's target. Excludes metadata/control/lock files,
     * staged segments, other generations, and replaced directories. Files
     * unlinked before the sample count as zero even if still mapped.
     */
    readonly sizeInBytes: number;
  };
}

export interface OkfPersistentReader {
  search(text: string, options?: OkfSearchOptions): OkfSearchHit[];
  /** Install a complete committed view; failure preserves the previous view. */
  refresh(): Promise<void>;
  lookup(documentId: string): OkfPersistentInventoryEntry | null;
  /** Limit must be an integer from 1 to 1000. */
  listInventory(options: { limit: number; cursor?: string }): OkfPersistentInventoryPage;
  stats(): OkfPersistentStats;
  close(): Promise<void>;
}

export interface OkfSearch {
  indexStats(): OkfIndexStats;
  save(path: string): Promise<void>;
  ingest(input: OkfDocumentInput): OkfIngestResult;
  listDegradedDocuments(): readonly OkfDegradedDocument[];
  listTypes(): readonly string[];
  remove(path: string): boolean;
  search(query: string, options?: OkfSearchOptions): OkfSearchHit[];
  autoSuggest(query: string, options?: OkfSearchOptions): never;
}
