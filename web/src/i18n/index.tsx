import { clsx } from "clsx";
import { Languages, Loader2 } from "lucide-react";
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
  setLocale: (next: Locale) => void;
  toggleLocale: () => void;
  m: Messages;
}

const I18nContext = createContext<I18nContextValue | null>(null);

export function I18nProvider({ children }: { children: ReactNode }) {
  const [locale, setLocaleState] = useState<Locale>(activeLocale);
  const [messages, setMessages] = useState<Messages | null>(
    () => catalogCache.get(activeLocale) ?? null,
  );
  const [loadFailed, setLoadFailed] = useState(false);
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

  const applyLocale = useCallback((next: Locale) => {
    const requestId = ++requestIdRef.current;
    const cached = catalogCache.get(next);
    if (cached) {
      activeLocale = next;
      setLocaleState(next);
      setMessages(cached);
      try {
        window.localStorage.setItem(STORAGE_KEY, next);
      } catch {
        // Ignore storage access errors
      }
      return;
    }

    void loadLocaleMessages(next)
      .then((loaded) => {
        if (requestId !== requestIdRef.current) return;
        activeLocale = next;
        setLocaleState(next);
        setMessages(loaded);
        try {
          window.localStorage.setItem(STORAGE_KEY, next);
        } catch {
          // Ignore storage access errors
        }
      })
      .catch((err) => {
        console.error(
          `[FeedCourier i18n] Failed to switch locale to ${next}:`,
          err,
        );
      });
  }, []);

  const setLocale = useCallback(
    (next: Locale) => {
      applyLocale(next);
    },
    [applyLocale],
  );

  const toggleLocale = useCallback(() => {
    applyLocale(locale === "zh-CN" ? "en" : "zh-CN");
  }, [locale, applyLocale]);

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
            setLocale,
            toggleLocale,
            m: messages,
          }
        : null,
    [locale, setLocale, toggleLocale, messages],
  );

  if (!value) {
    if (loadFailed) {
      return (
        <div className="flex min-h-screen items-center justify-center bg-zinc-50 p-6 text-zinc-900 dark:bg-zinc-950 dark:text-zinc-100">
          <button
            type="button"
            onClick={() => {
              setLoadFailed(false);
              setRetryNonce((n) => n + 1);
            }}
            className="inline-flex cursor-pointer items-center gap-2 rounded-md border border-zinc-200 bg-white px-3 py-1.5 text-xs font-medium text-zinc-700 hover:bg-zinc-50 dark:border-zinc-800 dark:bg-zinc-900 dark:text-zinc-300 dark:hover:bg-zinc-800"
          >
            Retry
          </button>
        </div>
      );
    }

    return (
      <div className="flex min-h-screen items-center justify-center bg-zinc-50 text-zinc-900 dark:bg-zinc-950 dark:text-zinc-100">
        <div className="flex items-center gap-2.5 text-xs text-zinc-500">
          <Loader2 className="h-4 w-4 animate-spin" />
        </div>
      </div>
    );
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
  const { toggleLocale, m } = useI18n();
  return (
    <button
      type="button"
      onClick={toggleLocale}
      title={m.locale.switchTitle}
      aria-label={m.locale.switchTitle}
      className={clsx(
        "inline-flex cursor-pointer items-center justify-center gap-1.5 rounded-md border border-zinc-200 bg-white px-2.5 py-1.5 text-xs font-medium text-zinc-700 hover:bg-zinc-50 dark:border-zinc-800 dark:bg-zinc-900 dark:text-zinc-300 dark:hover:bg-zinc-800",
        className,
      )}
    >
      <Languages className="h-3.5 w-3.5 text-zinc-500 dark:text-zinc-400" />
      <span>{m.locale.switchLabel}</span>
    </button>
  );
}
