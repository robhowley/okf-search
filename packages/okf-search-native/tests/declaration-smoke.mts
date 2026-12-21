import {
  OkfError,
  createOkfSearch,
  createPersistentIndex,
  openPersistentReader,
  openPersistentWriter,
  rebuildPersistentIndex,
  type OkfPersistentRebuild,
  type OkfPersistentReclaim,
  type OkfPersistentWriter,
  type OkfPersistentReader,
  type OkfPersistentCommit,
  type OkfPersistentBatchOperation,
  type OkfPersistentInventoryEntry,
  type OkfPersistentInventoryPage,
  type OkfPersistentStats,
  type OkfPersistentErrorCode,
  OkfPersistentError,
  openOkf,
  validateOkfDocument,
} from "okf-search-native";
import type {
  IsoDateTime,
  OkfAttester,
  OkfConformance,
  OkfDiagnostic,
  OkfDiagnosticCode,
  OkfDegradedDocument,
  OkfDocument,
  OkfDocumentInput,
  OkfErrorCode,
  OkfExecutor,
  OkfGeneration,
  OkfIndexStats,
  OkfIndexStorageStats,
  OkfLogicalIndexStats,
  OkfOpenOptions,
  OkfIngestResult,
  OkfParameter,
  OkfSearch,
  OkfSearchField,
  OkfSearchHit,
  OkfSearchOptions,
  OkfSource,
  OkfStatus,
  OkfTimeWindow,
  OkfTrustTier,
  OkfValidationResult,
  OkfVerification,
} from "okf-search-native";
import {
  NativeOkfSearch,
  type Diagnostic as PreparedDiagnostic,
  type PreparedDocument,
  type SearchHit as PreparedSearchHit,
  type SearchOptions as PreparedSearchOptions,
  type SearchWhere as PreparedSearchWhere,
} from "okf-search-native/prepared";
// @ts-expect-error Generated bindings stay at the prepared subpath.
import type { NativeOkfSearch as RootNativeOkfSearch } from "okf-search-native";
// @ts-expect-error Suggestion DTOs are not part of the friendly root.
import type { OkfSuggestion } from "okf-search-native";
// @ts-expect-error Preparation implementation types are private.
import type { PrepareError } from "okf-search-native";

type Same<T, U> =
  (<V>() => V extends T ? 1 : 2) extends
  (<V>() => V extends U ? 1 : 2) ? true : false;
