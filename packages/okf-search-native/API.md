# Native search API reference

Start with the [README](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/README.md) for installation and a first search.
This reference covers the package-root API unless a section says otherwise.

## Search

`search(query, options?)` trims and tokenizes the query. Queries with no terms
return `[]`. Matching is case-insensitive for searchable text fields.

| Option | Default | Behavior |
| --- | --- | --- |
| `limit` | `10` | Maximum number of returned documents. Must be a finite, non-negative integer; `0` returns `[]`. |
| `snippetLength` | `240` | Maximum section-text window in UTF-16 code units (like JavaScript `String.length`). Must be a positive safe integer; ellipsis overhead is excluded. |
| `match` | `"any"` | `"any"` requires at least one term to match. `"all"` requires all terms left after removing common words to match within the same section, across any of the selected fields. |
| `fields` | All eight fields | Search `resource`, `title`, `heading`, `description`, `tags`, `type`, `sources`, and `body`. The array must be non-empty; duplicates are ignored. |
| `boost` | See below | Adjust how much a field contributes to the score. Base values must be finite and between `0.1` and `10`, inclusive. |
| `fuzzy` | `false` | `true` uses ratio `0.2`; a number may be any finite value from `0` to `1`. |
| `where` | No filters | Filter by metadata, staleness, or conformance. Multiple filter properties are combined. |
| `asOf` | Current time | The `Date` used to evaluate `where.stale`. |

### Query matching

Search skips common words such as `the` and `of`. If every word would be
skipped, search uses the original query terms instead. Matching does not strip
accents or reduce words to a common root.

The last term after skipping common words also matches exact prefixes if it
has at least three Unicode code points. For example, `"rollback proce the"`
can match a section containing `rollback procedure`, even with `fuzzy: false`.

Fuzzy search allows edits within whole words, not prefixes. With `fuzzy: true`,
terms of 3 to 9 code points allow one edit and longer terms allow two. For a
positive numeric `fuzzy` value, multiply the term length by that value, round
down, and use at least one but no more than two edits. Terms shorter than three
code points must match exactly. Swapping two adjacent code points counts as one
edit. Setting `fuzzy` to `false` or `0` turns off edits, not exact-prefix
matching.

### Field boosts

A custom `boost` replaces a field's base value. The effective boost is the
base value times the multiplier below.

| Field | Base default | Multiplier | Effective default |
| --- | ---: | ---: | ---: |
| resource | 6 | 0.50 | 3 |
| title | 5 | 1.00 | 5 |
| heading | 4 | 1.25 | 5 |
| description | 3 | 1.25 | 3.75 |
| tags | 2 | 0.50 | 1 |
| type | 1.5 | 1.00 | 1.5 |
| sources | 1 | 0.50 | 0.5 |
| body | 1 | 2.00 | 2 |

For example, `boost: { description: 4 }` gives an effective description boost
of `5`.

### Filters

`where` supports `types`, `tagsAny`, `bundlesAny`, `statuses`, `trustTiers`,
`stale`, and `conformance`. `statuses` accepts `draft`, `stable`, or `deprecated`;
`trustTiers` accepts `unverified`, `machine-confirmed`, or `human-reviewed`; and
`conformance` accepts `strict` or `degraded`.

The examples below assume an `index` created with `openOkf` or `createOkfSearch`:

```js
const filteredHits = index.search("memory safety", {
  limit: 5,
  match: "all",
  fields: ["title", "heading", "body"],
  where: {
    types: ["note"],
    stale: false,
    conformance: ["strict"],
  },
  asOf: new Date("2026-08-24T12:00:00Z"),
});
console.log(filteredHits.map(({ path, snippet }) => ({ path, snippet })));
```

Type, tag, status, trust-tier, and conformance values are exact and
case-sensitive. Values within one filter array are alternatives (OR); filter
properties are combined with AND. Empty filter arrays impose no restriction,
except `bundlesAny`. Filters restrict results without changing their scores.

#### Bundle filter details

