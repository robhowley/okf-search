# `okf-search-native`

Search [Open Knowledge Format (OKF)](https://github.com/GoogleCloudPlatform/open-knowledge-format)
Markdown collections at native speed from Node.js, powered by Rust and Tantivy.
Get the best matching section from each document, with its source path, line
numbers, and snippet.

[First search](#search-a-collection) · [Shared index](#one-shared-index-many-readers) ·
[Snapshots](#snapshots) · [Benchmarks](#benchmarks) ·
[API reference](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md)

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

Running search in multiple processes? [Use one shared index](#one-shared-index-many-readers)
instead of loading a snapshot in each process.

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

## Reuse or share an index

By default, `openOkf` builds an in-memory index. For on-disk persistence, use a
[snapshot](#snapshots) or a [shared index](#one-shared-index-many-readers).

### One shared index, many readers

Agent tools and user-facing search can run in separate Node.js processes and
query the same memory-mapped index on local disk while it receives updates.

#### Updater: publish changes

Only one writer can be open per index, even across processes. Use
`createPersistentIndex` to start with an empty index, or `openPersistentWriter`
on later runs. Pass Markdown for new or changed documents in the batch; the
writer doesn't scan or watch files.

```js
import { createPersistentIndex } from "okf-search-native";

const writer = await createPersistentIndex("./.cache/live-index");
try {
  const commit = await writer.applyBatch([{
    type: "upsert",
    input: {
      path: "runbooks/deployment.md",
      markdown: "---\ntype: runbook\n---\nTo roll back a deployment, restore the previous release.\n",
    },
  }]);
  if (commit.refreshError) console.warn(commit.refreshError);
} finally {
  await writer.close();
}
```

If a batch returns `refreshError`, it was already published. Close and reopen the
writer rather than replaying the batch. See [commit outcomes and errors](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#batches-and-commit-outcomes)
for what to do if a commit is uncertain.

#### Search worker: read and refresh

Point each worker at the same index directory, not a snapshot `cachePath`.
Workers don't need a running writer, and `search()` works just like in the
quickstart. Each reader keeps searching its current view until it calls
`refresh()`. That picks up committed updates without reopening the index or
rereading Markdown, and it doesn't change what other readers see.

```js
import { openPersistentReader } from "okf-search-native";

const reader = await openPersistentReader("./.cache/live-index");
try {
  console.log(reader.search("rollback deployment"));

  // Later, after the updater publishes another batch:
  await reader.refresh();
  console.log(reader.search("rollback deployment"));
} finally {
  await reader.close();
}
```

- [Check which documents are indexed](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#inventory-fingerprints-and-statistics) with inventory and source fingerprints.
- [Replace or recover the index](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#replace-recover-and-reclaim) from Markdown your app supplies.

### Snapshots

#### Open and reuse an index

Pass a snapshot file path as `cachePath`:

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
- **No cache:** call `openOkf` again to pick up source changes. The handle does
  not watch or write source files.

`openOkf` recursively reads lowercase `.md` files, excluding files named exactly
`index.md` or `log.md`. See the [persistence contract](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#persistence)
for writer exclusion, snapshot timing, and filesystem caveats.

#### Save a snapshot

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

### Search quality and performance: Native vs. MiniSearch

Compared with `okf-minisearch`, `okf-search-native` had higher Recall@10 and
lower median latency on both BEIR datasets. On the 100,000-document Natural
Questions subset, *median latency was 92% lower and Recall@10 was 10% higher*.

`okf-minisearch` uses [MiniSearch](https://github.com/lucaong/minisearch) as its
search engine.

#### Datasets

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

#### Quality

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

#### Latency

| Metric | NQ MiniSearch | NQ Native | NQ change | SciFact MiniSearch | SciFact Native | SciFact change |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Median latency | 458.4 ms | 37.7 ms | **−92%** | 24.7 ms | 16.4 ms | **−33%** |
| Mean latency | 491.3 ms | 39.4 ms | **−92%** | 27.6 ms | 18.0 ms | **−35%** |
| p95 latency | 874.4 ms | 64.2 ms | **−93%** | 53.4 ms | 31.9 ms | **−40%** |
| p99 latency | 1,223.4 ms | 82.1 ms | **−93%** | 74.5 ms | 42.5 ms | **−43%** |

#### Index stats

| Metric | NQ MiniSearch | NQ Native | NQ change | SciFact MiniSearch | SciFact Native | SciFact change |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Index build time | 37.0 s | 4.7 s | **−87%** | 3.6 s | 0.4 s | **−88%** |
| Reported index size | 142.2 MiB | 67.1 MiB | **−53%** | 16.6 MiB | 10.3 MiB | **−38%** |
| Peak process RSS | 3.26 GiB | 0.93 GiB | **−71%** | 0.62 GiB | 0.24 GiB | **−61%** |

[beir-nq]: https://github.com/beir-cellar/beir/blob/ef83d29307061c65d04b035b4f4e7c18bd8374af/README.md?plain=1#L344
[beir-scifact]: https://github.com/beir-cellar/beir/blob/ef83d29307061c65d04b035b4f4e7c18bd8374af/README.md?plain=1#L358

### Shared index vs. snapshots

In a test with 5,000 documents and three concurrent readers, picking up changes
with a shared index took 1.0 ms, versus 33.1 ms to reload a snapshot. The shared
index also opened faster and had a smaller measured memory footprint per reader,
but queries were slower and the measured disk footprint was larger.

| Metric | Shared index | Snapshot |
| :--- | ---: | ---: |
| First open, ms | 1.8 | 34.7 |
| Reopen in the same process, ms | 1.5 | 32.8 |
| Search latency (median), ms | 3.0 | 2.4 |
| Search latency (p95), ms | 3.5 | 2.6 |
| Pick up changes, ms | 1.0 | 33.1 |
| Publish 100 replacements, ms | 281.7 | 303.4 |
| Writer open / close, ms | 1.5 / 105.2 | 32.9 / 0.0 |
| Measured storage, bytes | 2,045,883 | 1,447,692 |
| Per-reader macOS physical footprint, decimal MB | 37.2 | 72.0 |

<details>
<summary>Run the benchmark</summary>

From the repository root on macOS or Linux, build and run the same comparison
on your checkout: 5,000 generated documents, three reader processes per mode,
and 100 timed queries per reader.

```sh
pnpm install --frozen-lockfile
PATH="$HOME/.cargo/bin:$PATH" RUSTUP_TOOLCHAIN=1.88.0 pnpm --filter okf-search-native build
cd packages/okf-search-native
node scripts/persistent-benchmark.mjs --documents=5000 --readers=3 --iterations=100 > /tmp/okf-persistent-benchmark.json
```

The script creates and cleans up its own temporary index and snapshot. Read
timings, memory samples and the corpus checksum in `/tmp/okf-persistent-benchmark.json`.

</details>

## Reference

- [API reference](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md): options, return values, errors, and index statistics.
- [Prepared API](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#advanced-prepared-api): for applications that already produce prepared documents.
- [Backend differences](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#backend-differences): Tantivy ranking differs from `okf-minisearch`; `autoSuggest` is unsupported.

## Requirements

Requires Node.js `>=22.19.0`. Includes TypeScript declarations and native
binaries for macOS x64/arm64 and Linux x64 (glibc >= 2.17).
Windows, browsers, and Alpine/musl are not supported.
See the [full platform list](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/API.md#requirements-and-tested-platforms).

## License

[MIT](https://github.com/robhowley/okf-search/blob/main/packages/okf-search-native/LICENSE)
