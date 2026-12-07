// Orchestrator deliberately never imports the native package or corpus.
import { execFile, fork } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { performance } from "node:perf_hooks";
import { promisify } from "node:util";

if (process.argv.includes("--help")) {
  console.log("Usage: node scripts/persistent-benchmark.mjs [--documents=5000] [--readers=3] [--iterations=100]\nBuild the package first. Emits JSON. Uses an isolated temporary fixture and removes it afterward. Does not drop OS caches.");
  process.exit(0);
}
const config = { documents: 5000, readers: 3, iterations: 100 };
for (const arg of process.argv.slice(2)) {
  const match = /^--(documents|readers|iterations)=(\d+)$/.exec(arg);
  if (!match || Number(match[2]) < 1 || !Number.isSafeInteger(Number(match[2]))) throw new Error(`Invalid option: ${arg}`);
  config[match[1]] = Number(match[2]);
}
const exec = promisify(execFile);
const root = await mkdtemp(join(tmpdir(), "okf-multiprocess-benchmark-"));
const children = new Set();
const childScript = new URL("./persistent-benchmark-child.mjs", import.meta.url);

function launch(task, mode = "persistent") {
  const started = performance.now();
  const child = fork(childScript, [task, root, mode, String(config.documents), String(config.iterations)], {
    execArgv: ["--expose-gc"], stdio: ["ignore", "ignore", "pipe", "ipc"],
  });
  children.add(child);
  const watchdog = setTimeout(() => child.kill("SIGKILL"), 600_000);
  watchdog.unref();
  child.once("exit", () => clearTimeout(watchdog));
  let stderr = "";
  child.stderr.on("data", (chunk) => { stderr = (stderr + chunk).slice(-8192); });
  const exited = once(child, "exit").then(([code, signal]) => {
    children.delete(child);
    if (code !== 0) throw new Error(`${task}/${mode} exited ${code ?? signal}: ${stderr}`);
  });
  // Every waiter races process failure; suppress unhandled rejection between messages.
  exited.catch(() => {});
  const message = () => Promise.race([
    once(child, "message").then(([value]) => value),
    exited.then(() => { throw new Error(`${task}/${mode} exited before response: ${stderr}`); }),
  ]);
  return { child, exited, message, started };
}
async function run(task, mode) {
  const worker = launch(task, mode);
  const result = await worker.message();
  const processWallMs = performance.now() - worker.started;
  await worker.exited;
  return { ...result, processWallToResponseMs: processWallMs };
}
async function memory(pid) {
  if (process.platform === "linux") {
    const raw = await readFile(`/proc/${pid}/smaps_rollup`, "utf8");
    const bytes = (key) => {
      const match = new RegExp(`^${key}:\\s+(\\d+) kB$`, "m").exec(raw);
      if (!match) throw new Error(`smaps_rollup lacks ${key}`);
      return Number(match[1]) * 1024;
    };
    return { source: "Linux /proc/PID/smaps_rollup", proportionalSetBytes: bytes("Pss"), privateResidentBytes: bytes("Private_Clean") + bytes("Private_Dirty") };
  }
  if (process.platform === "darwin") {
    const { stdout } = await exec("/usr/bin/vmmap", ["-summary", String(pid)], { maxBuffer: 4 * 1024 * 1024, timeout: 30_000 });
    const match = /^Physical footprint:\s*([\d.]+)([KMGT]?)\s*$/m.exec(stdout);
    if (!match) throw new Error("vmmap did not report Physical footprint; cannot substitute RSS");
    return { source: "macOS vmmap -summary: Physical footprint (not PSS or RSS)", physicalFootprintBytes: Math.round(Number(match[1]) * 1024 ** ("KMGT".indexOf(match[2]) + 1)) };
  }
  throw new Error(`No private/proportional memory collector for ${process.platform}`);
}

try {
  const report = {
    version: 1, node: process.version, platform: process.platform, arch: process.arch, config,
    method: {
      fixture: "okf-persistent-v1, deterministic path and Markdown bytes; checksum in setup",
      watchdog: "Each child is killed after 10 minutes; macOS memory collection times out after 30 seconds.",
      cold: "First API open in a fresh child, after module load. Not OS-cache cold; setup has populated filesystem caches.",
      warm: "Same child releases first handle, forces GC, then reopens. No OS cache drop.",
      timing: "API timers exclude process startup/module imports/IPC; processWallToResponseMs includes them. 50 untimed queries per reader, fixed query rotation, then configured iterations.",
      memory: "After identical warm-up and timed queries plus forced JS GC. All configured readers remain alive concurrently. Parent, setup and update children excluded; no RSS sums. Samples taken sequentially while children idle.",
      updates: "First min(documents,100) documents replaced in separate child. Persistent single applyBatch versus snapshot ingest plus save; refresh versus snapshot release/GC/reopen.",
    },
    setup: await run("setup"), modes: {},
  };
  for (const mode of ["snapshot", "persistent"]) {
    const workers = Array.from({ length: config.readers }, () => launch("reader", mode));
    const opens = await Promise.all(workers.map(async (worker) => ({ ...await worker.message(), processWallToReadyMs: performance.now() - worker.started })));
    const memorySamples = [];
    for (const worker of workers) memorySamples.push({ pid: worker.child.pid, ...await memory(worker.child.pid) });
    const totals = {};
    for (const sample of memorySamples) {
      for (const key of ["proportionalSetBytes", "privateResidentBytes", "physicalFootprintBytes"]) {
        if (key in sample) totals[key] = (totals[key] ?? 0) + sample[key];
      }
    }
    const update = await run("update", mode);
    const refreshed = await Promise.all(workers.map((worker) => {
      const result = worker.message();
      worker.child.send("refresh");
      return result;
    }));
    for (const result of refreshed) if (result.updatedHits === 0) throw new Error(`${mode} refresh did not expose update`);
    report.modes[mode] = { readers: opens, memorySamples, concurrentReaderMemoryTotals: totals, update, refreshed };
    for (const worker of workers) worker.child.send("close");
    await Promise.all(workers.map((worker) => worker.exited));
  }
  console.log(JSON.stringify(report, null, 2));
} finally {
  await Promise.all([...children].map(async (child) => {
    const exited = once(child, "exit");
    child.kill("SIGKILL");
    await exited;
  }));
  await rm(root, { recursive: true, force: true });
}
