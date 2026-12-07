const assert = require("node:assert/strict");
const { mkdir, access } = require("node:fs/promises");
const { join } = require("node:path");
const { pbkdf2 } = require("node:crypto");

const [entry, root] = process.argv.slice(2);
const api = require(entry);

(async () => {
  const first = join(root, "first");
  const second = join(root, "second");
  await mkdir(first);
  await mkdir(second);
  const input = (marker) => ({ path: "marker.md", markdown: "---\ntype: note\n---\n" + marker });
  const seed = await api.createPersistentIndex(join(second, "index"));
  await seed.applyBatch([{ type: "upsert", input: input("wrongcwd") }]);
  await seed.close();
  // One worker, occupied before each submission, keeps this proof on the
  // factory-then-chdir scheduling window rather than worker execution speed.
  const occupy = () => new Promise((resolve, reject) => {
    pbkdf2("cwd", "barrier", 1_000_000, 32, "sha256", (error) => error ? reject(error) : resolve());
  });
  process.chdir(first);
  let blocker = occupy();
  let pending = api.createPersistentIndex("index");
  process.chdir(second);
  const created = await pending;
  await blocker;
  await created.applyBatch([{ type: "upsert", input: input("rightcwd") }]);
  await created.close();
  await access(join(first, "index", "CURRENT"));

  process.chdir(first);
  blocker = occupy();
  pending = api.openPersistentWriter("index");
  process.chdir(second);
  const writer = await pending;
  await blocker;
  await writer.applyBatch([{ type: "upsert", input: input("writerlocation") }]);
  await writer.close();

  process.chdir(first);
  blocker = occupy();
  pending = api.openPersistentReader("index");
  process.chdir(second);
  const reader = await pending;
  await blocker;
  assert.equal(reader.search("writerlocation")[0]?.documentId, "marker");
  assert.equal(reader.search("wrongcwd").length, 0);
  await reader.refresh();
  assert.equal(reader.search("writerlocation").length, 1);
  await reader.close();
  const other = await api.openPersistentReader(join(second, "index"));
  assert.equal(other.search("wrongcwd").length, 1);
  assert.equal(other.search("writerlocation").length, 0);
  await other.close();

  for (const mode of ["element getter", "iterator"]) {
    process.chdir(first);
    const inputs = [input("recovered")];
    if (mode === "element getter") {
      Object.defineProperty(inputs, 0, { get() {
        process.chdir(second);
        return input("recovered");
      } });
    } else {
      inputs[Symbol.iterator] = function* () {
        process.chdir(second);
        yield input("recovered");
      };
    }
    const recovered = await api.rebuildPersistentIndex("./index", inputs);
    await recovered.close();
    const intended = await api.openPersistentReader(join(first, "index"));
    const untouched = await api.openPersistentReader(join(second, "index"));
    assert.equal(intended.search("recovered").length, 1, mode);
    assert.equal(untouched.search("wrongcwd").length, 1, mode);
    assert.equal(untouched.search("recovered").length, 0, mode);
    await intended.close();
    await untouched.close();
  }

  process.chdir(first);
  const locked = await api.openPersistentWriter("./index");
  await assert.rejects(api.rebuildPersistentIndex("./index", []), (error) => {
    assert.equal(error.code, "ERR_OKF_CACHE_BUSY");
    assert.equal(error.path, "./index");
    return true;
  });
  await locked.close();
  for (const path of ["", "bad\0/../index", "\ud800/../index"]) {
    await assert.rejects(api.rebuildPersistentIndex(path, []), { code: "ERR_OKF_FIELD", field: "indexPath" });
  }
  for (const path of [null, undefined, 7, {}, ["index"]]) {
    await assert.rejects(api.rebuildPersistentIndex(path, []), { code: "StringExpected" });
  }
})().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
