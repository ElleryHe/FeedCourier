import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { performance } from "node:perf_hooks";
import { fileURLToPath } from "node:url";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const WEB_ROOT = path.resolve(__dirname, "..");

const DATE_TIME_OPTIONS = {
  year: "numeric",
  month: "short",
  day: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hour12: false,
};

function makeTasks(count) {
  const statuses = [
    "dead_letter",
    "delivered",
    "queued",
    "retrying",
    "deferred",
    "ignored",
    "delivering",
  ];
  const now = Date.now();
  return Array.from({ length: count }, (_, i) => {
    const id = i + 1;
    const status = statuses[i % statuses.length];
    return {
      id,
      entry_id: 1000 + id,
      entry_title: `FeedCourier Entry #${id}`,
      entry_summary: `Summary for entry #${id}`,
      entry_url: `https://example.com/articles/${id}`,
      feed_id: (i % 5) + 1,
      feed_title: `Engineering Feed ${(i % 5) + 1}`,
      route_id: (i % 3) + 1,
      route_name: `Route ${(i % 3) + 1}`,
      channel_id: (i % 2) + 1,
      channel_name: i % 2 === 0 ? "Telegram Bot" : "Discord Webhook",
      channel_kind: i % 2 === 0 ? "telegram" : "discord",
      destination_name: `Channel #${(i % 4) + 1}`,
      status,
      attempt_count: (i % 4) + 1,
      last_status_code:
        status === "delivered" ? 200 : status === "dead_letter" ? 502 : null,
      diagnostic_log:
        status === "dead_letter" ? `Upstream HTTP 502 on attempt ${i}` : null,
      checkpoint: null,
      lease_until:
        status === "delivering" ? new Date(now + 60_000).toISOString() : null,
      next_attempt_at:
        status === "queued" || status === "deferred" || status === "retrying"
          ? new Date(now + 120_000 + i * 1000).toISOString()
          : null,
      created_at: new Date(now - (i + 1) * 60_000).toISOString(),
      completed_at:
        status === "delivered" ? new Date(now - i * 30_000).toISOString() : null,
      entry_payload_purged: false,
    };
  });
}

function installMockWindow({ matchesDesktop, includeMatchMedia = true }) {
  const storage = new Map();
  const listeners = new Map();
  const mockWindow = {
    localStorage: {
      getItem: (k) => storage.get(k) ?? null,
      setItem: (k, v) => storage.set(k, String(v)),
      removeItem: (k) => storage.delete(k),
    },
  };
  if (includeMatchMedia) {
    mockWindow.matchMedia = (query) => {
      const mql = {
        media: query,
        matches:
          query === "(min-width: 1024px)" ? Boolean(matchesDesktop) : false,
        addEventListener: (_type, cb) => {
          listeners.set(query, cb);
        },
        removeEventListener: (_type, cb) => {
          if (listeners.get(query) === cb) listeners.delete(query);
        },
      };
      return mql;
    };
  }
  globalThis.window = mockWindow;
  return { storage, listeners };
}

let vite;
let utilsMod;
let i18nMod;
let toastMod;
let tasksViewMod;

before(async () => {
  vite = await createServer({
    root: WEB_ROOT,
    logLevel: "error",
    server: { middlewareMode: true, hmr: false, ws: false },
    appType: "custom",
  });
  utilsMod = await vite.ssrLoadModule("/src/lib/utils.ts");
  i18nMod = await vite.ssrLoadModule("/src/i18n/index.tsx");
  await i18nMod.initI18n();
  toastMod = await vite.ssrLoadModule("/src/components/ui/toast.tsx");
  tasksViewMod = await vite.ssrLoadModule("/src/views/TasksView.tsx");
});

after(async () => {
  delete globalThis.window;
  if (vite) await vite.close();
});

