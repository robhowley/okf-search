// @ts-expect-error The facade typecheck intentionally excludes Node ambient types.
import { resolve } from "node:path";
import { PersistentBridge } from "../native.cjs";
import type { LogicalIndexStats } from "../native.cjs";
import { copyLogicalIndexStats, copySearchHit } from "./create-okf-search.js";
import { OkfError, nativeMessage, throwNativeError } from "./errors.js";
import { sanitizeSearchOptions } from "./search-options.js";
import type {
  OkfDocumentInput,
  OkfPersistentBatchOperation,
  OkfPersistentCommit,
  OkfPersistentErrorCode,
  OkfPersistentInventoryEntry,
  OkfPersistentInventoryPage,
  OkfPersistentReader,
  OkfPersistentRebuild,
  OkfPersistentReclaim,
  OkfPersistentStats,
  OkfPersistentWriter,
} from "./types.js";

export class OkfPersistentError extends Error {
  readonly code: OkfPersistentErrorCode;
  readonly path: string;

  constructor(code: OkfPersistentErrorCode, path: string, options?: ErrorOptions) {
    super(code === "ERR_OKF_COMMIT_UNCERTAIN"
      ? `Persistent outcome uncertain for ${path}; reopen and inspect inventory and CURRENT before explicitly retrying`
      : code === "ERR_OKF_REBUILD_REQUIRED"
      ? `Persistent index requires rebuild: ${path}; supply source documents to rebuildPersistentIndex (existing CURRENT required); use createPersistentIndex for a missing index`
      : code === "ERR_OKF_WRITER_UNUSABLE"
      ? `Persistent writer must be closed and reopened: ${path}`
      : `Persistent handle is closed: ${path}`, options);
    this.name = "OkfPersistentError";
    this.code = code;
    this.path = path;
  }
}

function translate(error: unknown, path: string): never {
  const message = nativeMessage(error);
  for (const code of ["ERR_OKF_COMMIT_UNCERTAIN", "ERR_OKF_WRITER_UNUSABLE", "ERR_OKF_HANDLE_CLOSED", "ERR_OKF_REBUILD_REQUIRED"] as const) {
    if (message.startsWith(`[${code}] `)) {
      throw new OkfPersistentError(code, path, { cause: error });
    }
  }
  throwNativeError(error, path);
}

function call<T>(path: string, work: () => T): T {
  try {
    return work();
  } catch (error) {
    translate(error, path);
  }
}

async function callAsync<T>(path: string, work: () => Promise<T>): Promise<T> {
  try {
    return await work();
  } catch (error) {
    translate(error, path);
  }
}

/** Reserve invocation order before running caller getters, including reentry. */
class Submissions {
  private tail: Promise<unknown> = Promise.resolve();
  private closing: Promise<void> | undefined;

  constructor(private readonly path: string) {}

  assertOpen(): void {
    if (this.closing) {
      throw new OkfPersistentError("ERR_OKF_HANDLE_CLOSED", this.path);
    }
  }

  submit<S, T>(snapshot: () => S, work: (value: S) => Promise<T>): Promise<T> {
    if (this.closing) {
      return Promise.reject(new OkfPersistentError("ERR_OKF_HANDLE_CLOSED", this.path));
    }
    let captured: { ok: true; value: S } | { ok: false; error: unknown };
    const result = this.tail.then(() => {
      if (!captured.ok) throw captured.error;
      return work(captured.value);
    });
    // A rejected operation must not poison later accepted work or close.
    this.tail = result.then(() => undefined, () => undefined);
    try {
      captured = { ok: true, value: snapshot() };
    } catch (error) {
      captured = { ok: false, error };
    }
    return result;
  }

  close(work: () => Promise<void>): Promise<void> {
    this.closing ??= this.tail.then(work);
    return this.closing;
  }
}

function snapshotOperations(ops: readonly OkfPersistentBatchOperation[]): OkfPersistentBatchOperation[] {
  return [...ops].map((op) => {
    const type = op.type;
    if (type === "upsert") {
      const input = op.input;
      return { type, input: { path: input.path, markdown: input.markdown } };
    }
    if (type === "remove") return { type, documentId: op.documentId };
    throw new TypeError("Invalid persistent operation type");
  });
}

function snapshotInputs(inputs: readonly OkfDocumentInput[]): OkfDocumentInput[] {
  return [...inputs].map((input) => ({ path: input.path, markdown: input.markdown }));
}

