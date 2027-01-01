import { clsx } from "clsx";
import { AlertTriangle, Languages, Loader2, RefreshCw, RotateCcw } from "lucide-react";
import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useOptionalToast } from "@/components/ui/toast";
import type { Messages } from "./en";

export type { Messages };
export type Locale = "en" | "zh-CN";

const STORAGE_KEY = "fc-locale";

function detectInitialLocale(): Locale {
  if (typeof window === "undefined") return "en";
  try {
    const saved = window.localStorage.getItem(STORAGE_KEY);
    if (saved === "en" || saved === "zh-CN") {
      return saved;
    }
  } catch {
    // Ignore storage access errors in restricted webviews
  }
  const candidates =
    typeof navigator !== "undefined"
      ? navigator.languages?.length
        ? navigator.languages
        : [navigator.language]
      : [];
  for (const lang of candidates) {
    if (lang && lang.toLowerCase().startsWith("zh")) {
      return "zh-CN";
    }
  }
  return "en";
}

let activeLocale: Locale = detectInitialLocale();

const catalogCache = new Map<Locale, Messages>();
const pendingLoads = new Map<Locale, Promise<Messages>>();

async function importLocaleCatalog(locale: Locale): Promise<Messages> {
  if (locale === "zh-CN") {
    const mod = await import("./zh");
    return mod.zhCN;
  }
  const mod = await import("./en");
  return mod.en;
}

export async function loadLocaleMessages(locale: Locale): Promise<Messages> {
  const cached = catalogCache.get(locale);
  if (cached) {
    return cached;
  }

  const inflight = pendingLoads.get(locale);
  if (inflight) {
    return inflight;
  }

  const promise = (async () => {
    try {
      const messages = await importLocaleCatalog(locale);
      catalogCache.set(locale, messages);
      return messages;
    } catch {
      // Retry once to recover from transient chunk fetch failures
      await new Promise((resolve) => setTimeout(resolve, 200));
      const messages = await importLocaleCatalog(locale);
      catalogCache.set(locale, messages);
      return messages;
    }
  })().finally(() => {
    pendingLoads.delete(locale);
  });

  pendingLoads.set(locale, promise);
  return promise;
}

export async function initI18n(): Promise<Messages> {
  return loadLocaleMessages(activeLocale);
}

export function getCurrentLocale(): Locale {
  return activeLocale;
}

export interface FallbackMessages {
  loading: string;
  loadFailedTitle: string;
  loadFailedDesc: string;
  reloadPage: string;
  retry: string;
}

const FALLBACK_MESSAGES: Record<Locale, FallbackMessages> = {
  en: {
    loading: "Loading FeedCourier…",
    loadFailedTitle: "Failed to load FeedCourier resources",
    loadFailedDesc:
      "The application files could not be loaded. If FeedCourier was recently updated, reload the page to fetch the latest version.",
    reloadPage: "Reload Page",
    retry: "Retry",
  },
  "zh-CN": {
    loading: "正在加载 FeedCourier…",
    loadFailedTitle: "无法加载 FeedCourier 资源",
    loadFailedDesc:
      "未能加载应用资源。如果 FeedCourier 刚刚完成更新，请刷新页面以获取最新版本。",
    reloadPage: "刷新页面",
    retry: "重试",
  },
};

export function getFallbackMessages(
  locale: Locale = activeLocale,
): FallbackMessages {
  return FALLBACK_MESSAGES[locale] ?? FALLBACK_MESSAGES.en;
}

export function LocaleLoadingScreen({
  locale = getCurrentLocale(),
}: {
  locale?: Locale;
}) {
  const fallback = getFallbackMessages(locale);
  return (
    <div className="flex min-h-screen items-center justify-center bg-zinc-50 text-zinc-900 dark:bg-zinc-950 dark:text-zinc-100">
      <div
        role="status"
        aria-live="polite"
        className="flex items-center gap-2.5 text-xs text-zinc-600 dark:text-zinc-400"
      >
        <Loader2 className="h-4 w-4 animate-spin" aria-hidden="true" />
        <span>{fallback.loading}</span>
      </div>
    </div>
  );
}

