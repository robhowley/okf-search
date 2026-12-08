// Versioned deterministic corpus, independent of clock, filesystem and randomness.
export const fixtureVersion = "okf-persistent-v1";
export const queries = ["rollback deployment", "retrieval", "spectrogaph", "service shard", "memory safety"];
export function documentAt(i, updated = false) {
  const topic = ["rollback deployment", "retrieval", "spectrograph", "service shard", "memory safety"][i % 5];
  return {
    path: `notes/doc-${String(i).padStart(8, "0")}.md`,
    markdown: `---\ntype: note\ntitle: ${topic} ${i}\ntags: [group${i % 17}]\nstatus: stable\n---\n# Overview\n${`${topic} deterministic corpus item ${i}. `.repeat(12)}\n\n## Procedure\n${"Check health and preserve the previous release. ".repeat(12)}${updated ? "updatedmarker" : "originalmarker"}\n`,
  };
}