type Assert<T extends true> = T;
type PersistentErrors = Assert<Same<OkfPersistentErrorCode, "ERR_OKF_COMMIT_UNCERTAIN" | "ERR_OKF_WRITER_UNUSABLE" | "ERR_OKF_HANDLE_CLOSED" | "ERR_OKF_REBUILD_REQUIRED">>;
const closedPersistentError: OkfPersistentError = new OkfPersistentError("ERR_OKF_HANDLE_CLOSED", "Closed");
void closedPersistentError;
type PersistentCreate = Assert<Same<typeof createPersistentIndex, (indexPath: string) => Promise<OkfPersistentWriter>>>;
type PersistentWriterOpen = Assert<Same<typeof openPersistentWriter, (indexPath: string) => Promise<OkfPersistentWriter>>>;
type PersistentReaderOpen = Assert<Same<typeof openPersistentReader, (indexPath: string) => Promise<OkfPersistentReader>>>;
type PersistentBatch = Assert<Same<OkfPersistentWriter["applyBatch"], (ops: readonly OkfPersistentBatchOperation[]) => Promise<OkfPersistentCommit>>>;
type PersistentRebuild = Assert<Same<OkfPersistentWriter["rebuild"], (inputs: readonly OkfDocumentInput[]) => Promise<OkfPersistentRebuild>>>;
type PersistentRecover = Assert<Same<typeof rebuildPersistentIndex, (indexPath: string, inputs: readonly OkfDocumentInput[]) => Promise<OkfPersistentWriter>>>;
type PersistentReclaim = Assert<Same<OkfPersistentWriter["reclaimRetired"], () => Promise<OkfPersistentReclaim>>>;
type RebuildResult = Assert<Same<OkfPersistentRebuild, { readonly opstamp: string; readonly retirementError?: string }>>;
type ReclaimResult = Assert<Same<OkfPersistentReclaim, { readonly removed: number; readonly retained: number }>>;
// @ts-expect-error Live recovery errors must not expand the RAM/snapshot error union.
const rebuildRamError: OkfErrorCode = "ERR_OKF_REBUILD_REQUIRED";
void rebuildRamError;
type PersistentSearch = Assert<Same<OkfPersistentReader["search"], OkfSearch["search"]>>;
type PersistentRefresh = Assert<Same<OkfPersistentReader["refresh"], () => Promise<void>>>;
type PersistentClose = Assert<Same<OkfPersistentReader["close"], () => Promise<void>>>;
type PersistentWriterClose = Assert<Same<OkfPersistentWriter["close"], () => Promise<void>>>;
type PersistentLookup = Assert<Same<OkfPersistentReader["lookup"], (documentId: string) => OkfPersistentInventoryEntry | null>>;
type PersistentStats = Assert<Same<OkfPersistentReader["stats"], () => OkfPersistentStats>>;
const persistentOperations: readonly OkfPersistentBatchOperation[] = [
  { type: "upsert", input: { path: "note.md", markdown: "---\\ntype: note\\n---\\nBody" } },
  { type: "remove", documentId: "note" },
];
declare const persistentReader: OkfPersistentReader;
const persistentPage: OkfPersistentInventoryPage = persistentReader.listInventory({ limit: 100, cursor: "opaque" });
declare const persistentCommit: OkfPersistentCommit;
const losslessOpstamp: string = persistentCommit.opstamp;
const refreshWarning: string | undefined = persistentCommit.refreshError;
// @ts-expect-error Commits never expose a lossy numeric opstamp.
const numericOpstamp: number = persistentCommit.opstamp;
// @ts-expect-error Removing requires a document ID, not a document path field.
const invalidPersistentRemove: OkfPersistentBatchOperation = { type: "remove", path: "note.md" };
void [persistentOperations, persistentPage, losslessOpstamp, refreshWarning, numericOpstamp, invalidPersistentRemove];

// @ts-expect-error The unordered persistent bridge is private.
import type { PersistentBridge } from "okf-search-native/prepared";
type NoPreparedPersistentStatics = Assert<Same<
  Extract<keyof typeof NativeOkfSearch, "openPersistentWriterRaw" | "openPersistentReaderRaw" | "applyPersistentBatchRaw" | "rebuildPersistentWriterRaw" | "recoverPersistentWriterRaw" | "reclaimPersistentRetiredRaw" | "closePersistentWriterRaw" | "refreshPersistentReaderRaw" | "closePersistentReaderRaw" | "searchPersistentRaw" | "lookupPersistentRaw" | "inventoryPersistentRaw" | "statsPersistentRaw">,
  never
>>;

type ExactPreparedRemove = Assert<Same<
  NativeOkfSearch["removeDocument"],
  (documentId: string) => boolean
>>;
type ExactNativeOpen = Assert<Same<
  typeof NativeOkfSearch.openRaw,
  (root: string, cachePath?: string | null) => Promise<NativeOkfSearch>
>>;
type ExactNativeSave = Assert<Same<
  NativeOkfSearch["save"],
  (path: string) => Promise<void>
>>;

type ExactErrorCode = Assert<Same<
  OkfErrorCode,
  | "ERR_OKF_READ"
  | "ERR_OKF_PARSE"
  | "ERR_OKF_FIELD"
  | "ERR_OKF_CACHE_INVALID"
  | "ERR_OKF_CACHE_INCOMPATIBLE"
  | "ERR_OKF_WRITE"
  | "ERR_OKF_CACHE_BUSY"
  | "ERR_OKF_INDEX_UNUSABLE"
  | "ERR_OKF_UNSUPPORTED"
