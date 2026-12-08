import assert from "node:assert/strict";
import { execFile, fork } from "node:child_process";
import { promisify } from "node:util";
import { fileURLToPath } from "node:url";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createRequire } from "node:module";
import test from "node:test";
import * as api from "okf-search-native";

const doc = (path, body, metadata = "type: note") => ({
  path, markdown: `---\n${metadata}\n---\n${body}\n`,
});
const upsert = (input) => ({ type: "upsert", input });
const fingerprint = (input) => `sha256:${createHash("sha256").update(input.markdown, "utf8").digest("hex")}`;

async function fixture(t) {
  const root = await mkdtemp(join(tmpdir(), "okf-persistent-api-"));
  const handles = [];
  t.after(async () => {
    for (const handle of handles.reverse()) await handle.close();
    await rm(root, { recursive: true, force: true });
  });
  const indexPath = join(root, "index");
  const writer = await api.createPersistentIndex(indexPath);
  handles.push(writer);
  const reader = async () => {
    const value = await api.openPersistentReader(indexPath);
    handles.push(value);
    return value;
  };
  return { root, indexPath, writer, reader };
}

test("persistent factories capture relative paths before worker scheduling and later chdir", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "okf-persistent-cwd-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const require = createRequire(import.meta.url);
  await promisify(execFile)(process.execPath, [
    fileURLToPath(new URL("./fixtures/persistent-cwd-child.cjs", import.meta.url)),
    require.resolve("okf-search-native"), root,
  ], { env: { ...process.env, UV_THREADPOOL_SIZE: "1" }, timeout: 30_000 });
});

test("failed refresh keeps search, inventory, cursors, logical stats and bytes together", async (t) => {
  const { indexPath, writer, reader } = await fixture(t);
  await writer.applyBatch([upsert(doc("a.md", "oldneedle")), upsert(doc("b.md", "otherneedle"))]);
  const handle = await reader();
  const before = handle.stats();
  const entry = handle.lookup("a");
  const page = handle.listInventory({ limit: 1 });
  assert.equal(typeof page.nextCursor, "string");
  await writer.applyBatch([upsert(doc("a.md", "newneedle", "type: guide")), upsert(doc("c.md", "addedneedle"))]);
  const currentPath = join(indexPath, "CURRENT");
  const current = await readFile(currentPath);
  try {
    await writeFile(currentPath, "invalid CURRENT");
    await assert.rejects(handle.refresh());
    assert.deepEqual(handle.stats(), before);
    assert.deepEqual(handle.lookup("a"), entry);
    assert.equal(handle.lookup("c"), null);
    assert.equal(handle.search("oldneedle").length, 1);
    assert.equal(handle.search("newneedle").length, 0);
    assert.equal(handle.listInventory({ limit: 1, cursor: page.nextCursor }).entries.length, 1);
  } finally {
    await writeFile(currentPath, current);
  }
  await handle.refresh();
  assert.equal(handle.search("newneedle").length, 1);
  assert.equal(handle.stats().logical.documents.total, 3);
  assert.throws(() => handle.listInventory({ limit: 1, cursor: page.nextCursor }));
});

test("persistent constructors are exported by ESM and CommonJS, not required on prepared", async (t) => {
  const require = createRequire(import.meta.url);
  const cjs = require("okf-search-native");
  for (const name of ["createPersistentIndex", "openPersistentWriter", "openPersistentReader"]) {
    assert.equal(typeof api[name], "function");
    assert.equal(typeof cjs[name], "function");
  }
  const { root, indexPath, reader } = await fixture(t);
  const empty = await reader();
  assert.equal(empty.stats().logical.documents.total, 0);
  assert.deepEqual(empty.listInventory({ limit: 100 }), { entries: [] });
  await assert.rejects(api.openPersistentReader(join(root, "missing")), { code: "ERR_OKF_READ" });
  await assert.rejects(api.openPersistentWriter(join(root, "missing")), { code: "ERR_OKF_READ" });
  await assert.rejects(api.createPersistentIndex(indexPath));
  await assert.rejects(api.openPersistentWriter(indexPath), { code: "ERR_OKF_CACHE_BUSY" });
});