`where: { bundlesAny: ["runbooks", "decisions"] }` matches documents whose ID
begins with `runbooks/` or `decisions/`. For raw Markdown, the ID comes from the
normalized path without `.md`: `runbooks/deploy/rollback.md` belongs to
`runbooks`. An ID without a slash has no bundle. The prepared API uses the
supplied `documentId`, not `path` or any Markdown metadata.

Each selector is one nonempty Unicode string without `/` or NUL. Matching is
case-sensitive and literal. Unknown selectors contribute no matches, and
`bundlesAny: []` returns no hits. Omit the option for unscoped search.
The filter runs before result ranking and limits. Scores use the whole index,
not just selected bundles. Existing persistent indexes and snapshots support
this filter without a format change or rebuild.

#### Staleness filter details

`stale: true` selects classified documents whose `staleAfter` is at or before
`asOf`. `stale: false` selects classified documents that are not stale at
`asOf`; a classified document without a stale deadline matches this branch.
Unclassified degraded documents match neither staleness branch.

### Snippets

Snippets use the original query, including common words skipped by search.
`snippet` shows unhighlighted text from the matching section, near the first
match in the body. For example, a fuzzy query for `spectrogaph` can show
`spectrograph` as written in the source. The default window is 240 UTF-16 code
units, including up to 80 before the match. Ellipses do not count toward the
limit.

If `body` is excluded from `fields`, or no body text matches, the snippet comes
from the beginning of the section.

A snippet need not contain every query term, even with `match: "all"`. Very
short `snippetLength` values can omit the matching word because the excerpt
includes preceding context.

### Results

Search returns `OkfSearchHit[]`, with at most one hit per document. Each hit
represents the highest-ranked matching section and has this shape:

```ts
{
  documentId: string;
  title: string;
  sectionId: string;
  score: number;
  conformance: "strict" | "degraded";
  matchedFields: OkfSearchField[];
  headingPath: string;
  path: string;
  startLine: number;
  endLine: number;
  snippet: string;
}
```

`matchedFields` lists fields with matching text in the order you requested
them, using the original query including common words skipped by search. It
can omit a field that retrieved the hit or list one that did not. It can be
empty and does not explain the score. Use `path`, `headingPath`, `startLine`,
and `endLine` to locate the section in the source.

## Update and reuse the handle

Use the same handle for repeated searches and updates:

```js
const result = index.ingest({
  path: "notes/new.md",
  markdown: "---\ntype: note\n---\nNew material.\n",
});

if (result.conformance === "strict") {
  console.log(result.document.id);
} else {
  console.warn(result.documentId, result.path, result.diagnostics);
}

const removed = index.remove("notes/new.md");
console.log(removed); // true when the document was present
```

`ingest` adds or replaces one document after successful preparation. A strict
result is `{ conformance: "strict", document }`; a degraded result is
`{ conformance: "degraded", documentId, path, diagnostics }`. Both operations
use a relative POSIX path ending in lowercase `.md`. `remove` returns a boolean
and normalizes its path the same way.

### Path normalization and rejection rules

Paths are logical identities, not filesystem lookups. The normalizer:

- removes internal empty and exact `.` segments;
- preserves case and literal backslashes;
- rejects empty or dot-only paths, POSIX absolute paths, drive-prefixed or
  UNC-looking paths, every exact `..` segment, and trailing `/` or `/.`;
- requires the final component to end in lowercase `.md` and not be exactly
  `index.md` or `log.md`;
- removes `.md` from the normalized path to form the document ID.

These checks happen before Markdown parsing or index mutation. The normalized
path is used for document and record IDs, stored/search-hit paths, replacement
lookup, and later parse diagnostics. Metadata and body-link values are inert;
for example, `resource: ../target` is accepted as data.


The index never writes source files or watches the directory. `remove` changes
only the current handle. Without a cache path, `openOkf` keeps the index in
memory and creates no cache artifacts; call it again to pick up source
filesystem changes. A preparation failure in `ingest` leaves an existing
document unchanged, so a corrected replacement can be retried on the same
usable handle.