export function LocaleLoadErrorCard({
  locale = getCurrentLocale(),
  onReload,
  onRetry,
}: {
  locale?: Locale;
  onReload: () => void;
  onRetry: () => void;
}) {
  const fallback = getFallbackMessages(locale);
  return (
    <div className="flex min-h-screen items-center justify-center bg-zinc-50 p-6 text-zinc-900 dark:bg-zinc-950 dark:text-zinc-100">
      <div
        role="alert"
        className="w-full max-w-md space-y-4 rounded-lg border border-rose-200 bg-white p-5 shadow-xs dark:border-rose-900/60 dark:bg-zinc-900"
      >
        <div className="flex items-start gap-3">
          <AlertTriangle
            className="mt-0.5 h-5 w-5 shrink-0 text-rose-600 dark:text-rose-400"
            aria-hidden="true"
          />
          <div className="min-w-0 space-y-1">
            <h1 className="text-sm font-semibold text-zinc-900 dark:text-zinc-100">
              {fallback.loadFailedTitle}
            </h1>
            <p className="text-xs leading-relaxed text-zinc-600 dark:text-zinc-400">
              {fallback.loadFailedDesc}
            </p>
          </div>
        </div>
        <div className="flex flex-wrap items-center justify-end gap-2">
          <button
            type="button"
            onClick={onRetry}
            className="inline-flex h-8 cursor-pointer items-center justify-center gap-1.5 rounded-md border border-zinc-200 bg-white px-2.5 text-xs font-medium text-zinc-800 transition-colors hover:bg-zinc-50 focus-visible:ring-2 focus-visible:ring-zinc-400 focus-visible:outline-none dark:border-zinc-700 dark:bg-zinc-800 dark:text-zinc-100 dark:hover:bg-zinc-700"
          >
            <RefreshCw className="h-3.5 w-3.5" aria-hidden="true" />
            <span>{fallback.retry}</span>
          </button>
          <button
            type="button"
            onClick={onReload}
            className="inline-flex h-8 cursor-pointer items-center justify-center gap-1.5 rounded-md bg-zinc-900 px-2.5 text-xs font-medium text-zinc-50 shadow-xs transition-colors hover:bg-zinc-800 focus-visible:ring-2 focus-visible:ring-zinc-400 focus-visible:outline-none dark:bg-zinc-100 dark:text-zinc-900 dark:hover:bg-zinc-200"
          >
            <RotateCcw className="h-3.5 w-3.5" aria-hidden="true" />
            <span>{fallback.reloadPage}</span>
          </button>
        </div>
      </div>
    </div>
  );
}

export function getMessages(locale: Locale = activeLocale): Messages {
  const direct = catalogCache.get(locale);
  if (direct) {
    return direct;
  }
  const fallback =
    catalogCache.get(activeLocale) ?? catalogCache.values().next().value;
  if (fallback) {
    return fallback;
  }
  throw new Error(
    "Locale catalog not loaded. Ensure initI18n() completes before calling getMessages().",
  );
}

interface I18nContextValue {
  locale: Locale;
  isSwitchingLocale: boolean;
  setLocale: (next: Locale) => Promise<boolean>;
  toggleLocale: () => Promise<boolean>;
  m: Messages;
}

const I18nContext = createContext<I18nContextValue | null>(null);