test("persistent, RAM and snapshot search share ranks, filters, snippets and matchedFields", async (t) => {
  const { root, writer, reader } = await fixture(t);
  const inputs = [
    doc("title.md", "intro retrieval rollback procedure 😀 尾", "type: note\ntitle: retrieval\ntags: [target]\nstatus: stable"),
    doc("body.md", `${"leading ".repeat(40)} retrieval retrieval rollback`, "type: guide\ntitle: ordinary\nstatus: draft\nverified:\n  by: process:builder\n  at: 2026-08-24T10:00:00Z\nstale_after: 2026-08-24T11:00:00Z"),
    doc("degraded.md", "retrieval\n\n## Another\nrollback", "type: note\nstatus: future"),
    doc("sections.md", "# First\nrollback\n\n# Second\nretrieval", "type: note"),
  ];
  const ram = api.createOkfSearch(inputs);
  const cachePath = join(root, "snapshot.okf");
  await ram.save(cachePath);
  const snapshot = await api.openOkf(join(root, "absent-source"), { cachePath });
  const commit = await writer.applyBatch(inputs.map(upsert));
  assert.match(commit.opstamp, /^\d+$/);
  assert.equal(BigInt(commit.opstamp).toString(), commit.opstamp);
  assert.equal(commit.refreshError, undefined);
  const persistent = await reader();
  const cases = [
    ["retrieval", {}],
    ["retrieval rollback", { match: "all", fields: ["body"] }],
    ["rexrieval", { fuzzy: 0.2, fields: ["body", "title"], snippetLength: 32 }],
    ["rollback proce", { match: "all" }],
    ["retrieval", { fields: ["title"], snippetLength: 9 }],
    ["retrieval", { boost: { body: 10, title: 0.1 } }],
    ["retrieval", { where: { types: ["note"], tagsAny: ["target"], statuses: ["stable"], trustTiers: ["unverified"], conformance: ["strict"], stale: false }, asOf: new Date("2026-08-24T12:00:00Z") }],
    ["retrieval", { where: { stale: true, trustTiers: ["machine-confirmed"] }, asOf: new Date("2026-08-24T12:00:00Z") }],
    ["retrieval", { where: { conformance: ["degraded"] } }],
    ["retrieval", { limit: 0 }],
  ];
  for (const [query, options] of cases) {
    const expected = ram.search(query, options);
    assert.deepEqual(snapshot.search(query, options), expected);
    const actual = persistent.search(query, options);
    assert.deepEqual(actual.map(({ score, ...hit }) => hit), expected.map(({ score, ...hit }) => hit));
    actual.forEach((hit, i) => assert.ok(Math.abs(hit.score - expected[i].score) < 0.00001));
  }
  assert.deepEqual(persistent.stats().logical, ram.indexStats().logical);
  assert.equal(persistent.stats().storage.kind, "persistent-index-files");
  assert.ok(persistent.stats().storage.sizeInBytes > 0);
  assert.ok(Number.isSafeInteger(persistent.stats().storage.sizeInBytes));
  for (const options of [{ limit: -1 }, { snippetLength: 0 }, { fields: [] }, { fuzzy: NaN }]) {
    for (const handle of [ram, snapshot, persistent]) assert.throws(() => handle.search("retrieval", options), TypeError);
  }
});