## Shared persistent index

Use a persistent index when one process maintains a corpus and other processes
search it independently. This is opt-in and separate from `openOkf`, `cachePath`,
and `save`. A persistent index is a directory, not a snapshot file. There is no
persistent prepared-document adapter.

```js
import {
  createPersistentIndex, openPersistentWriter, openPersistentReader,
} from "okf-search-native";

// First initialization only, creates an empty index and never replaces one.
const writer = await createPersistentIndex("./.cache/live-index");
// On later starts instead: await openPersistentWriter("./.cache/live-index");
const readerA = await openPersistentReader("./.cache/live-index");
const readerB = await openPersistentReader("./.cache/live-index");
try {
  const commit = await writer.applyBatch([{
    type: "upsert",
    input: { path: "notes/one.md", markdown: "---\ntype: note\n---\nMemory safety.\n" },
  }]);
  if (commit.refreshError) console.warn(commit.refreshError);
  await readerA.refresh();
  console.log(readerA.search("memory"));
  // readerB still has its previous complete view until its own refresh.
} finally {
  await Promise.all([readerA.close(), readerB.close()]);
  await writer.close();
}
```

### Open and lifetime

The create/open factories take `indexPath: string` and return a promise. It is a
filesystem directory path, with no options object, source directory, hidden
Markdown scan, or fallback rebuild. Relative paths resolve at open time; later
working-directory changes do not redirect refresh. Document paths inside batches
remain logical relative `.md` identities with the normalization rules above.

`createPersistentIndex` explicitly creates an empty index. Both open functions
require an existing compatible index; they never initialize a missing one.
There is one writer across processes. A second writer rejects with
`ERR_OKF_CACHE_BUSY`; readers need no live writer and do not take its exclusive
lock. Each reader owns a pinned committed view and a shared filesystem lease.
Search, lookup, inventory and logical stats all use that view. `refresh()`
installs a complete newer view; a failed refresh preserves the old usable view.
Search is synchronous and uses the same options, validation and hit shape as RAM
and snapshot handles. Opening and refreshing do not materialize a corpus-sized
JavaScript inventory or read Markdown files.

Explicitly close both kinds of handle. Writer operations execute in invocation
order, including batches, rebuilds and reclamation. Inputs are copied when
`applyBatch` or `rebuild` is called and validated before
staging; later caller mutation cannot change accepted work. `close(): Promise<void>` fences new work,
drains earlier accepted operations even after rejection, releases ownership, and
never implicitly commits. Repeated close is harmless. Operations after close
report `ERR_OKF_HANDLE_CLOSED`. Reader close also drains earlier refreshes.
Process exit releases OS-backed locks and leases; it is not a substitute for
normal close when ordering or errors matter.

### Batches and commit outcomes

```ts
writer.applyBatch(ops: readonly OkfPersistentBatchOperation[]): Promise<OkfPersistentCommit>
// Operation: { type: "upsert", input: OkfDocumentInput }
//         or { type: "remove", documentId: string }
// Commit: { opstamp: string, refreshError?: string }
```

A batch replaces whole documents or removes IDs (without `.md`), and publishes
once. Duplicate operations on an ID and conflicting ownership reject before
staging; removing another document does not authorize identity transfer in the
same batch. Raw validation uses the existing strict JavaScript string conversion,
including rejection of unpaired surrogates rather than replacement characters.
Degraded but indexable input is accepted, as in RAM mode.

- **Rejected before publication:** no part of the batch is visible. Validation
  rejection leaves the writer usable. A staging failure invalidates it and
  reports `ERR_OKF_WRITER_UNUSABLE`; close and reopen rather than retrying it.
- **Confirmed commit:** resolves with a lossless decimal-string `opstamp`.
  Compare using `BigInt`, not `Number`. `refreshError` means publication succeeded
  but the writer's own view refresh failed. It is a health warning, not a rejected
  or unapplied batch. Close/reopen the writer; independent readers may refresh.
