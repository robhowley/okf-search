import { openPersistentReader } from "okf-search-native";

const reader = await openPersistentReader(process.argv[2]);
const report = () => process.send({ total: reader.stats().logical.documents.total, hits: reader.search("independentneedle") });
process.on("message", async (message) => {
  if (message === "refresh") {
    await reader.refresh();
    report();
    return;
  }
  if (message !== "close") return;
  try {
    await reader.close();
    process.disconnect();
  } catch (error) {
    console.error(error);
    process.exitCode = 1;
    process.disconnect();
  }
});
report();
