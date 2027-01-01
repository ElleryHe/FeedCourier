import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const WEB_ROOT = path.resolve(__dirname, "..");

let viteServer;
let i18nMod;
let enMod;
let zhMod;
let errorBoundaryMod;

before(async () => {
  viteServer = await createServer({
    root: WEB_ROOT,
    server: { middlewareMode: true, hmr: false, ws: false },
    appType: "custom",
    logLevel: "error",
  });
  i18nMod = await viteServer.ssrLoadModule("/src/i18n/index.tsx");
  enMod = await viteServer.ssrLoadModule("/src/i18n/en.ts");
  zhMod = await viteServer.ssrLoadModule("/src/i18n/zh.ts");
  errorBoundaryMod = await viteServer.ssrLoadModule(
    "/src/components/ui/ErrorBoundary.tsx",
  );
});

after(async () => {
  if (viteServer) {
    await viteServer.close();
  }
});

describe("Inline bilingual fallback helpers and screens", () => {
  it("provides distinct English and Simplified Chinese fallback messages", () => {
    const enFallback = i18nMod.getFallbackMessages("en");
    const zhFallback = i18nMod.getFallbackMessages("zh-CN");

    assert.equal(enFallback.reloadPage, "Reload Page");
    assert.equal(enFallback.retry, "Retry");
    assert.match(enFallback.loading, /Loading FeedCourier/);
    assert.match(enFallback.loadFailedTitle, /Failed to load/);

    assert.equal(zhFallback.reloadPage, "刷新页面");
    assert.equal(zhFallback.retry, "重试");
    assert.match(zhFallback.loading, /正在加载 FeedCourier/);
    assert.match(zhFallback.loadFailedTitle, /无法加载/);
  });

  it("renders LocaleLoadingScreen with role=status, aria-live=polite, and localized text", () => {
    const enHtml = renderToStaticMarkup(
      React.createElement(i18nMod.LocaleLoadingScreen, { locale: "en" }),
    );
    assert.match(enHtml, /role="status"/);
    assert.match(enHtml, /aria-live="polite"/);
    assert.match(enHtml, /Loading FeedCourier/);

    const zhHtml = renderToStaticMarkup(
      React.createElement(i18nMod.LocaleLoadingScreen, { locale: "zh-CN" }),
    );
    assert.match(zhHtml, /role="status"/);
    assert.match(zhHtml, /aria-live="polite"/);
    assert.match(zhHtml, /正在加载 FeedCourier/);
  });

  it("renders LocaleLoadErrorCard with role=alert and both Reload Page and Retry buttons", () => {
    const noop = () => {};
    const enHtml = renderToStaticMarkup(
      React.createElement(i18nMod.LocaleLoadErrorCard, {
        locale: "en",
        onReload: noop,
        onRetry: noop,
      }),
    );
    assert.match(enHtml, /role="alert"/);
    assert.match(enHtml, /Failed to load FeedCourier resources/);
    assert.match(enHtml, /Reload Page/);
    assert.match(enHtml, /Retry/);

    const zhHtml = renderToStaticMarkup(
      React.createElement(i18nMod.LocaleLoadErrorCard, {
        locale: "zh-CN",
        onReload: noop,
        onRetry: noop,
      }),
    );
    assert.match(zhHtml, /role="alert"/);
    assert.match(zhHtml, /无法加载 FeedCourier 资源/);
    assert.match(zhHtml, /刷新页面/);
    assert.match(zhHtml, /重试/);
  });
});

describe("Bilingual catalog key additions", () => {
  it("defines all required keys in both en and zh-CN catalogs", () => {
    for (const [label, catalog] of [
      ["en", enMod.en],
      ["zh-CN", zhMod.zhCN],
    ]) {
      assert.ok(catalog.shell.loadingView, `${label}: shell.loadingView`);
      assert.ok(
        catalog.locale.switchFailedTitle,
        `${label}: locale.switchFailedTitle`,
      );
      assert.ok(
        catalog.locale.switchFailedDesc,
        `${label}: locale.switchFailedDesc`,
      );
      assert.ok(
        catalog.common.chunkErrorTitle,
        `${label}: common.chunkErrorTitle`,
      );
      assert.ok(
        catalog.common.chunkErrorDesc,
        `${label}: common.chunkErrorDesc`,
      );
    }
  });
});

describe("ErrorBoundary chunk error detection", () => {
  it("detects dynamic import and chunk-load errors across browsers", () => {
    const chunkErrors = [
      Object.assign(new Error("Loading chunk 42 failed"), {
        name: "ChunkLoadError",
      }),
      new TypeError(
        "Failed to fetch dynamically imported module: https://example.com/assets/PluginsView-abc123.js",
      ),
      new TypeError(
        "error loading dynamically imported module: https://example.com/assets/TasksView-xyz.js",
      ),
      new TypeError("Importing a module script failed."),
      new Error("Loading CSS chunk 7 failed."),
      new Error("Unable to preload CSS for /assets/index-123.css"),
    ];

    for (const err of chunkErrors) {
      assert.equal(
        errorBoundaryMod.isChunkLoadError(err),
        true,
        `Expected chunk error to be detected: ${err.message}`,
      );
    }
  });

  it("does not misclassify ordinary rendering errors as chunk errors", () => {
    const regularErrors = [
      new TypeError("Cannot read properties of undefined (reading 'id')"),
      new RangeError("Invalid time value"),
      new Error("Network timeout"),
      null,
      undefined,
    ];

    for (const err of regularErrors) {
      assert.equal(
        errorBoundaryMod.isChunkLoadError(err),
        false,
        `Expected non-chunk error not to be detected: ${String(err)}`,
      );
    }
  });
});
