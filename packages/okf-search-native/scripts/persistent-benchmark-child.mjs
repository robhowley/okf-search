import { performance } from "node:perf_hooks";
import { createHash } from "node:crypto";
import { stat } from "node:fs/promises";
import { join } from "node:path";
import { createOkfSearch, createPersistentIndex, openPersistentReader, openPersistentWriter, openOkf } from "../dist/index.mjs";
import { documentAt, fixtureVersion, queries } from "./persistent-benchmark-fixture.mjs";

const [task, root, mode, countText, iterationsText] = process.argv.slice(2);
const count = Number(countText);
const iterations = Number(iterationsText);
const indexPath = join(root, "persistent");
const cachePath = join(root, "snapshot.okf");
const elapsed = (start) => performance.now() - start;
const send = (value) => process.send(value);
const options = { limit: 10, fuzzy: 0.2 };

if (task === "setup") {
  const hash = createHash("sha256");
  const inputs = Array.from({ length: count }, (_, i) => documentAt(i));
  for (const input of inputs) hash.update(`${input.path}\0${input.markdown}\0`);
  let start = performance.now();
  const ram = createOkfSearch(inputs);
  const ramBuildMs = elapsed(start);
  start = performance.now();
  await ram.save(cachePath);
  const snapshotSaveMs = elapsed(start);
  start = performance.now();
  const writer = await createPersistentIndex(indexPath);
  const commit = await writer.applyBatch(inputs.map((input) => ({ type: "upsert", input })));
  if (commit.refreshError) throw new Error(commit.refreshError);
  await writer.close();
  const persistentBuildAndCloseMs = elapsed(start);
  const reader = await openPersistentReader(indexPath);
  send({ fixtureVersion, fixtureSha256: hash.digest("hex"), ramBuildMs, snapshotSaveMs, persistentBuildAndCloseMs,
    snapshotFileBytes: (await stat(cachePath)).size, persistentStorage: reader.stats().storage });
  await reader.close();
  process.disconnect();
} else if (task === "update") {
  let start = performance.now();
  const handle = mode === "persistent" ? await openPersistentWriter(indexPath) : await openOkf("unused-source", { cachePath });
  const writerOpenMs = elapsed(start);
  const inputs = Array.from({ length: Math.min(count, 100) }, (_, i) => documentAt(i, true));
  start = performance.now();
  let commit;
  if (mode === "persistent") commit = await handle.applyBatch(inputs.map((input) => ({ type: "upsert", input })));
  else {
    for (const input of inputs) handle.ingest(input);
    await handle.save(cachePath);
  }
  const updateAndPublishMs = elapsed(start);
  start = performance.now();
  if (mode === "persistent") await handle.close();
  send({ writerOpenMs, updateAndPublishMs, writerCloseMs: elapsed(start), documents: inputs.length, commit });
  process.disconnect();
} else if (task === "reader") {
  const open = () => mode === "persistent" ? openPersistentReader(indexPath) : openOkf("unused-source", { cachePath });
  let start = performance.now();
  let handle = await open();
  const coldProcessOpenMs = elapsed(start);
  start = performance.now();
  if (mode === "persistent") await handle.close();
  handle = undefined;
  global.gc();
  const releaseBeforeReopenMs = elapsed(start);
  start = performance.now();
  handle = await open();
  const warmReopenMs = elapsed(start);
  // Equal work in both modes before timing and memory sampling.
  for (let i = 0; i < 50; i++) handle.search(queries[i % queries.length], options);
  const samples = [];
  let checksum = 0;
  for (let i = 0; i < iterations; i++) {
    start = performance.now();
    const hits = handle.search(queries[i % queries.length], options);
    samples.push(elapsed(start));
    checksum += hits.length;
  }
  samples.sort((a, b) => a - b);
  global.gc();
  process.on("message", async (message) => {
    try {
      if (message === "refresh") {
        const start = performance.now();
        if (mode === "persistent") await handle.refresh();
        else {
          handle = undefined;
          global.gc();
          handle = await open();
        }
        const refreshOrSnapshotReopenMs = elapsed(start);
        send({ refreshOrSnapshotReopenMs, updatedHits: handle.search("updatedmarker").length });
      } else if (message === "close") {
        if (mode === "persistent") await handle.close();
        process.disconnect();
      }
    } catch (error) { console.error(error); process.exitCode = 1; process.disconnect(); }
  });
  send({ coldProcessOpenMs, releaseBeforeReopenMs, warmReopenMs, query: {
    samples: samples.length, medianMs: samples[Math.floor(samples.length / 2)], p95Ms: samples[Math.min(samples.length - 1, Math.floor(samples.length * 0.95))], checksum,
  } });
} else throw new Error(`Unknown task: ${task}`);
