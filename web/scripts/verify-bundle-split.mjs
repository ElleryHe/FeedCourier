import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const distDir = path.resolve(__dirname, "../dist");
const assetsDir = path.join(distDir, "assets");
const indexHtmlPath = path.join(distDir, "index.html");

const MAX_CHUNK_BYTES = 500_000; // Strictly below Vite's 500 kB chunk warning threshold
const MAX_ENTRY_CHUNK_BYTES = 300_000; // Keep entry chunk lean with vendor code split out
const MAX_JS_CHUNKS = 22; // Guard against icon or helper micro-chunk proliferation
const MAX_VIEW_COLD_STATIC_IMPORTS = 4; // Prevent lazy-view cold request fan-out regressions
const MIN_VENDOR_CHUNK_BYTES = 5_000; // Ensure split vendor chunks are populated
const EXPECTED_VENDOR_CHUNKS = ["vendor-react", "vendor-query", "vendor-icons"];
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

const STATIC_IMPORT_RE =
  /(?:^|[;\n])import(?!\s*\()(?:\s*[^;"']*?\s*from\s*)?["']\.\/([^"']+\.js)["']/g;

function getStaticChunkImports(source) {
  const imports = new Set();
  for (const match of source.matchAll(STATIC_IMPORT_RE)) {
    imports.add(match[1]);
  }
  return imports;
}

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

const modulepreloadFiles = new Set(
  [
    ...indexHtml.matchAll(
      /<link[^>]+rel="modulepreload"[^>]+href="\/assets\/([^"]+\.js)"/g,
    ),
  ].map((match) => match[1]),
);
const initialLoadFiles = new Set([entryFile, ...modulepreloadFiles]);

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
assert.ok(
  jsFiles.length <= MAX_JS_CHUNKS,
  `Found ${jsFiles.length} JS chunks, exceeding the ceiling of ${MAX_JS_CHUNKS} (possible micro-chunk fragmentation).`,
);

const entryChunk = jsFiles.find((f) => f.name === entryFile);
assert.ok(entryChunk, `Entry chunk ${entryFile} not found in ${assetsDir}`);

assert.ok(
  entryChunk.size < MAX_ENTRY_CHUNK_BYTES,
  `Entry chunk ${entryChunk.name} is ${(entryChunk.size / 1000).toFixed(2)} kB, which is not strictly below ${MAX_ENTRY_CHUNK_BYTES / 1000} kB.`,
);

const largestChunk = jsFiles[0];
assert.ok(
  largestChunk.size < MAX_CHUNK_BYTES,
  `Largest chunk ${largestChunk.name} is ${(largestChunk.size / 1000).toFixed(2)} kB, which is not strictly below 500 kB.`,
);

// Verify separate hashed vendor chunks exist, have non-trivial size, and are modulepreloaded
const vendorChunks = [];
for (const vendorName of EXPECTED_VENDOR_CHUNKS) {
  const pattern = new RegExp(`^${vendorName}-[A-Za-z0-9_-]+\\.js$`);
  const chunk = jsFiles.find((f) => pattern.test(f.name));
  assert.ok(
    chunk,
    `Expected a separate hashed vendor chunk matching ${pattern} in ${assetsDir}. Check rolldownOptions.output.codeSplitting.groups.`,
  );
  assert.ok(
    chunk.size >= MIN_VENDOR_CHUNK_BYTES,
    `Vendor chunk ${chunk.name} is unexpectedly small (${chunk.size} B); expected at least ${MIN_VENDOR_CHUNK_BYTES} B.`,
  );
  assert.ok(
    modulepreloadFiles.has(chunk.name),
    `Vendor chunk ${chunk.name} is missing a <link rel="modulepreload"> tag in ${indexHtmlPath}.`,
  );
  vendorChunks.push(chunk);
}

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

// Verify separate hashed chunks exist for all 8 lazy views and do not fan out into excessive cold static imports
let maxViewColdImports = 0;
for (const viewName of EXPECTED_VIEW_CHUNKS) {
  const pattern = new RegExp(`^${viewName}-[A-Za-z0-9_-]+\\.js$`);
  const chunk = jsFiles.find((f) => pattern.test(f.name));
  assert.ok(
    chunk,
    `Expected a separate hashed view chunk matching ${pattern} in ${assetsDir}. Static view import may have been restored.`,
  );

  const viewSource = fs.readFileSync(chunk.fullPath, "utf8");
  const coldStaticImports = [...getStaticChunkImports(viewSource)].filter(
    (imported) => !initialLoadFiles.has(imported),
  );
  maxViewColdImports = Math.max(maxViewColdImports, coldStaticImports.length);
  assert.ok(
    coldStaticImports.length <= MAX_VIEW_COLD_STATIC_IMPORTS,
    `View chunk ${chunk.name} has ${coldStaticImports.length} cold static imports (${coldStaticImports.join(", ")}), exceeding the limit of ${MAX_VIEW_COLD_STATIC_IMPORTS}.`,
  );
}

console.log("Bundle split verification passed:");
console.log(
  `  Entry chunk:   ${entryChunk.name} (${(entryChunk.size / 1000).toFixed(2)} kB raw)`,
);
console.log(
  `  Largest chunk: ${largestChunk.name} (${(largestChunk.size / 1000).toFixed(2)} kB raw)`,
);
for (const chunk of vendorChunks) {
  console.log(
    `  Vendor chunk:  ${chunk.name} (${(chunk.size / 1000).toFixed(2)} kB raw)`,
  );
}
console.log(`  Total JS chunks: ${jsFiles.length} (max ${MAX_JS_CHUNKS})`);
console.log(
  `  Max lazy-view cold static imports: ${maxViewColdImports} (max ${MAX_VIEW_COLD_STATIC_IMPORTS})`,
);