test("raw validation rejects atomically and leaves writer usable", async (t) => {
  const { root, writer, reader } = await fixture(t);
  const initial = doc("kept.md", "original");
  const ram = api.createOkfSearch([initial]);
  const cachePath = join(root, "validation.okf");
  await ram.save(cachePath);
  const snapshot = await api.openOkf("unused-source", { cachePath });
  await writer.applyBatch([upsert(initial)]);
  const handle = await reader();
  const invalid = [
    doc("../bad.md", "unsafe"),
    { path: "bad.md", markdown: "not frontmatter" },
    doc("bad.md", "missing type", "status: stable"),
    { path: "bad.md", markdown: "---\ntype: note\n---\n\ud800" },
    { path: "bad\ud800.md", markdown: initial.markdown },
    { path: "bad.md", markdown: 42 },
  ];
  for (const input of invalid) {
    let expected;
    try { api.createOkfSearch([input]); } catch (error) { expected = error; }
    assert.ok(expected, "RAM must reject fixture too");
    for (const index of [ram, snapshot]) {
      assert.throws(() => index.ingest(input), (error) => error.code === expected.code);
      assert.equal(index.search("original").length, 1);
      assert.equal(index.indexStats().logical.documents.total, 1);
    }
    await assert.rejects(writer.applyBatch([upsert(doc("kept.md", "must not publish")), upsert(input)]), (error) => {
      assert.equal(error.code, expected.code);
      return true;
    });
    await handle.refresh();
    assert.equal(handle.lookup("kept").fingerprint, fingerprint(initial));
    assert.equal(handle.stats().logical.documents.total, 1);
  }
  await writer.applyBatch([upsert(doc("valid.md", "accepted", "type: note\nstatus: future"))]);
  await handle.refresh();
  assert.equal(handle.stats().logical.documents.degraded, 1);
});

test("batch inputs are captured at invocation, not when queued work executes", async (t) => {
  const { writer, reader } = await fixture(t);
  const input = doc("captured.md", "originalbytes");
  const expectedFingerprint = fingerprint(input);
  const operation = upsert(input);
  const operations = [operation];
  const committed = writer.applyBatch(operations);
  input.path = "changed.md";
  input.markdown = doc("ignored.md", "mutatedbytes").markdown;
  operations.length = 0;
  await committed;
  const handle = await reader();
  assert.equal(handle.lookup("captured").fingerprint, expectedFingerprint);
  assert.equal(handle.lookup("changed"), null);
  assert.equal(handle.search("originalbytes").length, 1);
  assert.equal(handle.search("mutatedbytes").length, 0);
});

test("views pin logical stats, exact raw fingerprints and inventory until refresh", async (t) => {
  const { writer, reader } = await fixture(t);
  const original = doc("a.md", "é e\u0301 😀\r\nexact whitespace  ");
  await writer.applyBatch([upsert(original), upsert(doc("b.md", "second")), upsert(doc("c.md", "third"))]);
  const first = await reader();
  const second = await reader();
  const before = first.stats().logical;
  const entry = { documentId: "a", path: "a.md", fingerprint: fingerprint(original) };
  assert.deepEqual(first.lookup("a"), entry);
  assert.equal(first.lookup("absent"), null);
  const all = [];
  let cursor;
  do {
    const page = first.listInventory({ limit: 1, cursor });
    assert.ok(page.entries.length <= 1);
    all.push(...page.entries);
    cursor = page.nextCursor;
  } while (cursor);
  assert.deepEqual(all.map((value) => value.documentId).sort(), ["a", "b", "c"]);
  assert.deepEqual(all.find((value) => value.documentId === "a"), entry);
  const page = first.listInventory({ limit: 1 });
  assert.equal(typeof page.nextCursor, "string");
  for (const limit of [0, -1, 1001, 1.5, NaN, Infinity]) assert.throws(() => first.listInventory({ limit }), TypeError);
  assert.equal(first.listInventory({ limit: 1000 }).entries.length, 3);
  await writer.applyBatch([upsert(doc("a.md", "replacement", "type: guide")), { type: "remove", documentId: "b" }]);
  assert.deepEqual(first.lookup("a"), entry);
  assert.deepEqual(first.stats().logical, before);
  await second.refresh();
  assert.equal(second.lookup("b"), null);
  assert.equal(second.stats().logical.documents.total, 2);
  assert.notEqual(second.lookup("a").fingerprint, entry.fingerprint);
  assert.deepEqual(first.stats().logical, before);
  assert.equal(first.listInventory({ limit: 1, cursor: page.nextCursor }).entries.length, 1);
  assert.throws(() => second.listInventory({ limit: 1, cursor: page.nextCursor }));
  assert.throws(() => first.listInventory({ limit: 1, cursor: `${page.nextCursor}altered` }));
  await first.refresh();
  assert.throws(() => first.listInventory({ limit: 1, cursor: page.nextCursor }));
  const otherRoot = await mkdtemp(join(tmpdir(), "okf-foreign-cursor-"));
  const otherWriter = await api.createPersistentIndex(join(otherRoot, "index"));
  const other = await api.openPersistentReader(join(otherRoot, "index"));
  t.after(async () => {
    await other.close();
    await otherWriter.close();
    await rm(otherRoot, { recursive: true, force: true });
  });
  assert.throws(() => other.listInventory({ limit: 1, cursor: page.nextCursor }));
});

