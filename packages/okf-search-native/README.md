# `okf-search-native`

Search [Open Knowledge Format (OKF)](https://github.com/GoogleCloudPlatform/open-knowledge-format)
Markdown collections at native speed from Node.js, powered by Rust and Tantivy.
Get the best matching section from each document, with its source path, line
numbers, and snippet.

## Install

```sh
npm install okf-search-native
```

## Search a collection

Given a directory of OKF Markdown files at `./knowledge`:

```js
import { openOkf } from "okf-search-native";

const index = await openOkf("./knowledge");
const hits = index.search("rollback deployment");

for (const hit of hits) {
  console.log(hit.path, hit.headingPath, hit.snippet);
}
```

To try this with one document, save the following as
`knowledge/runbooks/deployment.md` before running the example:

```markdown
---
type: runbook
---
# Deployment

## Rollback

To rollback a deployment, restore the previous release and check service health.
```

The result points to the rollback section (selected fields shown):

```js
{
  path: "runbooks/deployment.md",
  headingPath: "Deployment > Rollback",
  startLine: 6,
  endLine: 8,
  snippet: "To rollback a deployment, restore the previous release and check service health."
}
```

Use the path and line numbers to open the source, and the heading and snippet
to display a preview. Results contain at most one hit per document, ordered by
relevance. See the [complete result shape](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#results).

## Open and reuse an index

Without options, `openOkf` reads and indexes the collection in memory. The
handle does not watch files or write source files. Without a cache, call
`openOkf` again to pick up source filesystem changes.

To reuse a native snapshot across processes, pass a filesystem `cachePath`:

```js
import { openOkf } from "okf-search-native";

const cachePath = "./.cache/knowledge.okf";
const index = await openOkf("./knowledge", { cachePath });

index.ingest({
  path: "runbooks/new.md",
  markdown: "---\ntype: runbook\n---\nNew material.\n",
});
await index.save(cachePath);
```

- **First open:** a missing cache is built from `root`; parent directories are
  created, and the complete cache is published before `openOkf` resolves.
- **Later open:** an existing cache is loaded without reading or requiring
  `root`; saved document paths stay unchanged.
- **Failures:** an existing directory, dangling link, unreadable, corrupt, or
  incompatible cache destination rejects instead of silently rebuilding from
  `root`. Damaged contents report `ERR_OKF_CACHE_INVALID`; unsupported cache
  metadata reports `ERR_OKF_CACHE_INCOMPATIBLE`.
- **No cache:** without `cachePath`, the handle stays in memory and creates no
  cache artifacts. `cachePath` is a cache-file path, not a Markdown identity.

`openOkf` recursively reads lowercase `.md` files, excluding files named exactly
`index.md` or `log.md`. See the [persistence contract](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#persistence)
for writer exclusion, snapshot timing, and filesystem caveats.

## Already have Markdown strings?

Use `createOkfSearch` instead of reading a directory. It builds the same kind
of handle synchronously:

```js
import { createOkfSearch } from "okf-search-native";

const index = createOkfSearch([{
  path: "runbooks/deployment.md",
  markdown: "---\ntype: runbook\n---\nTo rollback a deployment, restore the previous release.\n",
}]);

const hits = index.search("rollback deployment");
```

## Refine a search

Require all query terms and restrict results to runbooks:

```js
index.search("rollback deployment", {
  match: "all",
  where: { types: ["runbook"] },
});
```

Enable typo tolerance:

```js
index.search("deploymnt", { fuzzy: true });
```

By default, searches return up to ten documents, match any query term across
all searchable fields, and disable fuzzy matching. The final term still
matches prefixes when it has at least three characters: `"deploy"` can match
`"deployment"`, even with `fuzzy: false`.

Use `limit` to change the result count and `fields` to restrict where terms
match. Filters also support tags, status, trust tier, staleness, and conformance.
See [search options and defaults](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#search)
for field boosts, filter combinations, and detailed matching rules.

## Update the in-memory index

`ingest` adds a document or replaces the document with the same path. `remove`
returns whether the document was present. Neither operation changes files:

```js
index.ingest({
  path: "runbooks/restart.md",
  markdown: "---\ntype: runbook\n---\nRestart the service after draining active requests.\n",
});

index.remove("runbooks/restart.md");
```

Use relative `.md` paths, such as `runbooks/restart.md`. If preparation of a
replacement fails, the existing document remains searchable.
See [update results and path rules](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#update-and-reuse-the-handle).

## Save a snapshot

`save(path)` explicitly writes the current handle state. It is available on
handles from both `openOkf` and `createOkfSearch`:

```js
import { createOkfSearch } from "okf-search-native";

const index = createOkfSearch([
  { path: "notes/one.md", markdown: "---\ntype: note\n---\nOne.\n" },
]);

await index.save("./.cache/notes.okf");
```

`save` captures one consistent snapshot before returning its promise and
resolves after atomic publication. Mutations made after capture require another
save. Concurrent writers to one destination reject with
`ERR_OKF_CACHE_BUSY`; independent handles are not merged. A failed save does
not replace a previous complete cache or poison a healthy handle. See the
[full persistence contract](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#persistence)
for locking, reader visibility, and filesystem caveats.

## One writer, independent readers

For a live corpus shared across Node processes, use a persistent index directory
instead of loading a snapshot into each process. Initialization is explicit and
empty; opening never scans Markdown or silently rebuilds an index:

```js
import {
  createPersistentIndex, openPersistentWriter, openPersistentReader,
} from "okf-search-native";

const indexPath = "./.cache/live-index";
const writer = await createPersistentIndex(indexPath); // first initialization
// On later starts: const writer = await openPersistentWriter(indexPath);
const readerA = await openPersistentReader(indexPath);
const readerB = await openPersistentReader(indexPath); // may be another process
try {
  const commit = await writer.applyBatch([{
    type: "upsert",
    input: { path: "notes/one.md", markdown: "---\ntype: note\n---\nMemory safety.\n" },
  }]);
  if (commit.refreshError) console.warn(commit.refreshError);
  await readerA.refresh();
  console.log(readerA.search("memory safety"));
  // readerB remains on its old view until it refreshes independently.
} finally {
  await Promise.all([readerA.close(), readerB.close()]);
  await writer.close();
}
```

There is one writer per index across processes, but readers also work with no
writer running. Search is synchronous and uses the same options as RAM mode.
Readers pin one complete committed view across search, inventory and logical
stats until explicit refresh. `lookup(id)` returns its path and exact-source
`sha256` fingerprint; `listInventory({ limit: 100 })` pages through entries without
building a corpus-sized JavaScript inventory. Cursors cannot cross refreshes.

A resolved batch is committed, even when it includes `refreshError`; do not
retry it as an unapplied write. `ERR_OKF_COMMIT_UNCERTAIN` requires reopening and
reconciling touched documents first. Close drains earlier accepted operations,
never implicitly commits, and rejects new work. Always close handles explicitly.
`indexPath` is a filesystem directory, separate from snapshot `cachePath` and
logical Markdown paths. Existing `openOkf`, `save` and `/prepared` behavior stays
unchanged. See the [persistent API](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#shared-persistent-index)
for commit states, lifetime, errors, byte accounting and local-filesystem limits.

### Replace or recover the live corpus

Supply the complete replacement from sources you own. The library does not
watch files, scan a source directory or choose when to rebuild:

```js
const rebuilt = await writer.rebuild([
  { path: "notes/one.md", markdown: "---\ntype: note\n---\nUpdated memory safety.\n" },
]);
if (rebuilt.retirementError) console.warn(rebuilt.retirementError);
await readerA.refresh(); // other readers keep their old complete view
const cleanup = await writer.reclaimRetired();
// If cleanup.retained > 0, refresh/close old readers in every process,
// fix any filesystem errors, then explicitly retry reclaimRetired().
```

Rebuild replaces, rather than merges, the corpus. Earlier queued writes complete
first; later queued writes use the replacement. `close()` drains accepted work
and rejects new work. Before publication, a known rebuild failure leaves the old
target live. A resolved rebuild is published even with `retirementError`; do not
retry it as unapplied. Reclamation never removes the current directory or one
leased by an old reader. Retained directories are safe to leave and retry later.

On restart after a local process interruption, reopen the writer and inspect
inventory. For `ERR_OKF_COMMIT_UNCERTAIN`, stop using the writer, close/reopen and
inspect `CURRENT` plus inventory IDs/fingerprints before explicitly retrying.
Never assume rollback or silently replay. If an incompatible or corrupt published
root reports `ERR_OKF_REBUILD_REQUIRED`, close the writer if present, then recover:

```js
import { rebuildPersistentIndex } from "okf-search-native";

// sourceInputs is the complete raw Markdown corpus supplied by your application.
const recovered = await rebuildPersistentIndex(indexPath, sourceInputs);
try {
  // recovered is an open writer; readers refresh independently.
  console.log(await recovered.reclaimRetired());
} finally {
  await recovered.close();
}
```

Recovery requires an existing `CURRENT` entry, even if malformed, and does not
read the broken target's contents or search old indexes. If `CURRENT` is a
directory, inspect it and move or remove that obstruction before opening or
recovering. Failed unpublished builds report `ERR_OKF_WRITE`, not live-index
corruption. A missing index uses
`createPersistentIndex`. Reader open never mutates or repairs an index. These
guarantees cover local process interruption, not power loss or network
filesystems. RAM, `/prepared` and portable snapshot behavior stays unchanged.

## Check documents and handle failures

Documents with valid OKF metadata are **strict**. Some metadata problems make
a document **degraded**: it remains searchable, with diagnostics explaining
what needs repair. Fatal problems, such as missing required `type` metadata,
prevent indexing.

Constructors and `ingest` validate automatically. To inspect diagnostics before
indexing, use `validateOkfDocument`:

```js
import { validateOkfDocument } from "okf-search-native";

const input = {
  path: "runbooks/draft.md",
  markdown: "---\ntype: runbook\nstatus: not-a-status\n---\nDraft deployment instructions.\n",
};
const validation = validateOkfDocument(input);

for (const { path, field, message } of validation.errors) {
  console.warn(path, field, message);
}

if (validation.isIndexable) {
  index.ingest(input); // Degraded documents can still be indexed.
}
```

Validation returns expected document problems as diagnostics. Indexing rejects
fatal document problems with `OkfError`; `openOkf` also rejects unreadable
files. Invalid search options throw `TypeError`. An `ERR_OKF_INDEX_UNUSABLE`
error means the handle must be rebuilt, not retried.
See [validation outcomes and error handling](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#validation-and-failures).

To inspect an existing collection:

```js
console.log(index.indexStats().logical.documents.total);
console.log(index.listTypes());
console.log(index.listDegradedDocuments());
```

## Benchmarks

### Reproduce persistent versus snapshot measurements

From a checkout, build the package and run the isolated multiprocess harness:

```sh
pnpm install --frozen-lockfile
PATH="$HOME/.cargo/bin:$PATH" RUSTUP_TOOLCHAIN=1.88.0 pnpm --filter okf-search-native build
cd packages/okf-search-native
node scripts/persistent-benchmark.mjs --documents=5000 --readers=3 --iterations=100 > /tmp/okf-persistent-benchmark.json
```

The harness creates and removes its own temporary index and snapshot. Its fixed
`okf-persistent-v1` fixture and exact corpus SHA-256 are recorded in JSON; options,
Node version and platform are included. Use identical options and builds for
comparisons. The parent never loads the corpus or native index. Setup, readers
and incremental updates use separate processes; all reader children remain live
together for each mode's memory sample. A 10-minute per-child watchdog and
30-second macOS memory-collection timeout fail stalled runs rather than emit
partial measurements.

- **Open:** first open in a fresh process, then release/GC/reopen in that same
  process. "Cold process" does not mean cold filesystem cache: setup populates
  caches and the harness never drops OS caches. API timers exclude process
  startup/imports/IPC; separate wall-to-response timers include them.
- **Query:** 50 identical untimed warm-up queries per child, then a fixed query
  rotation, with median and p95 latency plus a result-count checksum.
- **Updates:** a separate child replaces the first 100 documents (or the whole
  fixture if smaller). Persistent mode times one batch; snapshot mode times
  ingest plus save. Reader refresh is compared with snapshot release/GC/reopen.
  Writer open and close are separately labeled.
- **Storage:** snapshot-file length versus committed persistent segment-file
  bytes, with the different scopes labeled. Neither measures reader memory.
- **Memory:** Linux `/proc/PID/smaps_rollup` PSS and private clean+dirty resident
  bytes; macOS `vmmap -summary` **Physical footprint**, not PSS or RSS. Unsupported
  collectors fail rather than substitute RSS. Samples follow warm-up and forced
  JS GC, cover only simultaneous reader children, and exclude parent/setup/update
  processes. Per-child values and separately labeled totals are reported; macOS
  footprint totals are not a deduplicated physical-memory measurement.

### Measured persistent versus snapshot baseline

Persistent readers opened/refreshed faster and had lower measured footprint,
but searched slower and used more storage in this fixture. These are workload
trade-offs, not universal thresholds.

Measured at integrated release-build head
`e33ff6a6387e542c944256aa70773e07433f4bc9` on macOS 26.6.2 (Darwin 25.6.0),
arm64, Node 24.22.3, pnpm 11.22.0 and Rust/Cargo 1.88.0. The command above used
5,000 documents, three concurrent readers and 100 measured queries per reader
(after 50 warm-up queries). Fixture SHA-256:
`e2f3b20b2c29806e30eb50df37adc431a4d58230bfefe68ab7750c322481f984`.
The [complete JSON report](benchmarks/persistent-e33ff6a.json) preserves per-reader
samples, collector labels and timing metadata (SHA-256:
`cdb5d30ba22b9f4fda2029053f5e05dd035bd2ac111aaf9dcbe19f2edbe329ae`).
To reproduce this baseline, check out that exact head before building and running.

| Metric | Persistent | Snapshot |
| :--- | ---: | ---: |
| First API open, ms | 1.254–2.128 | 33.880–34.718 |
| Warm reopen, ms | 1.168–1.471 | 32.028–33.130 |
| Search median, ms | 3.048–3.062 | 2.391–2.438 |
| Search p95, ms | 3.524–3.559 | 2.624–2.648 |
| Refresh vs release/GC/reopen, ms | 0.610–1.086 | 32.365–33.191 |
| Publish 100 replacements, ms | 281.747 | 303.375 |
| Writer open / close, ms | 1.485 / 105.158 | 32.854 / 0.023 |
| Storage, bytes | 2,045,883 | 1,447,692 |
| Per-reader physical footprint, decimal MB | 37.01–37.75 | 71.72–72.46 |

Ranges are per-reader values, not confidence intervals. Publish timings exclude
writer open/close. First API open was not filesystem-cache cold. Storage compares
committed segment files with a snapshot file, not equal accounting scopes or
reader memory. Footprint came from macOS `vmmap -summary` after queries and forced
JS GC, sampled sequentially while all three readers remained live. It is not
PSS, private memory, RSS or a deduplicated system total. Linux PSS/private memory
was not measured in this run. The older search-quality numbers below use a
different workload and include single-process RSS, not these reader metrics.

### Native versus MiniSearch

Compared with `okf-minisearch`, `okf-search-native` had higher Recall@10 and
lower median latency on both BEIR datasets. On the 100,000-document Natural
Questions subset, median latency was 92% lower and Recall@10 was 10% higher.

### Datasets

[Natural Questions (NQ)][beir-nq] uses a 100,000-document Wikipedia subset, not
the full BEIR corpus. [SciFact][beir-scifact] indexes 5,183 scientific abstracts.
Both backends searched the same titles and bodies for each dataset.

| Setup | Natural Questions | SciFact |
| :--- | ---: | ---: |
| Documents | 100,000 | 5,183 |
| Corpus JSONL | 54.0 MiB | 7.7 MiB |
| Searchable text (titles + bodies) | 47.6 MiB | 7.4 MiB |
| Quality evaluation queries | 3,452 | 300 |

Changes are relative to MiniSearch and calculated before rounding. Bold marks
an improvement: higher search quality or lower time, index size, or memory.
Timings are specific to these workloads.

### Quality

| Metric | NQ MiniSearch | NQ Native | NQ change | SciFact MiniSearch | SciFact Native | SciFact change |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Recall@1 | 40.9% | 46.1% | **+13%** | 42.6% | 46.9% | **+10%** |
| Recall@3 | 57.2% | 64.0% | **+12%** | 56.4% | 59.1% | **+5%** |
| Recall@5 | 62.4% | 69.0% | **+11%** | 60.3% | 64.4% | **+7%** |
| Recall@10 | 67.6% | 74.5% | **+10%** | 67.4% | 71.4% | **+6%** |
| nDCG@10 | 0.56 | 0.63 | **+12%** | 0.55 | 0.59 | **+7%** |
| Hit@10 | 68.9% | 75.6% | **+10%** | 69.0% | 73.7% | **+7%** |

Hit@10 is the percentage of queries with at least one relevant result in the
first ten hits.

### Latency

| Metric | NQ MiniSearch | NQ Native | NQ change | SciFact MiniSearch | SciFact Native | SciFact change |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Median latency | 458.4 ms | 37.7 ms | **−92%** | 24.7 ms | 16.4 ms | **−33%** |
| Mean latency | 491.3 ms | 39.4 ms | **−92%** | 27.6 ms | 18.0 ms | **−35%** |
| p95 latency | 874.4 ms | 64.2 ms | **−93%** | 53.4 ms | 31.9 ms | **−40%** |
| p99 latency | 1,223.4 ms | 82.1 ms | **−93%** | 74.5 ms | 42.5 ms | **−43%** |

### Index stats

| Metric | NQ MiniSearch | NQ Native | NQ change | SciFact MiniSearch | SciFact Native | SciFact change |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Index build time | 37.0 s | 4.7 s | **−87%** | 3.6 s | 0.4 s | **−88%** |
| Reported index size | 142.2 MiB | 67.1 MiB | **−53%** | 16.6 MiB | 10.3 MiB | **−38%** |
| Peak process RSS | 3.26 GiB | 0.93 GiB | **−71%** | 0.62 GiB | 0.24 GiB | **−61%** |

[beir-nq]: https://github.com/beir-cellar/beir/blob/ef83d29307061c65d04b035b4f4e7c18bd8374af/README.md?plain=1#L344
[beir-scifact]: https://github.com/beir-cellar/beir/blob/ef83d29307061c65d04b035b4f4e7c18bd8374af/README.md?plain=1#L358

## Reference

- [API reference](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md): options, return values, errors, and index statistics.
- [Prepared API](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#advanced-prepared-api): for applications that already produce prepared documents.
- [Backend differences](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#backend-differences): Tantivy ranking differs from `okf-minisearch`; `autoSuggest` is unsupported.

## Requirements

Requires Node.js `>=22.19.0`. Includes TypeScript declarations and native
binaries for macOS x64/arm64 and Linux x64 (glibc >= 2.17); Windows x64 is
experimental. Browsers and Alpine/musl are not supported.
See the [full platform list](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#requirements-and-tested-platforms).

## License

[MIT](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/LICENSE)
