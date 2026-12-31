import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const distDir = path.resolve(__dirname, "../dist");
const assetsDir = path.join(distDir, "assets");
const indexHtmlPath = path.join(distDir, "index.html");

const MAX_CHUNK_BYTES = 500_000; // Strictly below Vite's 500 kB chunk warning threshold
const EXPECTED_LOCALE_CHUNKS = ["en", "zh"];
const EXPECTED_VIEW_CHUNKS = [
  "AuthGateView",
  "ChannelsView",
  "FeedsView",
  "OverviewView",
  "PluginsView",
  "RoutesView",
  "SettingsView",
  "TasksView",
];

assert.ok(
  fs.existsSync(indexHtmlPath),
  `Missing ${indexHtmlPath}. Run "pnpm --dir web build" before verifying chunks.`,
);
assert.ok(
  fs.existsSync(assetsDir),
  `Missing ${assetsDir}. Run "pnpm --dir web build" before verifying chunks.`,
);

const indexHtml = fs.readFileSync(indexHtmlPath, "utf8");
const entryMatch = indexHtml.match(
  /<script[^>]+type="module"[^>]+src="\/assets\/([^"]+\.js)"/,
);
assert.ok(
  entryMatch,
  `Could not locate module entry script in ${indexHtmlPath}`,
);
const entryFile = entryMatch[1];

const jsFiles = fs
  .readdirSync(assetsDir)
  .filter((name) => name.endsWith(".js"))
  .map((name) => {
    const fullPath = path.join(assetsDir, name);
    const size = fs.statSync(fullPath).size;
    return { name, fullPath, size };
  })
  .sort((a, b) => b.size - a.size);

assert.ok(jsFiles.length > 1, "Expected multiple JS chunks, found only 1.");

const entryChunk = jsFiles.find((f) => f.name === entryFile);
assert.ok(entryChunk, `Entry chunk ${entryFile} not found in ${assetsDir}`);

assert.ok(
  entryChunk.size < MAX_CHUNK_BYTES,
  `Entry chunk ${entryChunk.name} is ${(entryChunk.size / 1000).toFixed(2)} kB, which is not strictly below 500 kB.`,
);

const largestChunk = jsFiles[0];
assert.ok(
  largestChunk.size < MAX_CHUNK_BYTES,
  `Largest chunk ${largestChunk.name} is ${(largestChunk.size / 1000).toFixed(2)} kB, which is not strictly below 500 kB.`,
);

// Verify separate hashed chunks exist for both locale catalogs and are not inlined into the entry chunk
const entrySource = fs.readFileSync(entryChunk.fullPath, "utf8");
for (const localeName of EXPECTED_LOCALE_CHUNKS) {
  const pattern = new RegExp(`^${localeName}-[A-Za-z0-9_-]+\\.js$`);
  const chunk = jsFiles.find((f) => pattern.test(f.name));
  assert.ok(
    chunk,
    `Expected a separate hashed locale chunk matching ${pattern} in ${assetsDir}. Static locale import may have been restored.`,
  );
  assert.ok(
    chunk.size > 10_000,
    `Locale chunk ${chunk.name} is unexpectedly small (${chunk.size} B); catalog may have been inlined.`,
  );
}

// Guard against static locale strings leaking into the entry bundle
assert.ok(
  !entrySource.includes("Connecting to FeedCourier"),
  "English locale strings were found inside the entry chunk; static ./en import may have been restored.",
);
assert.ok(
  !entrySource.includes("正在连接 FeedCourier"),
  "Chinese locale strings were found inside the entry chunk; static ./zh import may have been restored.",
);

// Verify separate hashed chunks exist for all 8 lazy views
for (const viewName of EXPECTED_VIEW_CHUNKS) {
  const pattern = new RegExp(`^${viewName}-[A-Za-z0-9_-]+\\.js$`);
  const chunk = jsFiles.find((f) => pattern.test(f.name));
  assert.ok(
    chunk,
    `Expected a separate hashed view chunk matching ${pattern} in ${assetsDir}. Static view import may have been restored.`,
  );
}

console.log("Bundle split verification passed:");
console.log(
  `  Entry chunk:   ${entryChunk.name} (${(entryChunk.size / 1000).toFixed(2)} kB raw)`,
);
console.log(
  `  Largest chunk: ${largestChunk.name} (${(largestChunk.size / 1000).toFixed(2)} kB raw)`,
);
console.log(`  Total JS chunks: ${jsFiles.length}`);