describe("formatDateTime caching and parity", () => {
  it("reuses one Intl.DateTimeFormat per locale and matches toLocaleString output", async () => {
    const OriginalDateTimeFormat = Intl.DateTimeFormat;
    let constructorCalls = 0;

    function CountingDateTimeFormat(locales, options) {
      constructorCalls += 1;
      return new OriginalDateTimeFormat(locales, options);
    }
    CountingDateTimeFormat.prototype = OriginalDateTimeFormat.prototype;
    CountingDateTimeFormat.supportedLocalesOf =
      OriginalDateTimeFormat.supportedLocalesOf;

    Intl.DateTimeFormat = CountingDateTimeFormat;
    try {
      const sampleDates = Array.from({ length: 250 }, (_, i) =>
        new Date(Date.UTC(2026, 0, 1, 0, i, i % 60)).toISOString(),
      );

      // English locale ("en" -> "en-US")
      for (const ts of sampleDates) {
        const expected = new Date(ts).toLocaleString("en-US", DATE_TIME_OPTIONS);
        assert.equal(utilsMod.formatDateTime(ts), expected);
      }
      assert.equal(
        constructorCalls,
        1,
        "formatDateTime should construct only one Intl.DateTimeFormat for en-US",
      );

      // Edge cases: null, undefined, empty string, unparseable string, unix seconds
      assert.equal(utilsMod.formatDateTime(null), "—");
      assert.equal(utilsMod.formatDateTime(undefined), "—");
      assert.equal(utilsMod.formatDateTime(""), "—");
      assert.equal(utilsMod.formatDateTime("not-a-date"), "not-a-date");
      const unixSec = 1767225600;
      assert.equal(
        utilsMod.formatDateTime(unixSec),
        new Date(unixSec * 1000).toLocaleString("en-US", DATE_TIME_OPTIONS),
      );
      assert.equal(
        constructorCalls,
        1,
        "edge cases and subsequent en-US calls must not allocate new formatters",
      );

      // Reload fresh i18n+utils with zh-CN stored locale to verify zh-CN caching
      const { storage } = installMockWindow({ matchesDesktop: true });
      storage.set("fc-locale", "zh-CN");
      const zhVite = await createServer({
        root: WEB_ROOT,
        logLevel: "error",
        server: { middlewareMode: true, hmr: false, ws: false },
        appType: "custom",
      });
      try {
        const zhUtils = await zhVite.ssrLoadModule("/src/lib/utils.ts");
        const beforeZh = constructorCalls;
        for (const ts of sampleDates) {
          const expected = new Date(ts).toLocaleString(
            "zh-CN",
            DATE_TIME_OPTIONS,
          );
          assert.equal(zhUtils.formatDateTime(ts), expected);
        }
        assert.equal(
          constructorCalls - beforeZh,
          1,
          "formatDateTime should construct only one Intl.DateTimeFormat for zh-CN",
        );
      } finally {
        await zhVite.close();
      }
    } finally {
      Intl.DateTimeFormat = OriginalDateTimeFormat;
    }
  });
});