- **Uncertain commit:** rejects with `ERR_OKF_COMMIT_UNCERTAIN`. Close/reopen and
  reconcile touched IDs and fingerprints before retrying; do not assume rollback.

`OkfPersistentError` and its separate `OkfPersistentErrorCode` expose
`ERR_OKF_COMMIT_UNCERTAIN`, `ERR_OKF_WRITER_UNUSABLE`,
`ERR_OKF_HANDLE_CLOSED` and `ERR_OKF_REBUILD_REQUIRED`. Existing `OkfErrorCode`
and snapshot storage unions are unchanged. Other persistent failures reuse
`OkfError`: `ERR_OKF_READ` for missing/unreadable opens,
`ERR_OKF_CACHE_INVALID` for invalid cursor or ownership,
`ERR_OKF_CACHE_BUSY` for writer contention, `ERR_OKF_WRITE` for write I/O,
and `ERR_OKF_FIELD` or `ERR_OKF_PARSE` for raw input. Detected incompatible or
corrupt published live state reports `ERR_OKF_REBUILD_REQUIRED` with an explicit
recovery action. Missing initialization, permissions and contention are not
rebuild-required errors. Opening does not perform a full integrity scan or
silently rebuild. Invalid search options remain `TypeError`.

### Replace, recover and reclaim

```ts
writer.rebuild(inputs: readonly OkfDocumentInput[]): Promise<OkfPersistentRebuild>
// Rebuild: { opstamp: string, retirementError?: string }
writer.reclaimRetired(): Promise<OkfPersistentReclaim>
// Reclaim: { removed: number, retained: number }
rebuildPersistentIndex(indexPath: string, inputs: readonly OkfDocumentInput[]): Promise<OkfPersistentWriter>
```

`rebuild` replaces the entire corpus with consumer-supplied source documents;
`[]` publishes an empty corpus. The consumer owns those sources and decides
when replacement is needed. There is no watcher, source-directory scan or
automatic repair. Writes queued before rebuild complete first but are not
merged into its replacement; writes queued afterward target the replacement.
Close fences new operations and drains accepted work in the same order.

A known failure before publication leaves the old target published. Once
publication is confirmed, rebuild resolves with a decimal-string `opstamp`.
`retirementError` means the replacement is published but retiring the old target
needs attention. Do not replay the rebuild as an unapplied operation. Old
readers keep search, lookup, inventory, logical stats and cursors on their
pinned view until a successful refresh; refresh invalidates their old cursors.
Failed refresh preserves their old usable view.

`rebuildPersistentIndex` is the explicit remedy when a writer cannot open a
published but malformed, incompatible or corrupt root. Close any writer first.
It requires an existing `CURRENT` entry, replaces from supplied sources without
reading the broken target's contents, and returns the new open writer. It does
not search old directories for a candidate. A directory at `CURRENT` is an
`ERR_OKF_CACHE_INVALID` obstruction: inspect it, then move or remove it before
opening or recovering. Recovery rejects it before building a candidate.
Unpublished candidate corruption reports `ERR_OKF_WRITE`; it does not imply the
published index needs recovery. For a missing index use
`createPersistentIndex`, not recovery. Reader open never initializes, repairs or
mutates an index. Recovery does not change portable snapshots or their APIs.

After a local process interruption, restart by opening the writer and inspecting
the published inventory. If rebuild or batch outcome is uncertain
(`ERR_OKF_COMMIT_UNCERTAIN`), stop using that writer, close/reopen, inspect
`CURRENT` and reconcile inventory IDs/fingerprints against intended sources
before an explicit retry. Never silently replay or assume rollback. If ordinary
open reports `ERR_OKF_REBUILD_REQUIRED`, explicitly recover from sources instead.

Reclamation is explicit and runs under writer ownership. It removes only
non-current directories with no active lease, including abandoned builds.
`removed` counts removed directories; `retained` counts directories kept because
a reader still leases them or a platform/filesystem error prevented deletion.
Busy readers are not a failed publication. Refresh or close old readers in
every process, resolve filesystem errors, then explicitly call `reclaimRetired`
again. Opening or refreshing does not schedule a cleanup retry. The current
published directory is never reclaimed.

