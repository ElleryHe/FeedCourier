import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { ApiError } from "@/api/client";
import { ErrorBoundary } from "@/components/ui/ErrorBoundary";
import { ToastProvider } from "@/components/ui/toast";
import {
  getCurrentLocale,
  I18nProvider,
  initI18n,
  LocaleLoadErrorCard,
  LocaleLoadingScreen,
} from "@/i18n";
import { App } from "./App";
import "./index.css";

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 5_000,
      refetchOnWindowFocus: false,
      retry: (failureCount, error) => {
        if (error instanceof ApiError && error.status === 401) {
          return false;
        }
        return failureCount < 1;
      },
    },
  },
});

const rootEl = document.getElementById("root");
if (!rootEl) {
  throw new Error("Root element #root not found");
}

const root = createRoot(rootEl);

function renderApp() {
  root.render(
    <StrictMode>
      <I18nProvider>
        <QueryClientProvider client={queryClient}>
          <ToastProvider>
            <ErrorBoundary scope="root">
              <App />
            </ErrorBoundary>
          </ToastProvider>
        </QueryClientProvider>
      </I18nProvider>
    </StrictMode>,
  );
}

async function bootstrap() {
  try {
    await initI18n();
    renderApp();
  } catch (err) {
    console.error("[FeedCourier] Failed to load initial locale catalog:", err);
    const locale = getCurrentLocale();
    document.documentElement.lang = locale;
    root.render(
      <LocaleLoadErrorCard
        locale={locale}
        onReload={() => window.location.reload()}
        onRetry={() => {
          root.render(<LocaleLoadingScreen locale={locale} />);
          void bootstrap();
        }}
      />,
    );
  }
}

void bootstrap();