/** Explicit recovery of an existing published root, never initialization. */
export async function rebuildPersistentIndex(
  indexPath: string,
  inputs: readonly OkfDocumentInput[],
): Promise<OkfPersistentWriter> {
  // Capture cwd before array getters/iterators run. Leave invalid raw values for
  // native validation, including empty strings and non-string JavaScript calls.
  const root = typeof indexPath === "string" && indexPath.length > 0 && !/[\0\uD800-\uDFFF]/u.test(indexPath)
    ? resolve(indexPath) : indexPath;
  let handle: unknown;
  try {
    handle = await callAsync(indexPath, () => PersistentBridge.recoverPersistentWriterRaw(root, [...inputs]));
  } catch (error) {
    if (error instanceof OkfError && error.path === root) {
      throw new OkfError(error.code, indexPath, { field: error.field, cause: error.cause });
    }
    throw error;
  }
  return writerFacade(indexPath, handle);
}

/** Explicitly initialize an empty index. Never open or replace an existing one. */
export function createPersistentIndex(indexPath: string): Promise<OkfPersistentWriter> {
  return openWriter(indexPath, true);
}

export function openPersistentWriter(indexPath: string): Promise<OkfPersistentWriter> {
  return openWriter(indexPath, false);
}

async function openWriter(indexPath: string, create: boolean): Promise<OkfPersistentWriter> {
  const handle = await callAsync(indexPath, () => PersistentBridge.openPersistentWriterRaw(indexPath, create));
  return writerFacade(indexPath, handle);
}

function writerFacade(indexPath: string, handle: unknown): OkfPersistentWriter {
  const submissions = new Submissions(indexPath);
  return {
    applyBatch(ops) {
      return submissions.submit(() => snapshotOperations(ops), async (snapshot) =>
        await callAsync(indexPath, () => PersistentBridge.applyPersistentBatchRaw(handle, snapshot)) as OkfPersistentCommit);
    },
    rebuild(inputs) {
      return submissions.submit(() => snapshotInputs(inputs), async (snapshot) =>
        await callAsync(indexPath, () => PersistentBridge.rebuildPersistentWriterRaw(handle, snapshot)) as OkfPersistentRebuild);
    },
    reclaimRetired() {
      return submissions.submit(() => undefined, async () =>
        await callAsync(indexPath, () => PersistentBridge.reclaimPersistentRetiredRaw(handle)) as OkfPersistentReclaim);
    },
    close() {
      return submissions.close(() => callAsync(indexPath, () => PersistentBridge.closePersistentWriterRaw(handle)));
    },
  };
}

export async function openPersistentReader(indexPath: string): Promise<OkfPersistentReader> {
  const handle = await callAsync(indexPath, () => PersistentBridge.openPersistentReaderRaw(indexPath));
  const submissions = new Submissions(indexPath);
  return {
    search(text, options) {
      submissions.assertOpen();
      const nativeOptions = sanitizeSearchOptions(options);
      if (!text.trim() || nativeOptions.limit === 0) return [];
      return call(indexPath, () => PersistentBridge.searchPersistentRaw(handle, text.trim(), nativeOptions))
        .map(copySearchHit);
    },
    refresh() {
      return submissions.submit(() => undefined, () =>
        callAsync(indexPath, () => PersistentBridge.refreshPersistentReaderRaw(handle)));
    },
    lookup(documentId) {
      submissions.assertOpen();
      return call(indexPath, () => PersistentBridge.lookupPersistentRaw(handle, documentId)) as OkfPersistentInventoryEntry | null;
    },
    listInventory(options) {
      submissions.assertOpen();
      const { limit, cursor } = options;
      if (!Number.isInteger(limit) || limit < 1 || limit > 1000) {
        throw new TypeError("Inventory limit must be an integer from 1 to 1000");
      }
      if (cursor !== undefined && typeof cursor !== "string") {
        throw new TypeError("Inventory cursor must be a string");
      }
      return call(indexPath, () => PersistentBridge.inventoryPersistentRaw(handle, limit, cursor)) as OkfPersistentInventoryPage;
    },
    stats() {
      submissions.assertOpen();
      const stats = call(indexPath, () => PersistentBridge.statsPersistentRaw(handle)) as {
        logical: LogicalIndexStats;
        storage: OkfPersistentStats["storage"];
      };
      return Object.freeze({
        logical: copyLogicalIndexStats(stats.logical),
        storage: Object.freeze({ ...stats.storage }),
      });
    },
    close() {
      return submissions.close(() => callAsync(indexPath, () => PersistentBridge.closePersistentReaderRaw(handle)));
    },
  };
}
