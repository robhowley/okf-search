export { createOkfSearch } from "./create-okf-search.js";
export { OkfError } from "./errors.js";
export { openOkf } from "./open-okf.js";
export {
  createPersistentIndex,
  openPersistentReader,
  openPersistentWriter,
  OkfPersistentError,
} from "./persistent-api.js";
export { validateOkfDocument } from "./validate-okf-document.js";

export type {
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
  OkfPersistentBatchOperation,
  OkfPersistentCommit,
  OkfPersistentErrorCode,
  OkfPersistentInventoryEntry,
  OkfPersistentInventoryPage,
  OkfPersistentReader,
  OkfPersistentStats,
  OkfPersistentWriter,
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
} from "./types.js";