### Inventory, fingerprints and statistics

```ts
reader.lookup(documentId: string): OkfPersistentInventoryEntry | null
reader.listInventory(options: { limit: number; cursor?: string }): OkfPersistentInventoryPage
reader.stats(): OkfPersistentStats
reader.refresh(): Promise<void>
// Entry: { documentId: string, path: string, fingerprint: string }
// Page: { entries: readonly OkfPersistentInventoryEntry[], nextCursor?: string }
// Stats: { logical: OkfLogicalIndexStats,
//          storage: { kind: "persistent-index-files", sizeInBytes: number } }
```

Fingerprints are `sha256:<lowercase hex>`, SHA-256 of the exact accepted raw
Markdown encoded as UTF-8 before preparation. Whitespace, line endings and
Unicode normalization differences matter. The `sha256` prefix identifies the
algorithm, not a hash of prepared sections. Inventory markers and search rows
publish together, so lookup, paging and logical stats cannot observe a mixed
commit. Missing IDs return `null`.

`limit` must be an integer from 1 through 1000. Pass `nextCursor` unchanged to
continue; absence means exhausted. Order is unspecified, not sorted by document
ID. Cursors belong to one installed view, not a portable offset: independent
opens, foreign indexes and any refresh (even unchanged) reject earlier cursors.
Finish a traversal before refresh or restart it afterward. Pages retain bounded
results rather than collecting the entire inventory in Node.

Logical stats have the same document counts and metadata families as RAM stats
and stay pinned until refresh. Persistent `sizeInBytes` samples logical file
lengths of still-linked committed Tantivy segment components for that installed
view, including its delete generation. It excludes staged segments, segments
outside that view, retired/replaced directories, `meta.json`, managed-file metadata,
locks, `FORMAT`, `LEASE`, `CURRENT` and other index-root control files. This is
not allocated disk space, mapped bytes, or reader memory. The sample is installed
at open/refresh; stats does not synchronously walk the filesystem. Concurrent
unlink can make old mapped components absent from that sample even while the
pinned reader remains searchable. Other I/O failures reject open/refresh rather
than installing a partial view. This is best-effort file accounting, not an
atomic measurement of disk usage.

Use supported local filesystems. Process-crash recovery does not establish
power-loss durability or network-filesystem safety. Do not edit index internals,
copy a changing directory as a backup, or delete lock/lease files under live
handles. Stop/restart guarantees cover local process interruption, not power
loss or network filesystems. Rebuild and reclamation do not change the RAM,
`/prepared` or portable snapshot contracts.

## Persistence

The following snapshot persistence is opt-in. Use `cachePath` when opening a directory and
`save(path)` when publishing a handle snapshot. These are filesystem paths;
document `path` values remain logical identities.

### Open with a cache

```js
import { openOkf } from "okf-search-native";

const cachePath = "./.cache/knowledge.okf";
const index = await openOkf("./knowledge", { cachePath });
```

`openOkf(root, options?)` accepts:

```ts
interface OkfOpenOptions {
  readonly cachePath?: string;
}
```

- **Cache hit:** an existing cache is loaded directly. The source `root` is not
  accessed and need not exist. Results use the paths and content saved in the
  cache, even if the source files have changed.
- **Cache miss:** only a genuinely missing destination counts as a miss. Parent
  directories are created, the collection is built from `root`, and the
  complete cache is published before `openOkf` resolves.
- **Reject:** existing directories, dangling links, corrupt or incompatible
  files, and other read failures reject instead of triggering a hidden rebuild.
- **Compatibility:** unsupported cache formats or versions report
  `ERR_OKF_CACHE_INCOMPATIBLE`. Damaged contents report `ERR_OKF_CACHE_INVALID`.

A missing-cache open takes the same sibling writer lock as `save`. If another
writer holds that destination claim, it rejects with `ERR_OKF_CACHE_BUSY` rather
than waiting.

