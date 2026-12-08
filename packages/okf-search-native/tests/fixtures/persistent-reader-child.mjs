import { openPersistentReader } from "okf-search-native";

const reader = await openPersistentReader(process.argv[2]);
process.on("message", async (message) => {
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
process.send({ total: reader.stats().logical.documents.total, hits: reader.search("independentneedle") });