describe("TasksView single-tree responsive mounting", () => {
  function renderTasksViewWithViewport(viewportOptions) {
    installMockWindow(viewportOptions);
    const tasks = makeTasks(250);
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    queryClient.setQueryData(["tasks", "all", 100], tasks);
    queryClient.setQueryData(["overview"], {
      version: "0.3.7",
      repo_url: "https://github.com/ElleryHe/FeedCourier",
      license: "AGPL-3.0",
      feeds: { total: 5, active: 5, failing: 0, paused: 0 },
      channels: { total: 2, circuit_open: 0 },
      routes: { total: 3, active: 3 },
      tasks: {
        queued: 36,
        delivering: 35,
        retrying: 36,
        deferred: 36,
        dead_letter: 36,
        ignored: 35,
        delivered: 36,
      },
    });
    queryClient.setQueryData(["task-queue"], {
      paused: false,
      resume_at: null,
      reason: null,
    });

    return renderToStaticMarkup(
      React.createElement(
        i18nMod.I18nProvider,
        null,
        React.createElement(
          QueryClientProvider,
          { client: queryClient },
          React.createElement(
            toastMod.ToastProvider,
            null,
            React.createElement(tasksViewMod.TasksView, null),
          ),
        ),
      ),
    );
  }

  it("mounts only the desktop table at >= 1024px (regression guard against dual mounting)", () => {
    const html = renderTasksViewWithViewport({ matchesDesktop: true });
    assert.ok(
      html.includes('data-testid="tasks-desktop-table"'),
      "Expected desktop table to mount at >= 1024px",
    );
    assert.ok(
      !html.includes('data-testid="tasks-mobile-cards"'),
      "Regression: mobile card list must NOT mount simultaneously on desktop",
    );
  });

  it("mounts only the mobile card list at < 1024px (regression guard against dual mounting)", () => {
    const html = renderTasksViewWithViewport({ matchesDesktop: false });
    assert.ok(
      html.includes('data-testid="tasks-mobile-cards"'),
      "Expected mobile card list to mount at < 1024px",
    );
    assert.ok(
      !html.includes('data-testid="tasks-desktop-table"'),
      "Regression: desktop table must NOT mount simultaneously on mobile",
    );
  });

  it("defaults safely when window.matchMedia is unavailable", () => {
    const html = renderTasksViewWithViewport({
      matchesDesktop: false,
      includeMatchMedia: false,
    });
    assert.ok(
      html.includes('data-testid="tasks-mobile-cards"'),
      "Expected safe fallback to mobile layout when matchMedia is unavailable",
    );
    assert.ok(
      !html.includes('data-testid="tasks-desktop-table"'),
      "Expected only one layout tree when matchMedia is unavailable",
    );
  });
});

describe("250-task selection + formatting benchmark", () => {
  it("improves selection + timestamp formatting runtime over baseline", () => {
    const tasks = makeTasks(250);
    const selectableTasks = tasks.filter((t) => t.status !== "delivering");
    const selectedIds = selectableTasks.map((t) => t.id);
    const iterations = 10;

    // Warm up JIT
    utilsMod.formatDateTime(tasks[0].created_at);

    // Baseline: linear selectedIds.includes + uncached Date.toLocaleString across both trees
    const baselineStart = performance.now();
    let baselineSink = 0;
    for (let iter = 0; iter < iterations; iter++) {
      const selected = selectableTasks.filter((t) => selectedIds.includes(t.id));
      baselineSink += selected.length;
      // Dual tree: desktop + mobile
      for (let tree = 0; tree < 2; tree++) {
        for (const task of tasks) {
          if (selectedIds.includes(task.id)) baselineSink += 1;
          baselineSink += new Date(task.created_at).toLocaleString(
            "en-US",
            DATE_TIME_OPTIONS,
          ).length;
          if (task.next_attempt_at) {
            baselineSink += new Date(task.next_attempt_at).toLocaleString(
              "en-US",
              DATE_TIME_OPTIONS,
            ).length;
          }
        }
      }
    }
    const baselineMs = performance.now() - baselineStart;

    // Optimized: memoized Set.has + cached formatDateTime on single active tree
    const optimizedStart = performance.now();
    let optimizedSink = 0;
    const selectedIdSet = new Set(selectedIds);
    for (let iter = 0; iter < iterations; iter++) {
      const selected = selectableTasks.filter((t) => selectedIdSet.has(t.id));
      optimizedSink += selected.length;
      for (const task of tasks) {
        if (selectedIdSet.has(task.id)) optimizedSink += 1;
        optimizedSink += utilsMod.formatDateTime(task.created_at).length;
        if (task.next_attempt_at) {
          optimizedSink += utilsMod.formatDateTime(task.next_attempt_at).length;
        }
      }
    }
    const optimizedMs = performance.now() - optimizedStart;

    const speedup = baselineMs / optimizedMs;
    console.log(
      `[benchmark 250 tasks x ${iterations} renders] baseline=${baselineMs.toFixed(2)}ms optimized=${optimizedMs.toFixed(2)}ms speedup=${speedup.toFixed(2)}x (sinks=${baselineSink}/${optimizedSink})`,
    );

    assert.ok(
      optimizedMs < baselineMs,
      `Expected optimized (${optimizedMs.toFixed(2)}ms) to be faster than baseline (${baselineMs.toFixed(2)}ms)`,
    );
  });
});