>>;
type ExactOpenOptions = Assert<Same<
  OkfOpenOptions,
  { readonly cachePath?: string }
>>;
type ExactOpen = Assert<Same<
  typeof openOkf,
  (root: string, options?: OkfOpenOptions) => Promise<OkfSearch>
>>;
type ExactSave = Assert<Same<
  OkfSearch["save"],
  (path: string) => Promise<void>
>>;
type ExactDiagnosticCode = Assert<Same<
  OkfDiagnosticCode,
  "ERR_OKF_PARSE" | "ERR_OKF_FIELD"
>>;
type ExactConformance = Assert<Same<OkfConformance, "strict" | "degraded">>;
type ExactStatus = Assert<Same<OkfStatus, "draft" | "stable" | "deprecated">>;
type ExactTrustTier = Assert<Same<
  OkfTrustTier,
  "unverified" | "machine-confirmed" | "human-reviewed"
>>;
type ExactSearchField = Assert<Same<
  OkfSearchField,
  | "resource"
  | "title"
  | "heading"
  | "description"
  | "tags"
  | "type"
  | "sources"
  | "body"
>>;
type ExactSearchKeys = Assert<Same<
  keyof OkfSearchOptions,
  "limit" | "snippetLength" | "where" | "asOf" | "match" | "fields" | "boost" | "fuzzy"
>>;
type ExactWhereKeys = Assert<Same<
  keyof NonNullable<OkfSearchOptions["where"]>,
  "types" | "tagsAny" | "bundlesAny" | "statuses" | "trustTiers" | "stale" | "conformance"
>>;
type ExactAutoSuggest = Assert<Same<
  OkfSearch["autoSuggest"],
  (query: string, options?: OkfSearchOptions) => never
>>;
type ExactIndexStats = Assert<Same<
  OkfSearch["indexStats"],
  () => OkfIndexStats
>>;
type ExactIndexStorageStats = Assert<Same<
  OkfIndexStorageStats,
  | {
      readonly kind: "in-memory-index-files";
      readonly sizeInBytes: number;
    }
  | {
      readonly kind: "serialized-index";
      readonly format: "minisearch-json-utf8";
      readonly sizeInBytes: number;
    }
>>;
type ExactIndexStorageSize = Assert<Same<
  OkfIndexStats["storage"]["sizeInBytes"],
  number
>>;

const unsupported = new OkfError("ERR_OKF_UNSUPPORTED", "autoSuggest");
const rootHandle: OkfSearch = createOkfSearch([]);
const opened: Promise<OkfSearch> = openOkf(".", { cachePath: ".cache/okf" });
const saved: Promise<void> = rootHandle.save(".cache/okf");
const validation: OkfValidationResult = validateOkfDocument({
  path: "types.md",
  markdown: "---\ntype: note\n---\n",
});

const preparedWhere: PreparedSearchWhere = {
  types: ["project-specific"],
  tagsAny: ["custom-tag"],
  statuses: ["draft", "stable", "deprecated"],
  trustTiers: ["unverified", "machine-confirmed", "human-reviewed"],
  conformance: ["strict", "degraded"],
};
const preparedOptions: PreparedSearchOptions = {
  match: "all",
  fields: [
    "resource",
    "title",
    "heading",
    "description",
    "tags",
    "type",
    "sources",
    "body",
  ],
  where: preparedWhere,
};
const preparedMetadata: Pick<
  PreparedDocument,
  "type" | "conformance" | "status" | "trustTier"
> = {
  type: "project-specific",
  conformance: "degraded",
  status: "deprecated",
  trustTier: "machine-confirmed",
};
const preparedHitMetadata: Pick<
  PreparedSearchHit,
  "conformance" | "matchedFields"
> = {
  conformance: "strict",
  matchedFields: ["title", "body"],
};
const customDiagnosticCode: PreparedDiagnostic["code"] = "ERR_PROJECT_CUSTOM";

