import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import {
  verifyGlibcFloor,
  verifyReleaseArtifacts,
} from "../scripts/verify-release-artifacts.mjs";

const targets = [
  "x86_64-apple-darwin",
  "aarch64-apple-darwin",
  "x86_64-unknown-linux-gnu",
];
const artifacts = [
  "okf-search-native.darwin-x64.node",
  "okf-search-native.darwin-arm64.node",
  "okf-search-native.linux-x64-gnu.node",
];

async function withFixture(files, callback) {
  const root = await mkdtemp(join(tmpdir(), "okf-search-native-artifacts-"));
  try {
    await writeFile(
      join(root, "package.json"),
      JSON.stringify({ napi: { targets } }),
    );
    await Promise.all(
      files.map((filename) => writeFile(join(root, filename), "native")),
    );
    await callback(root);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

test("accepts the exact three nonempty native artifacts", async () => {
  await withFixture(artifacts, async (root) => {
    assert.deepEqual(await verifyReleaseArtifacts(root), [...artifacts].sort());
  });
});

test("rejects a missing native artifact", async () => {
  await withFixture(artifacts.slice(1), async (root) => {
    await assert.rejects(
      verifyReleaseArtifacts(root),
      /native release artifacts must be exactly/,
    );
  });
});

test("rejects an empty native artifact", async () => {
  await withFixture(artifacts, async (root) => {
    await writeFile(join(root, artifacts[0]), "");
    await assert.rejects(
      verifyReleaseArtifacts(root),
      /must not be empty/,
    );
  });
});

test("rejects a stale Windows native artifact", async () => {
  await withFixture([...artifacts, "okf-search-native.win32-x64-msvc.node"], async (root) => {
    await assert.rejects(
      verifyReleaseArtifacts(root),
      /native release artifacts must be exactly/,
    );
  });
});

function objdump(stdout, { status = 0, stderr = "" } = {}) {
  return (command, args, options) => {
    assert.equal(command, "objdump");
    assert.deepEqual(args, ["-T", "native.node"]);
    assert.deepEqual(options, { encoding: "utf8" });
    return { status, stdout, stderr };
  };
}

test("accepts and numerically orders imported GLIBC symbols through 2.17", () => {
  assert.deepEqual(
    verifyGlibcFloor("native.node", {
      runCommand: objdump("symbol GLIBC_2.9\nother GLIBC_2.17\nduplicate GLIBC_2.9\n"),
    }),
    { versions: ["GLIBC_2.9", "GLIBC_2.17"], maximum: "GLIBC_2.17" },
  );
});

test("rejects imported GLIBC symbols newer than 2.17", () => {
  for (const version of ["GLIBC_2.18", "GLIBC_2.17.0"]) {
    assert.throws(
      () => verifyGlibcFloor("native.node", {
        runCommand: objdump(`symbol ${version}\nother GLIBC_2.9\n`),
      }),
      new RegExp(`${version.replaceAll(".", "\\.")}, newer than GLIBC_2\\.17`),
    );
  }
});

test("rejects native artifacts with no imported GLIBC symbols", () => {
  assert.throws(
    () => verifyGlibcFloor("native.node", { runCommand: objdump("no versions\n") }),
    /imports no GLIBC symbols/,
  );
});

test("rejects objdump failure", () => {
  assert.throws(
    () => verifyGlibcFloor("native.node", {
      runCommand: objdump("", { status: 1, stderr: "not an object" }),
    }),
    /objdump failed.*not an object/,
  );
});