### Save a handle snapshot

`OkfSearch.save(path): Promise<void>` is available on package-root handles from
both `openOkf` and `createOkfSearch`. The prepared `NativeOkfSearch` handle
exported from `okf-search-native/prepared` exposes the same method.

```js
import { createOkfSearch } from "okf-search-native";

const index = createOkfSearch([
  { path: "notes/one.md", markdown: "---\ntype: note\n---\nOne.\n" },
]);

index.ingest({
  path: "notes/new.md",
  markdown: "---\ntype: note\n---\nNew material.\n",
});
await index.save("./.cache/notes.okf");
```

- `save` takes a snapshot when called. Later changes need another save.
- `await save(path)` waits until the cache file has been replaced.
- Only one save can write a path at a time; others fail with
  `ERR_OKF_CACHE_BUSY`. Separate indexes are not merged.
- If saving fails, the old cache and a healthy index remain usable.

### Cache files and safety

The cache is one file. On a local filesystem, readers see the complete old or
new file—never a partly written one. This does not guarantee recovery after
power loss or safe writes on network filesystems.

Saving also creates files beside the cache:

- `.<basename>.okf-lock` prevents simultaneous writes. Leave it in place;
  loading or copying the cache does not require it.
- Temporary files are normally removed. If the process is killed, they may
  need manual cleanup.

## Validation and failures

`validateOkfDocument` returns diagnostics without changing an index:

```js
import { validateOkfDocument } from "okf-search-native";

const input = {
  path: "draft.md",
  markdown: "---\ntype: note\nstatus: not-a-status\n---\nDraft\n",
};
const validation = validateOkfDocument(input);

for (const diagnostic of validation.errors) {
  console.error(
    `${diagnostic.code} ${diagnostic.path}` +
      (diagnostic.field ? ` (${diagnostic.field})` : "") +
      `: ${diagnostic.message}`,
  );
}

if (validation.isIndexable) {
  index.ingest(input);
}
```

