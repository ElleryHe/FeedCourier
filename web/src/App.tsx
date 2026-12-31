import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { AlertTriangle, Loader2, RefreshCw } from "lucide-react";
import {
  type ComponentType,
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { api, onUnauthorized } from "@/api/client";
import {
  DEFAULT_LICENSE,
  DEFAULT_REPO_URL,
  DEFAULT_VERSION,
  type FeedHealthStatus,
  type TaskStatus,
} from "@/api/types";
import {
  AppShell,
  type NavSection,
  useThemeMode,
} from "@/components/layout/AppShell";
import { ComplianceFooter } from "@/components/layout/ComplianceFooter";
import { ErrorBoundary } from "@/components/ui/ErrorBoundary";
import { Button, Card, CardContent } from "@/components/ui/primitives";
import { useToast } from "@/components/ui/toast";
import { LocaleSwitchButton, useI18n } from "@/i18n";
import { errorMessage } from "@/lib/utils";

// biome-ignore lint/suspicious/noExplicitAny: matches React.lazy<T extends ComponentType<any>>
function lazyWithRetry<T extends ComponentType<any>>(
  loader: () => Promise<{ default: T }>,
) {
  return lazy(async () => {
    try {
      return await loader();
    } catch {
      await new Promise((resolve) => setTimeout(resolve, 200));
      return await loader();
    }
  });
}

function createLazyViews() {
  return {
    AuthGateView: lazyWithRetry(() =>
      import("@/views/AuthGateView").then((mod) => ({
        default: mod.AuthGateView,
      })),
    ),
    ChannelsView: lazyWithRetry(() =>
      import("@/views/ChannelsView").then((mod) => ({
        default: mod.ChannelsView,
      })),
    ),
    FeedsView: lazyWithRetry(() =>
      import("@/views/FeedsView").then((mod) => ({
        default: mod.FeedsView,
      })),
    ),
    OverviewView: lazyWithRetry(() =>
      import("@/views/OverviewView").then((mod) => ({
        default: mod.OverviewView,
      })),
    ),
    PluginsView: lazyWithRetry(() =>
      import("@/views/PluginsView").then((mod) => ({
        default: mod.PluginsView,
      })),
    ),
    RoutesView: lazyWithRetry(() =>
      import("@/views/RoutesView").then((mod) => ({
        default: mod.RoutesView,
      })),
    ),
    SettingsView: lazyWithRetry(() =>
      import("@/views/SettingsView").then((mod) => ({
        default: mod.SettingsView,
      })),
    ),
    TasksView: lazyWithRetry(() =>
      import("@/views/TasksView").then((mod) => ({
        default: mod.TasksView,
      })),
    ),
  };
}

const VALID_SECTIONS: NavSection[] = [
  "overview",
  "feeds",
  "channels",
  "routes",
  "plugins",
  "tasks",
  "settings",
];

function parseHashSection(): NavSection {
  if (typeof window === "undefined") return "overview";
  const raw = window.location.hash.replace(/^#\/?/, "").split("?")[0];
  if (VALID_SECTIONS.includes(raw as NavSection)) {
    return raw as NavSection;
  }
  return "overview";
}

export function App() {
  useThemeMode();
  const { m } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [chunkRetryNonce, setChunkRetryNonce] = useState(0);
  const handleChunkRetry = useCallback(() => {
    setChunkRetryNonce((n) => n + 1);
  }, []);
  const {
    AuthGateView,
    ChannelsView,
    FeedsView,
    OverviewView,
    PluginsView,
    RoutesView,
    SettingsView,
    TasksView,
  } = useMemo(() => createLazyViews(), [chunkRetryNonce]);

  const [section, setSection] = useState<NavSection>(parseHashSection);
  const [feedFilterPreset, setFeedFilterPreset] = useState<{
    status: FeedHealthStatus | "all";
    nonce: number;
  }>({ status: "all", nonce: 0 });
  const [taskFilterPreset, setTaskFilterPreset] = useState<{
    status: TaskStatus | "all";
    nonce: number;
  }>({ status: "all", nonce: 0 });

  useEffect(() => {
    const onHashChange = () => {
      setSection(parseHashSection());
    };
    window.addEventListener("hashchange", onHashChange);
    return () => window.removeEventListener("hashchange", onHashChange);
  }, []);

  const navigate = (next: NavSection) => {
    setSection(next);
    window.history.replaceState(null, "", `#/${next}`);
  };

  const authQuery = useQuery({
    queryKey: ["auth-status"],
    queryFn: () => api.auth.status(),
    retry: 1,
  });

  const authenticated = authQuery.data?.authenticated === true;
  const authenticatedRef = useRef(authenticated);
  authenticatedRef.current = authenticated;
  const mRef = useRef(m);
  mRef.current = m;
  const toastRef = useRef(toast);
  toastRef.current = toast;
  const sessionExpiredNotifiedRef = useRef(false);

  useEffect(() => {
    if (authenticated) {
      sessionExpiredNotifiedRef.current = false;
    }
  }, [authenticated]);

  useEffect(() => {
    return onUnauthorized(() => {
      if (authenticatedRef.current && !sessionExpiredNotifiedRef.current) {
        sessionExpiredNotifiedRef.current = true;
        toastRef.current.warning(
          mRef.current.shell.sessionExpiredTitle,
          mRef.current.shell.sessionExpiredDesc,
        );
      }
      void queryClient.invalidateQueries({ queryKey: ["auth-status"] });
    });
  }, [queryClient]);

  const overviewBadgeQuery = useQuery({
    queryKey: ["overview"],
    queryFn: () => api.overview.get(),
    enabled: authenticated,
    refetchInterval: 20_000,
  });

  const logoutMutation = useMutation({
    mutationFn: () => api.auth.logout(),
    onSuccess: () => {
      queryClient.clear();
      toast.info(m.shell.signedOut);
      void authQuery.refetch();
    },
    onError: (err) => {
      toast.error(m.shell.signOutFailed, errorMessage(err));
    },
  });

  const version = authQuery.data?.version || DEFAULT_VERSION;
  const repoUrl = authQuery.data?.repo_url || DEFAULT_REPO_URL;
  const license = authQuery.data?.license || DEFAULT_LICENSE;

  const fullScreenLoadingFallback = (
    <div className="flex min-h-screen flex-col bg-zinc-50 text-zinc-900 dark:bg-zinc-950 dark:text-zinc-100">
      <div className="flex flex-1 items-center justify-center">
        <div className="flex items-center gap-2.5 text-xs text-zinc-500">
          <Loader2 className="h-4 w-4 animate-spin" />
          {m.shell.connecting}
        </div>
      </div>
      <ComplianceFooter
        version={version}
        repoUrl={repoUrl}
        license={license}
      />
    </div>
  );

  const sectionLoadingFallback = (
    <div className="flex min-h-[40vh] items-center justify-center">
      <div className="flex items-center gap-2.5 text-xs text-zinc-500">
        <Loader2 className="h-4 w-4 animate-spin" />
        {m.shell.connecting}
      </div>
    </div>
  );

  // Initial loading state
  if (authQuery.isLoading) {
    return fullScreenLoadingFallback;
  }

  // Backend unreachable diagnostic state
  if (authQuery.isError) {
    return (
      <div className="flex min-h-screen flex-col bg-zinc-50 text-zinc-900 dark:bg-zinc-950 dark:text-zinc-100">
        <div className="flex justify-end px-4 pt-4">
          <LocaleSwitchButton />
        </div>
        <div className="flex flex-1 items-center justify-center px-4">
          <Card className="w-full max-w-md">
            <CardContent className="space-y-4 pt-6">
              <div className="flex items-start gap-3">
                <AlertTriangle className="mt-0.5 h-5 w-5 shrink-0 text-amber-500" />
                <div>
                  <h2 className="text-sm font-semibold">
                    {m.shell.backendUnreachableTitle}
                  </h2>
                  <p className="mt-1 text-xs leading-relaxed text-zinc-500 dark:text-zinc-400">
                    {m.shell.backendUnreachablePrefix}{" "}
                    <code className="font-mono">/api/v1/auth/status</code>:{" "}
                    {errorMessage(authQuery.error)}
                  </p>
                </div>
              </div>
              <Button
                className="w-full"
                variant="outline"
                onClick={() => void authQuery.refetch()}
                loading={authQuery.isFetching}
              >
                <RefreshCw className="h-4 w-4" />
                {m.shell.retryConnection}
              </Button>
            </CardContent>
          </Card>
        </div>
        <ComplianceFooter
          version={version}
          repoUrl={repoUrl}
          license={license}
        />
      </div>
    );
  }

  // Setup or Login Gate
  if (!authenticated) {
    return (
      <ErrorBoundary scope="root" onRetry={handleChunkRetry}>
        <Suspense fallback={fullScreenLoadingFallback}>
          <AuthGateView
            setupRequired={Boolean(authQuery.data?.setup_required)}
            version={version}
            repoUrl={repoUrl}
            license={license}
            onAuthenticated={() => {
              void queryClient.invalidateQueries({ queryKey: ["auth-status"] });
            }}
          />
        </Suspense>
      </ErrorBoundary>
    );
  }

  return (
    <AppShell
      activeSection={section}
      onNavigate={(next) => {
        if (next === "feeds") {
          setFeedFilterPreset({ status: "all", nonce: Date.now() });
        } else if (next === "tasks") {
          setTaskFilterPreset({ status: "all", nonce: Date.now() });
        }
        navigate(next);
      }}
      onLogout={() => logoutMutation.mutate()}
      loggingOut={logoutMutation.isPending}
      deadLetterCount={overviewBadgeQuery.data?.tasks.dead_letter ?? 0}
      circuitOpenCount={overviewBadgeQuery.data?.feeds.circuit_open ?? 0}
      version={version}
      repoUrl={repoUrl}
      license={license}
    >
      <ErrorBoundary key={section} scope="section" onRetry={handleChunkRetry}>
        <Suspense fallback={sectionLoadingFallback}>
          {section === "overview" && (
            <OverviewView
              onNavigateFeeds={(status) => {
                setFeedFilterPreset({
                  status: status ?? "all",
                  nonce: Date.now(),
                });
                navigate("feeds");
              }}
              onNavigateTasks={(status) => {
                setTaskFilterPreset({
                  status: status ?? "all",
                  nonce: Date.now(),
                });
                navigate("tasks");
              }}
              onNavigateSection={navigate}
            />
          )}

          {section === "feeds" && (
            <FeedsView
              key={`feeds-${feedFilterPreset.nonce}`}
              initialStatusFilter={feedFilterPreset.status}
              onNavigateSection={navigate}
            />
          )}

          {section === "channels" && (
            <ChannelsView onNavigateSection={navigate} />
          )}

          {section === "routes" && <RoutesView onNavigateSection={navigate} />}

          {section === "plugins" && <PluginsView />}

          {section === "tasks" && (
            <TasksView
              key={`tasks-${taskFilterPreset.nonce}`}
              initialStatusFilter={taskFilterPreset.status}
            />
          )}

          {section === "settings" && <SettingsView />}
        </Suspense>
      </ErrorBoundary>
    </AppShell>
  );
}