// @ts-expect-error Prepared match only accepts "any" or "all".
const invalidPreparedMatch: PreparedSearchOptions["match"] = "every";
// @ts-expect-error Prepared fields only accept public search fields.
const invalidPreparedField: NonNullable<PreparedSearchOptions["fields"]> = ["headingText"];
// @ts-expect-error Prepared status filters only accept known statuses.
const invalidPreparedStatusFilter: NonNullable<PreparedSearchWhere["statuses"]> = ["pending"];
// @ts-expect-error Prepared trust-tier filters only accept known trust tiers.
const invalidPreparedTrustTierFilter: NonNullable<PreparedSearchWhere["trustTiers"]> = ["manual"];
// @ts-expect-error Prepared conformance filters only accept known conformances.
const invalidPreparedConformanceFilter: NonNullable<PreparedSearchWhere["conformance"]> = ["partial"];
// @ts-expect-error Prepared documents only accept known conformance values.
const invalidPreparedDocumentConformance: PreparedDocument["conformance"] = "partial";
// @ts-expect-error Prepared documents only accept known status values.
const invalidPreparedDocumentStatus: NonNullable<PreparedDocument["status"]> = "pending";
// @ts-expect-error Prepared documents only accept known trust tiers.
const invalidPreparedDocumentTrustTier: NonNullable<PreparedDocument["trustTier"]> = "manual";
// @ts-expect-error Prepared hits only accept known conformance values.
const invalidPreparedHitConformance: PreparedSearchHit["conformance"] = "partial";
// @ts-expect-error Prepared hits only accept public search fields.
const invalidPreparedHitField: PreparedSearchHit["matchedFields"] = ["headingText"];

declare const stats: OkfIndexStats;
const sizeInBytes: number = stats.storage.sizeInBytes;
const options: OkfSearchOptions = {
  snippetLength: 240,
  match: "all",
  fields: ["title", "heading", "body"] as const,
  where: {
    statuses: ["stable"] as const,
    trustTiers: ["human-reviewed"] as const,
    conformance: ["strict"] as const,
  },
};

declare const prepared: PreparedDocument[];
const native = NativeOkfSearch.fromPrepared(prepared);
native.search("memory", preparedOptions);
native.removeDocument("prepared");
// @ts-expect-error Prepared removal accepts only a document ID.
native.removeDocument({ documentId: "prepared", path: "prepared.md" });

void [
  unsupported,
  rootHandle,
  opened,
  saved,
  validation,
  options,
  null as ExactErrorCode | null,
  null as ExactOpenOptions | null,
  null as ExactOpen | null,
  null as ExactSave | null,
  null as ExactNativeOpen | null,
  null as ExactNativeSave | null,
  null as ExactDiagnosticCode | null,
  null as ExactConformance | null,
  null as ExactStatus | null,
  null as ExactTrustTier | null,
  null as ExactSearchField | null,
  null as ExactSearchKeys | null,
  null as ExactWhereKeys | null,
  null as ExactAutoSuggest | null,
  null as ExactIndexStats | null,
  null as ExactIndexStorageStats | null,
  null as ExactIndexStorageSize | null,
  null as OkfIndexStorageStats | null,
  sizeInBytes,
  null as OkfLogicalIndexStats | null,
  null as ExactPreparedRemove | null,
  null as IsoDateTime | null,
  null as OkfAttester | null,
  null as OkfDiagnostic | null,
  null as OkfDegradedDocument | null,
  null as OkfDocument | null,
  null as OkfDocumentInput | null,
  null as OkfExecutor | null,
  null as OkfGeneration | null,
  null as OkfIngestResult | null,
  null as OkfParameter | null,
  null as OkfSearchHit | null,
  null as OkfSource | null,
  null as OkfTimeWindow | null,
  null as OkfValidationResult | null,
  null as OkfVerification | null,
  null as RootNativeOkfSearch | null,
  null as OkfSuggestion | null,
  null as PrepareError | null,
];