The exported [`OkfValidationResult`](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/src/types.ts#L105-L120)
discriminates these outcomes; each error uses the exported
[`OkfDiagnostic`](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/src/types.ts#L98-L103) type.

- Strict input returns `isValid: true`, `isIndexable: true`, and no errors.
- Degraded input returns `isValid: false`, `isIndexable: true`, and diagnostics;
  it remains searchable.
- Fatal path, parsing, Markdown, or required `type` problems return
  `isIndexable: false` and must be fixed before indexing.

See the [OKF v0.2 specification](https://github.com/GoogleCloudPlatform/open-knowledge-format/blob/ad30107c31c06aec8a7d5636e0d1058118604e6f/SPEC.md)
for the document format and field semantics.

Expected preparation failures from `createOkfSearch` or `ingest` throw
`OkfError`. A failed constructor returns no handle; a failed preparation during
`ingest` leaves the handle usable:

```js
import { OkfError } from "okf-search-native";

try {
  index.ingest({ path: "broken.md", markdown: "not frontmatter" });
} catch (error) {
  if (
    error instanceof OkfError &&
    (error.code === "ERR_OKF_PARSE" || error.code === "ERR_OKF_FIELD")
  ) {
    console.error({
      code: error.code,
      path: error.path,
      field: error.field,
      message: error.message,
    });
    // Correct the Markdown or field and call index.ingest(...) again.
  } else {
    throw error;
  }
}
```

### Error codes

| Code | Meaning |
| --- | --- |
| `ERR_OKF_READ` | A source or cache path could not be read, or an existing cache destination is not a regular file. |
| `ERR_OKF_PARSE` | Markdown or document preparation failed. |
| `ERR_OKF_FIELD` | An input field or cache path is invalid. |
| `ERR_OKF_CACHE_INVALID` | Cache contents are damaged or fail cache-internal validation. |
| `ERR_OKF_CACHE_INCOMPATIBLE` | The cache format or compatibility revisions are unsupported. |
| `ERR_OKF_WRITE` | Cache publication or another cache filesystem write failed. |
| `ERR_OKF_CACHE_BUSY` | Another writer holds the destination lock. |
| `ERR_OKF_INDEX_UNUSABLE` | A native mutation failed; rebuild the handle. |
| `ERR_OKF_UNSUPPORTED` | The requested operation is not supported by this backend. |

Filesystem failures report the relevant path and, when available, a `cause`.
Cache I/O, format, and lock failures report the supplied cache destination in
`path`. Invalid cache paths use `ERR_OKF_FIELD` with `field: "cachePath"` for
`openOkf` and `field: "path"` for `save`. Invalid search options are
`TypeError`, not `OkfError`; for example, `search("x", { limit: -1 })` reports
that `options.limit` must be a finite non-negative integer. If a native
mutation failure makes a handle unusable, subsequent calls report
`ERR_OKF_INDEX_UNUSABLE`; rebuild the handle from the source documents.

## Inspect the collection

```js
console.log(index.listTypes());
console.log(index.listDegradedDocuments());
console.log(index.indexStats());
```

`listTypes()` returns sorted type names. `listDegradedDocuments()` returns
sorted `{ documentId, path, diagnostics }` entries. `indexStats()` returns a
detached, recursively frozen snapshot from a package-root handle:

### Full `OkfIndexStats` return shape

```ts
{
  logical: {
    documents: {
      total: number;
      strict: number;
      degraded: number;
    };
    types: readonly {
      type: string;
      documentCount: number;
    }[];
    statuses: {
      draft: number;
      stable: number;
      deprecated: number;
      unclassified: number;
    };
    trustTiers: {
      unverified: number;
      machineConfirmed: number;
      humanReviewed: number;
      unclassified: number;
    };
  };
  storage: {
    kind: "in-memory-index-files";
    sizeInBytes: number;
  };
}
```


Logical values count documents, not sections, and change only after a
successful `ingest` or `remove`. `types` preserves case and is sorted by type.
Missing effective status or trust-tier metadata counts as `unclassified`.
`sizeInBytes` samples the handle's Tantivy `RamDirectory`; it excludes other
process memory and can change without a logical change.

## Advanced: prepared API

Use the prepared API when your application already has `PreparedDocument`
values and wants to pass them directly to the native backend:

```js
import { NativeOkfSearch } from "okf-search-native/prepared";

// These values come from your existing preparation pipeline.
const index = NativeOkfSearch.fromPrepared(preparedDocuments);
const hits = index.search("memory", { limit: 10, fields: ["body"] });
index.ingestPrepared(preparedDocument); // replaces that document's sections
index.removeDocument("docs/old"); // takes a document ID, not a path
```

`PreparedDocument` contains document-wide metadata once. Each
`PreparedSection` contains its ID, heading path, text, and line bounds. The
complete DTO declarations are published in [`native.d.cts`](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/native.d.cts) and
are exported from `okf-search-native/prepared`, not from the package root.
`ingestPrepared` returns `void`; `removeDocument` returns whether the document
ID was present. The prepared API's `indexStats()` has the same shape above but
returns a mutable N-API DTO; the package-root adapter returns the frozen copy.

## Backend differences

The native backend uses Tantivy, so its ranking, scores, snippets, and fuzzy
candidates can differ from `okf-minisearch`. Browser use is not supported.
`autoSuggest` is also unsupported and the package-root handle throws an
`OkfError` with code `ERR_OKF_UNSUPPORTED`.

## Requirements and tested platforms

Linux x64 and macOS x64/arm64 are fully supported.
All targets require Node.js `>=22.19.0` and use Node-API 8.

| Platform | Native artifact |
| --- | --- |
| macOS x64 | `okf-search-native.darwin-x64.node` |
| macOS arm64 | `okf-search-native.darwin-arm64.node` |
| Linux x64 (glibc >= 2.17) | `okf-search-native.linux-x64-gnu.node` |

Linux musl/Alpine, Linux arm64, Windows, Bun, Deno, browsers, and other
Node versions are not covered by this matrix.