export function I18nProvider({ children }: { children: ReactNode }) {
  const [locale, setLocaleState] = useState<Locale>(activeLocale);
  const [messages, setMessages] = useState<Messages | null>(
    () => catalogCache.get(activeLocale) ?? null,
  );
  const [loadFailed, setLoadFailed] = useState(false);
  const [isSwitchingLocale, setIsSwitchingLocale] = useState(false);
  const [retryNonce, setRetryNonce] = useState(0);
  const requestIdRef = useRef(0);

  useEffect(() => {
    if (messages) return;
    let cancelled = false;
    setLoadFailed(false);
    loadLocaleMessages(locale)
      .then((loaded) => {
        if (!cancelled) {
          setMessages(loaded);
        }
      })
      .catch((err) => {
        console.error("[FeedCourier i18n] Failed to load locale catalog:", err);
        if (!cancelled) {
          setLoadFailed(true);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [locale, messages, retryNonce]);

  const applyLocale = useCallback(async (next: Locale): Promise<boolean> => {
    const requestId = ++requestIdRef.current;
    const cached = catalogCache.get(next);
    if (cached) {
      activeLocale = next;
      setLocaleState(next);
      setMessages(cached);
      setIsSwitchingLocale(false);
      try {
        window.localStorage.setItem(STORAGE_KEY, next);
      } catch {
        // Ignore storage access errors
      }
      return true;
    }

    setIsSwitchingLocale(true);
    try {
      const loaded = await loadLocaleMessages(next);
      if (requestId !== requestIdRef.current) {
        return true;
      }
      activeLocale = next;
      setLocaleState(next);
      setMessages(loaded);
      try {
        window.localStorage.setItem(STORAGE_KEY, next);
      } catch {
        // Ignore storage access errors
      }
      return true;
    } catch (err) {
      console.error(
        `[FeedCourier i18n] Failed to switch locale to ${next}:`,
        err,
      );
      return requestId !== requestIdRef.current;
    } finally {
      if (requestId === requestIdRef.current) {
        setIsSwitchingLocale(false);
      }
    }
  }, []);

  const setLocale = useCallback(
    (next: Locale) => applyLocale(next),
    [applyLocale],
  );

  const toggleLocale = useCallback(
    () => applyLocale(locale === "zh-CN" ? "en" : "zh-CN"),
    [locale, applyLocale],
  );

  useEffect(() => {
    if (!messages) return;
    activeLocale = locale;
    document.documentElement.lang = locale;
    document.title = messages.locale.consoleTitle;
  }, [locale, messages]);

  const value = useMemo<I18nContextValue | null>(
    () =>
      messages
        ? {
            locale,
            isSwitchingLocale,
            setLocale,
            toggleLocale,
            m: messages,
          }
        : null,
    [locale, isSwitchingLocale, setLocale, toggleLocale, messages],
  );

  if (!value) {
    const currentLocale = getCurrentLocale();
    if (loadFailed) {
      return (
        <LocaleLoadErrorCard
          locale={currentLocale}
          onReload={() => window.location.reload()}
          onRetry={() => {
            setLoadFailed(false);
            setRetryNonce((n) => n + 1);
          }}
        />
      );
    }

    return <LocaleLoadingScreen locale={currentLocale} />;
  }

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
}

export function useI18n(): I18nContextValue {
  const ctx = useContext(I18nContext);
  if (!ctx) {
    throw new Error("useI18n must be used within an I18nProvider");
  }
  return ctx;
}

export function LocaleSwitchButton({ className }: { className?: string }) {
  const { toggleLocale, isSwitchingLocale, m } = useI18n();
  const toast = useOptionalToast();

  const handleClick = async () => {
    if (isSwitchingLocale) return;
    const ok = await toggleLocale();
    if (!ok) {
      toast?.error(m.locale.switchFailedTitle, m.locale.switchFailedDesc);
    }
  };

  return (
    <button
      type="button"
      onClick={() => {
        void handleClick();
      }}
      disabled={isSwitchingLocale}
      aria-busy={isSwitchingLocale}
      title={m.locale.switchTitle}
      aria-label={m.locale.switchTitle}
      className={clsx(
        "inline-flex cursor-pointer items-center justify-center gap-1.5 rounded-md border border-zinc-200 bg-white px-2.5 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 focus-visible:ring-2 focus-visible:ring-zinc-400 focus-visible:outline-none disabled:cursor-not-allowed disabled:opacity-60 dark:border-zinc-800 dark:bg-zinc-900 dark:text-zinc-300 dark:hover:bg-zinc-800",
        className,
      )}
    >
      {isSwitchingLocale ? (
        <Loader2
          className="h-3.5 w-3.5 animate-spin text-zinc-500 dark:text-zinc-400"
          aria-hidden="true"
        />
      ) : (
        <Languages
          className="h-3.5 w-3.5 text-zinc-500 dark:text-zinc-400"
          aria-hidden="true"
        />
      )}
      <span>{m.locale.switchLabel}</span>
    </button>
  );
}