test("invocation order survives a rejected operation and close drains accepted work", async (t) => {
  const { indexPath, writer, reader: openReader } = await fixture(t);
  const one = writer.applyBatch([upsert(doc("ordered.md", "first"))]);
  const rejected = writer.applyBatch([upsert(doc("broken.md", "bad", "status: stable"))]);
  // Observe rejection immediately, before awaiting earlier accepted work.
  const rejectedCheck = assert.rejects(rejected);
  const two = writer.applyBatch([upsert(doc("ordered.md", "second"))]);
  const closed = writer.close();
  const [firstCommit, , secondCommit] = await Promise.all([one, rejectedCheck, two]);
  assert.ok(BigInt(secondCommit.opstamp) > BigInt(firstCommit.opstamp));
  await closed;
  await writer.close();
  await assert.rejects(writer.applyBatch([]), { code: "ERR_OKF_HANDLE_CLOSED", name: "OkfPersistentError" });
  const reader = await openReader();
  assert.equal(reader.search("first").length, 0);
  assert.equal(reader.search("second").length, 1);
  const reopened = await api.openPersistentWriter(indexPath);
  await reopened.close();
  await reader.close();
  assert.throws(() => reader.search("second"));
  assert.throws(() => reader.lookup("ordered"));
  assert.throws(() => reader.stats());
  assert.throws(() => reader.listInventory({ limit: 1 }));
  await assert.rejects(reader.refresh(), { code: "ERR_OKF_HANDLE_CLOSED" });
});

test("independent child reader opens with and without a live writer", { timeout: 120_000 }, async (t) => {
  const { indexPath, writer } = await fixture(t);
  await writer.applyBatch([upsert(doc("child.md", "independentneedle"))]);
  for (const liveWriter of [true, false]) {
    if (!liveWriter) await writer.close();
    const child = fork(new URL("./fixtures/persistent-reader-child.mjs", import.meta.url), [indexPath], { stdio: ["ignore", "pipe", "pipe", "ipc"] });
    let stderr = "";
    child.stderr.on("data", (chunk) => { stderr += chunk; });
    try {
      const result = await Promise.race([
        once(child, "message").then(([message]) => message),
        once(child, "exit").then(([code]) => { throw new Error(`reader exited ${code}: ${stderr}`); }),
      ]);
      assert.equal(result.total, 1);
      assert.equal(result.hits[0].documentId, "child");
      const exited = once(child, "exit");
      child.send("close");
      const [code] = await exited;
      assert.equal(code, 0, stderr);
    } finally {
      if (child.exitCode === null && child.signalCode === null) {
        const exited = once(child, "exit");
        child.kill("SIGKILL");
        await exited;
      }
    }
  }
});
