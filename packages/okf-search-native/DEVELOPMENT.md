# Development

Development requires Rust `1.88.0`:

```sh
pnpm install
pnpm --filter okf-search-native run build
pnpm --filter okf-search-native run check:rust
pnpm --filter okf-search-native run typecheck
pnpm --filter okf-search-native run test
```

Run `pnpm package:check` from the repository root for the full workspace and
packed-consumer gate. It installs dependencies and builds packages. Native
`test` expects an already-built addon/facade and does not replace release build
or typecheck. Keep the existing four-target source CI and packaging checks;
Windows source CI is blocking even though Windows release-consumer checks are
currently nonblocking.

## I15 correctness checks

I15 is the only production retrieval policy. Do not add legacy selectors or
reuse the experimental reference's default configuration. Preserve native BM25
arithmetic, same-section coverage, equal-score collapse boundaries, and the
separate original annotation/snippet policy described in [API.md](./API.md).

- `tests/root-contract.test.ts` checks complete synthetic hits, custom field
  multipliers, stopwords, duplicate occurrences, scalar-length fuzzy boundaries,
  retrieval/annotation disagreements, and prefix-equivalent limits 1/2/5/10/100.
- `tests/lifecycle.test.ts`, `tests/directory.test.ts`, and
  `tests/persistence.test.ts` exercise public construction and mutation routes,
  all-field annotations, and baseline-cache reuse with missing source files.
- Native tests cover query/statistics composition, fused-score arithmetic,
  one-pass collection counters, snapshot guards, batched fallback, and failure
  injection. Public lifecycle tests alone cannot prove those internal routes.

For native-oracle score comparisons use
`abs(actual - expected) <= 2e-6 + 2e-6 * abs(expected)`, without permitting reordered
hits. Keep exact equality for focused arithmetic fixtures. Do not copy old
ranking scores into new I15 expectations or relax unchanged annotation/snippet,
error, validation, cache, or mutation contracts. Nine-scalar `rexxieval` at
ratio `.2` intentionally no longer retrieves `retrieval` via two edits; use a
term of at least ten scalars to prove two-edit retrieval. Rounded annotation
and snippet behavior remains unchanged.

The native test script explicitly enumerates TS files. Prefer adding cases to
those files; a standalone test needs registration. Synthetic correctness and
existing package/platform checks are required, not a historical-corpus replay,
new benchmark harness, or numerical performance budget.

## Build output and release artifacts

`napi build` generates `native.cjs`, `native.d.cts`, and the host `.node`
artifact. The package facade build writes `dist/index.cjs`, `dist/index.mjs`,
`dist/index.d.cts`, `dist/index.d.mts`, and `dist/index.d.ts`. Generated native
loader names are internal and are not package-root exports.

For multi-target candidate assembly, copy the four tested `.node` files into the
package root, then run `pnpm run verify:release-artifacts`. The verifier derives
the required artifact names from the checked-in target list and rejects missing
or extra native files. CI also uses its `glibc <artifact>` mode to reject Linux
addons that import symbols newer than `GLIBC_2.17`.

## Persistence checks

The package `test` command above covers persistence at three boundaries:

- `tests/persistence.test.ts` checks the package facade's cache lifecycle,
  round trips, mutation capture, corrupt-cache rejection, atomic readers,
  same-destination writer exclusion, and the checked-in baseline format-3 cache
  under `tests/fixtures/i15-baseline-format3/`.
- `tests/package-api.test.mjs` repeats cache hit, miss, fresh-process reuse,
  replacement, corruption, and child/worker writer cases through the built CJS
  package.
- Rust tests in `src/persistence.rs` check payload validation, failed
  publication, process death, filesystem aliases, and platform-specific
  replacement behavior.

The native-artifact CI matrix runs native typecheck and the full
`pnpm run test` suite on every supported OS artifact with `CARGO_BUILD_TARGET`
set to that row's target. Rust
test helpers and the loaded addon therefore use the same architecture.

Persistence writes one opaque cache payload plus a retained sibling lock file
(`.<basename>.okf-lock`) and temporary siblings during publication. The lock
file is coordination metadata, not a second cache payload. A killed process can
leave an owned temporary file; v1 cleanup of such orphans is intentionally
manual. Atomic replacement protects cooperating local-filesystem readers, not
power-loss durability or arbitrary network-filesystem behavior.

Cache format 3 stores `OKFCACHE`, a little-endian u32 version, u64 compressed
manifest length, u64 JSON length, one zstd level-3 JSON frame, unchanged Tantivy
files in manifest order, then SHA-256 of the compressed manifest and file bytes.
The header is 28 bytes; the digest is 32 bytes. Metadata limits are 65 MiB encoded,
64 MiB decoded, and a 64 MiB decoder window. Loading verifies the digest before
decoding and rejects extra frames, trailing bytes, truncation, and length mismatches.
The document map retains membership, paths, classifications, section counts, and
ordered nonempty diagnostics (code, message, optional field). It omits nested
IDs, section-ID lists, diagnostic paths, empty diagnostics, and conformance.
Loading reconstructs exact section IDs during the live Tantivy scan, restores
diagnostic paths from their document, and derives conformance from diagnostics.
Zero-section documents remain in the inventory; source files are never read.

Save validates the original detached runtime inventory before reducing metadata.
Load checks known owners, globally unique section IDs, counts, paths,
classifications, and indexed/stored agreement. No independent ownership digest is
stored: coordinated checksum-resigned ID rewrites that remain internally
consistent are not promised detection. The checksum is not authentication.
Formats 1 and 2 are incompatible; there is no migration or automatic rebuild.

I15 keeps format 3 and compatibility
`schema=2;analyzer=1;preparation=1;tantivy=0.26.1`. Its forward annotation view is
not serialized; build it from the restored searcher. Rebuild or disable it after
every reload. Optional view construction failures use the batched fallback;
authoritative writer/reader and stored-record failures retain existing errors.
`indexStats().storage` remains native index-file storage, not total engine heap.

The old-cache fixture was generated with the baseline 0.7.1 package at
`297d1ba920f2b1d7479d39d09f39215cdfa5b0e1`, before I15 source/test/doc changes.
Its `expected.json` records source inputs, inventory, diagnostics, complete
non-score hits, and SHA-256 provenance. Never regenerate it with the new engine
and call that an old-cache compatibility check. See its [provenance](./tests/fixtures/i15-baseline-format3/README.md).

