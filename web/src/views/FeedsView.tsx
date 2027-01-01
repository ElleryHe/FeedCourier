import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  AlertTriangle,
  ArrowRight,
  BookOpen,
  Check,
  ChevronLeft,
  ChevronRight,
  Download,
  Eraser,
  ExternalLink,
  Eye,
  FileCode2,
  Filter,
  Globe,
  Pause,
  Pencil,
  Play,
  Plus,
  Puzzle,
  RefreshCw,
  Rss,
  Search,
  Send,
  ShieldAlert,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import {
  type ChangeEvent,
  type FormEvent,
  useEffect,
  useMemo,
  useState,
} from "react";
import { api } from "@/api/client";
import type {
  ChannelDestinationDto,
  ChannelDto,
  ContentFilterRules,
  CreateFeedRequest,
  FeedDto,
  FeedHealthStatus,
  FeedPreviewPushRequest,
  FeedPreviewResponse,
  PluginRouteOptionPropertySchema,
  SystemLocale,
  TelegramDeliveryMode,
  UpdateFeedRequest,
} from "@/api/types";
import type { NavSection } from "@/components/layout/AppShell";
import {
  Badge,
  type BadgeVariant,
  Button,
  Card,
  ConfirmDialog,
  EmptyState,
  FieldError,
  FieldHint,
  Input,
  Label,
  Modal,
  QueryErrorState,
  Select,
  Switch,
  TagInput,
  Textarea,
} from "@/components/ui/primitives";
import { useToast } from "@/components/ui/toast";
import { type Locale, useI18n } from "@/i18n";
import type { Messages } from "@/i18n/en";
import { listTimeZones } from "@/lib/timezone";
import {
  errorMessage,
  formatDateTime,
  formatDurationSecs,
  formatRelativeTime,
  isValidHttpUrl,
  validateRegex,
} from "@/lib/utils";

export interface FeedsViewProps {
  initialStatusFilter?: FeedHealthStatus | "all";
  onNavigateSection?: (section: NavSection) => void;
}

type FeedSortMode = "created_desc" | "created_asc" | "name_asc" | "name_desc";
type FeedPageSize = 15 | 30 | 50;

const FEEDS_SORT_STORAGE_KEY = "fc-feeds-sort";
const FEEDS_PAGE_SIZE_STORAGE_KEY = "fc-feeds-page-size";

const VALID_SORT_MODES: readonly FeedSortMode[] = [
  "created_desc",
  "created_asc",
  "name_asc",
  "name_desc",
];
const VALID_PAGE_SIZES: readonly FeedPageSize[] = [15, 30, 50];

function readStoredSortMode(): FeedSortMode {
  if (typeof window === "undefined") return "created_desc";
  try {
    const raw = window.localStorage.getItem(FEEDS_SORT_STORAGE_KEY);
    if (raw && (VALID_SORT_MODES as readonly string[]).includes(raw)) {
      return raw as FeedSortMode;
    }
  } catch {
    // Ignore storage access errors
  }
  return "created_desc";
}

function writeStoredSortMode(mode: FeedSortMode): void {
  try {
    window.localStorage.setItem(FEEDS_SORT_STORAGE_KEY, mode);
  } catch {
    // Ignore storage access errors
  }
}

function readStoredPageSize(): FeedPageSize {
  if (typeof window === "undefined") return 15;
  try {
    const raw = Number(
      window.localStorage.getItem(FEEDS_PAGE_SIZE_STORAGE_KEY),
    );
    if ((VALID_PAGE_SIZES as readonly number[]).includes(raw)) {
      return raw as FeedPageSize;
    }
  } catch {
    // Ignore storage access errors
  }
  return 15;
}

function writeStoredPageSize(size: FeedPageSize): void {
  try {
    window.localStorage.setItem(FEEDS_PAGE_SIZE_STORAGE_KEY, String(size));
  } catch {
    // Ignore storage access errors
  }
}

const POLL_PRESETS = [
  { label: "5m", secs: 300 },
  { label: "15m", secs: 900 },
  { label: "30m", secs: 1800 },
  { label: "1h", secs: 3600 },
  { label: "6h", secs: 21600 },
];

function healthBadge(
  status: FeedHealthStatus,
  m: Messages,
): {
  label: string;
  variant: BadgeVariant;
} {
  switch (status) {
    case "active":
      return { label: m.status.feed.active, variant: "success" };
    case "backoff":
      return { label: m.status.feed.backoff, variant: "warning" };
    case "circuit_open":
      return { label: m.status.feed.circuit_open, variant: "danger" };
    case "paused":
      return { label: m.status.feed.paused, variant: "default" };
  }
}

export function FeedsView({
  initialStatusFilter = "all",
  onNavigateSection,
}: FeedsViewProps) {
  const { m, locale } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [statusFilter, setStatusFilter] = useState<FeedHealthStatus | "all">(
    initialStatusFilter,
  );
  const [sortMode, setSortMode] = useState<FeedSortMode>(readStoredSortMode);
  const [tagFilter, setTagFilter] = useState<string>("all");
  const [searchQuery, setSearchQuery] = useState("");
  const [pageSize, setPageSize] = useState<FeedPageSize>(readStoredPageSize);
  const [page, setPage] = useState<number>(1);

  // Modals state
  const [editorOpen, setEditorOpen] = useState(false);
  const [editingFeed, setEditingFeed] = useState<FeedDto | null>(null);
  const [deletingFeed, setDeletingFeed] = useState<FeedDto | null>(null);
  const [opmlOpen, setOpmlOpen] = useState(false);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [previewInitialUrl, setPreviewInitialUrl] = useState("");
  const [previewInitialReadability, setPreviewInitialReadability] =
    useState(false);
  const [previewInitialProxy, setPreviewInitialProxy] = useState(false);
  const [previewFeedId, setPreviewFeedId] = useState<number | null>(null);
  const [clearingFeed, setClearingFeed] = useState<FeedDto | null>(null);
  const [pollingFeedId, setPollingFeedId] = useState<number | null>(null);

  const feedsQuery = useQuery({
    queryKey: ["feeds"],
    queryFn: () => api.feeds.list(),
    refetchInterval: 30_000,
  });

  const nameCollator = useMemo(
    () =>
      new Intl.Collator(locale === "zh-CN" ? "zh-Hans-CN" : "en", {
        sensitivity: "base",
        numeric: true,
      }),
    [locale],
  );

  const { allKnownTags, tagEntries, untaggedCount } = useMemo(() => {
    const counts = new Map<string, number>();
    let untagged = 0;
    for (const feed of feedsQuery.data ?? []) {
      if (feed.tags.length === 0) {
        untagged += 1;
      } else {
        for (const tag of feed.tags) {
          counts.set(tag, (counts.get(tag) ?? 0) + 1);
        }
      }
    }
    const sortedTags = Array.from(counts.keys()).sort((a, b) =>
      nameCollator.compare(a, b),
    );
    return {
      allKnownTags: sortedTags,
      tagEntries: sortedTags.map((tag) => ({
        tag,
        count: counts.get(tag) ?? 0,
      })),
      untaggedCount: untagged,
    };
  }, [feedsQuery.data, nameCollator]);

  const effectiveTagFilter = useMemo(() => {
    if (
      feedsQuery.isSuccess &&
      tagFilter.startsWith("tag:") &&
      !allKnownTags.includes(tagFilter.slice(4))
    ) {
      return "all";
    }
    return tagFilter;
  }, [feedsQuery.isSuccess, tagFilter, allKnownTags]);

  const filteredSortedFeeds = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    const filtered = (feedsQuery.data ?? []).filter((feed) => {
      if (statusFilter !== "all" && feed.health_status !== statusFilter) {
        return false;
      }
      if (effectiveTagFilter === "untagged") {
        if (feed.tags.length > 0) return false;
      } else if (effectiveTagFilter.startsWith("tag:")) {
        const targetTag = effectiveTagFilter.slice(4);
        if (!feed.tags.includes(targetTag)) return false;
      }
      if (!q) return true;
      const inTitle = (feed.title ?? "").toLowerCase().includes(q);
      const inUrl = feed.url.toLowerCase().includes(q);
      return inTitle || inUrl;
    });

    return [...filtered].sort((a, b) => {
      switch (sortMode) {
        case "created_desc": {
          const diff = Date.parse(b.created_at) - Date.parse(a.created_at);
          return Number.isFinite(diff) && diff !== 0 ? diff : b.id - a.id;
        }
        case "created_asc": {
          const diff = Date.parse(a.created_at) - Date.parse(b.created_at);
          return Number.isFinite(diff) && diff !== 0 ? diff : a.id - b.id;
        }
        case "name_asc": {
          const cmp = nameCollator.compare(a.title || a.url, b.title || b.url);
          return cmp !== 0 ? cmp : a.id - b.id;
        }
        case "name_desc": {
          const cmp = nameCollator.compare(b.title || b.url, a.title || a.url);
          return cmp !== 0 ? cmp : b.id - a.id;
        }
      }
    });
  }, [
    feedsQuery.data,
    statusFilter,
    effectiveTagFilter,
    searchQuery,
    sortMode,
    nameCollator,
  ]);

  const totalItems = filteredSortedFeeds.length;
  const totalPages = Math.max(1, Math.ceil(totalItems / pageSize));
  useEffect(() => {
    if (page > totalPages) {
      setPage(totalPages);
    }
  }, [page, totalPages]);
  const safePage = Math.min(Math.max(1, page), totalPages);
  const pageStart = (safePage - 1) * pageSize;
  const paginatedFeeds = useMemo(
    () => filteredSortedFeeds.slice(pageStart, pageStart + pageSize),
    [filteredSortedFeeds, pageStart, pageSize],
  );

  const handleSortChange = (next: FeedSortMode) => {
    setSortMode(next);
    writeStoredSortMode(next);
    setPage(1);
  };

  const handleTagFilterChange = (next: string) => {
    setTagFilter(next);
    setPage(1);
  };

  const handleSearchChange = (next: string) => {
    setSearchQuery(next);
    setPage(1);
  };

  const handleStatusChange = (next: FeedHealthStatus | "all") => {
    setStatusFilter(next);
    setPage(1);
  };

  const handlePageSizeChange = (next: FeedPageSize) => {
    setPageSize(next);
    writeStoredPageSize(next);
    setPage(1);
  };

  const pollMutation = useMutation({
    mutationFn: (id: number) => {
      setPollingFeedId(id);
      return api.feeds.pollNow(id);
    },
    onSuccess: (res) => {
      toast.success(
        res.not_modified
          ? m.feeds.toastNotModifiedTitle
          : m.feeds.toastPolledTitle,
        res.not_modified
          ? m.feeds.toastNotModifiedDesc
          : m.feeds.toastPolledDesc(res.new_entries, res.enqueued_tasks),
      );
      void queryClient.invalidateQueries({ queryKey: ["feeds"] });
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
    },
    onError: (err) => {
      toast.error(m.feeds.toastPollFailed, errorMessage(err));
    },
    onSettled: () => {
      setPollingFeedId(null);
    },
  });

  const quickPatchMutation = useMutation({
    mutationFn: ({ id, patch }: { id: number; patch: UpdateFeedRequest }) =>
      api.feeds.update(id, patch),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["feeds"] });
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
    },
    onError: (err) => {
      toast.error(m.feeds.toastUpdateFailed, errorMessage(err));
    },
  });

  const deleteMutation = useMutation({
    mutationFn: (id: number) => api.feeds.remove(id),
    onSuccess: () => {
      toast.success(m.feeds.toastRemoved);
      setDeletingFeed(null);
      void queryClient.invalidateQueries({ queryKey: ["feeds"] });
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
    },
    onError: (err) => {
      toast.error(m.feeds.toastDeleteFailed, errorMessage(err));
    },
  });

  const clearCacheMutation = useMutation({
    mutationFn: ({ id, pollNow }: { id: number; pollNow: boolean }) =>
      api.feeds.clearCache(id, { poll_now: pollNow }),
    onSuccess: (res) => {
      toast.success(
        m.feeds.clearCache.toastDoneTitle,
        res.poll
          ? m.feeds.clearCache.toastDoneDescPolled(
              res.deleted_entries,
              res.poll.new_entries,
              res.poll.enqueued_tasks,
            )
          : m.feeds.clearCache.toastDoneDesc(res.deleted_entries),
      );
      setClearingFeed(null);
      void queryClient.invalidateQueries({ queryKey: ["feeds"] });
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
      void queryClient.invalidateQueries({ queryKey: ["tasks"] });
    },
    onError: (err) => {
      toast.error(m.feeds.clearCache.toastFailed, errorMessage(err));
    },
  });

  const exportOpmlMutation = useMutation({
    mutationFn: () => api.feeds.exportOpml(),
    onSuccess: (filename) => {
      toast.success(
        m.feeds.toastOpmlExported,
        m.feeds.toastOpmlExportedDesc(filename),
      );
    },
    onError: (err) => {
      toast.error(m.feeds.toastOpmlExportFailed, errorMessage(err));
    },
  });

  const openCreateModal = (prefill?: {
    url: string;
    fetch_full_content: boolean;
    use_proxy: boolean;
  }) => {
    setEditingFeed(null);
    if (prefill) {
      setPreviewInitialUrl(prefill.url);
      setPreviewInitialReadability(prefill.fetch_full_content);
      setPreviewInitialProxy(prefill.use_proxy);
    } else {
      setPreviewInitialUrl("");
      setPreviewInitialReadability(false);
      setPreviewInitialProxy(false);
    }
    setEditorOpen(true);
  };

  const openPreviewModal = (feed?: {
    url: string;
    fetch_full_content: boolean;
    use_proxy: boolean;
    feed_id?: number;
  }) => {
    setPreviewFeedId(feed?.feed_id ?? null);
    setPreviewInitialUrl(feed?.url ?? "");
    setPreviewInitialReadability(feed?.fetch_full_content ?? false);
    setPreviewInitialProxy(feed?.use_proxy ?? false);
    setPreviewOpen(true);
  };

  return (
    <div className="space-y-5">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-lg font-bold tracking-tight">{m.feeds.title}</h1>
          <p className="text-xs text-zinc-500 dark:text-zinc-400">
            {m.feeds.subtitle}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="outline"
            size="sm"
            onClick={() => openPreviewModal()}
          >
            <Eye className="h-3.5 w-3.5" />
            {m.feeds.livePreview}
          </Button>
          <Button
            variant="outline"
            size="sm"
            onClick={() => setOpmlOpen(true)}
          >
            <Upload className="h-3.5 w-3.5" />
            {m.feeds.importOpml}
          </Button>
          <Button
            variant="outline"
            size="sm"
            onClick={() => exportOpmlMutation.mutate()}
            loading={exportOpmlMutation.isPending}
          >
            <Download className="h-3.5 w-3.5" />
            {m.feeds.exportOpml}
          </Button>
          <Button size="sm" onClick={() => openCreateModal()}>
            <Plus className="h-3.5 w-3.5" />
            {m.feeds.addFeed}
          </Button>
        </div>
      </div>

      {/* Filters, Sort, Tag Dropdown & Search */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-1 rounded-lg border border-zinc-200 bg-white p-1 dark:border-zinc-800 dark:bg-zinc-900">
          {(
            [
              { id: "all", label: m.common.all },
              { id: "active", label: m.status.feed.active },
              { id: "backoff", label: m.status.feed.backoff },
              { id: "circuit_open", label: m.status.feed.circuit_open },
              { id: "paused", label: m.status.feed.paused },
            ] as const
          ).map((tab) => (
            <button
              key={tab.id}
              type="button"
              onClick={() => handleStatusChange(tab.id)}
              className={`cursor-pointer rounded-md px-2.5 py-1 text-xs font-medium transition-colors ${
                statusFilter === tab.id
                  ? "bg-zinc-900 text-white dark:bg-zinc-100 dark:text-zinc-900"
                  : "text-zinc-600 hover:bg-zinc-100 dark:text-zinc-400 dark:hover:bg-zinc-800"
              }`}
            >
              {tab.label}
            </button>
          ))}
        </div>

        {/* Sort -> Tag -> Search */}
        <div className="flex w-full flex-wrap items-center gap-2 sm:w-auto">
          <Select
            aria-label={m.feeds.sortLabel}
            value={sortMode}
            onChange={(e) => handleSortChange(e.target.value as FeedSortMode)}
            className="h-9 w-full text-xs sm:w-44"
          >
            <option value="created_desc">
              {m.feeds.sortOptions.created_desc}
            </option>
            <option value="created_asc">
              {m.feeds.sortOptions.created_asc}
            </option>
            <option value="name_asc">{m.feeds.sortOptions.name_asc}</option>
            <option value="name_desc">{m.feeds.sortOptions.name_desc}</option>
          </Select>

          <Select
            aria-label={m.feeds.tagFilterLabel}
            value={effectiveTagFilter}
            onChange={(e) => handleTagFilterChange(e.target.value)}
            className="h-9 w-full text-xs sm:w-44"
          >
            <option value="all">{m.feeds.allTagsOption}</option>
            {tagEntries.map(({ tag, count }) => (
              <option key={tag} value={`tag:${tag}`}>
                {m.feeds.tagOption(tag, count)}
              </option>
            ))}
            <option value="untagged">
              {m.feeds.untaggedOption(untaggedCount)}
            </option>
          </Select>

          <div className="relative w-full sm:w-60">
            <Search className="pointer-events-none absolute top-2.5 left-2.5 h-4 w-4 text-zinc-400" />
            <Input
              value={searchQuery}
              onChange={(e) => handleSearchChange(e.target.value)}
              placeholder={m.feeds.searchPlaceholder}
              className="pl-8"
            />
          </div>
        </div>
      </div>

      {/* Feed List */}
      {feedsQuery.isLoading ? (
        <Card className="p-8 text-center text-xs text-zinc-500">
          {m.feeds.loading}
        </Card>
      ) : feedsQuery.isError ? (
        <QueryErrorState
          label={m.feeds.loadError}
          error={feedsQuery.error}
          onRetry={() => void feedsQuery.refetch()}
          isFetching={feedsQuery.isFetching}
        />
      ) : totalItems === 0 ? (
        <EmptyState
          icon={Rss}
          title={
            (feedsQuery.data?.length ?? 0) === 0
              ? m.feeds.emptyTitle
              : m.feeds.emptyFilteredTitle
          }
          description={
            (feedsQuery.data?.length ?? 0) === 0
              ? m.feeds.emptyDesc
              : m.feeds.emptyFilteredDesc
          }
          action={
            (feedsQuery.data?.length ?? 0) === 0 ? (
              <div className="flex items-center gap-2">
                <Button size="sm" onClick={() => openCreateModal()}>
                  <Plus className="h-3.5 w-3.5" />
                  {m.feeds.addFirstFeed}
                </Button>
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => setOpmlOpen(true)}
                >
                  <Upload className="h-3.5 w-3.5" />
                  {m.feeds.importOpml}
                </Button>
              </div>
            ) : undefined
          }
        />
      ) : (
        <div className="space-y-2.5">
          {paginatedFeeds.map((feed) => {
            const badge = healthBadge(feed.health_status, m);
            const isPaused = feed.health_status === "paused";
            return (
              <Card key={feed.id} className="p-4">
                <div className="flex flex-col justify-between gap-3 lg:flex-row lg:items-center">
                  {/* Left Info */}
                  <div className="min-w-0 flex-1 space-y-1.5">
                    <div className="flex flex-wrap items-center gap-2">
                      {feed.favicon_url ? (
                        <img
                          src={feed.favicon_url}
                          alt=""
                          className="h-4 w-4 shrink-0 rounded-xs object-contain"
                          onError={(e) => {
                            e.currentTarget.style.display = "none";
                          }}
                        />
                      ) : (
                        <Rss className="h-4 w-4 shrink-0 text-zinc-400" />
                      )}
                      <span className="truncate text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                        {feed.title || feed.url}
                      </span>
                      <Badge variant={badge.variant}>{badge.label}</Badge>
                      {feed.consecutive_failures > 0 && (
                        <Badge variant="warning">
                          {m.feeds.failsBadge(feed.consecutive_failures)}
                        </Badge>
                      )}
                      {feed.fetch_full_content && (
                        <Badge variant="info">
                          <BookOpen className="h-3 w-3" />
                          {m.common.readability}
                        </Badge>
                      )}
                      {feed.use_proxy && (
                        <Badge variant="outline">
                          <Globe className="h-3 w-3" />
                          {m.common.proxy}
                        </Badge>
                      )}
                    </div>

                    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-zinc-500 dark:text-zinc-400">
                      <a
                        href={feed.url}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="inline-flex max-w-md items-center gap-1 truncate font-mono text-[11px] hover:text-zinc-800 hover:underline dark:hover:text-zinc-200"
                      >
                        {feed.url}
                        <ExternalLink className="h-2.5 w-2.5 shrink-0" />
                      </a>
                      <span>·</span>
                      <span>
                        {m.feeds.intervalLabel}{" "}
                        <strong className="font-mono font-medium text-zinc-700 dark:text-zinc-300">
                          {formatDurationSecs(feed.poll_interval_secs)}
                        </strong>
                      </span>
                      <span>·</span>
                      <span title={formatDateTime(feed.next_poll_at)}>
                        {m.feeds.nextPollLabel}{" "}
                        <strong className="font-medium text-zinc-700 dark:text-zinc-300">
                          {isPaused
                            ? m.feeds.pausedLower
                            : formatRelativeTime(feed.next_poll_at)}
                        </strong>
                      </span>
                    </div>

                    {feed.tags.length > 0 && (
                      <div className="flex flex-wrap items-center gap-1 pt-0.5">
                        {feed.tags.map((tag) => (
                          <button
                            key={tag}
                            type="button"
                            onClick={() => handleTagFilterChange(`tag:${tag}`)}
                            className="cursor-pointer"
                            title={m.feeds.tagFilterLabel}
                          >
                            <Badge variant="mono">#{tag}</Badge>
                          </button>
                        ))}
                      </div>
                    )}

                    {feed.last_error && (
                      <div className="mt-1 flex items-start gap-1.5 rounded-md border border-rose-200/80 bg-rose-50/60 px-2.5 py-1.5 text-xs text-rose-700 dark:border-rose-900/60 dark:bg-rose-950/30 dark:text-rose-300">
                        <ShieldAlert className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                        <span className="font-mono text-[11px] break-all">
                          {feed.last_error}
                        </span>
                      </div>
                    )}
                  </div>

                  {/* Right Actions */}
                  <div className="flex shrink-0 flex-wrap items-center gap-1.5">
                    <Button
                      variant={
                        feed.health_status === "circuit_open"
                          ? "primary"
                          : "outline"
                      }
                      size="sm"
                      onClick={() => pollMutation.mutate(feed.id)}
                      loading={pollingFeedId === feed.id}
                      title={m.feeds.pollButtonTitle}
                    >
                      <RefreshCw className="h-3.5 w-3.5" />
                      {feed.health_status === "circuit_open"
                        ? m.feeds.resetAndPoll
                        : m.feeds.pollNow}
                    </Button>

                    <Button
                      variant="outline"
                      size="sm"
                      onClick={() =>
                        quickPatchMutation.mutate({
                          id: feed.id,
                          patch: {
                            fetch_full_content: !feed.fetch_full_content,
                          },
                        })
                      }
                      title={m.feeds.fullTextToggleTitle}
                    >
                      <BookOpen className="h-3.5 w-3.5" />
                      {feed.fetch_full_content
                        ? m.feeds.fullTextOn
                        : m.feeds.fullTextOff}
                    </Button>

                    <Button
                      variant="ghost"
                      size="icon"
                      onClick={() =>
                        openPreviewModal({
                          url: feed.url,
                          fetch_full_content: feed.fetch_full_content,
                          use_proxy: feed.use_proxy,
                          feed_id: feed.id,
                        })
                      }
                      title={m.feeds.previewButtonTitle}
                      aria-label={m.feeds.previewButtonTitle}
                    >
                      <Eye className="h-4 w-4" />
                    </Button>

                    <Button
                      variant="ghost"
                      size="icon"
                      onClick={() =>
                        quickPatchMutation.mutate({
                          id: feed.id,
                          patch: {
                            health_status: isPaused ? "active" : "paused",
                          },
                        })
                      }
                      title={
                        isPaused
                          ? m.feeds.resumePollingTitle
                          : m.feeds.pausePollingTitle
                      }
                      aria-label={
                        isPaused
                          ? m.feeds.resumePollingTitle
                          : m.feeds.pausePollingTitle
                      }
                    >
                      {isPaused ? (
                        <Play className="h-4 w-4 text-emerald-600" />
                      ) : (
                        <Pause className="h-4 w-4" />
                      )}
                    </Button>

                    <Button
                      variant="ghost"
                      size="icon"
                      onClick={() => setClearingFeed(feed)}
                      title={m.feeds.clearCache.buttonTitle}
                      aria-label={m.feeds.clearCache.buttonTitle}
                    >
                      <Eraser className="h-4 w-4" />
                    </Button>

                    <Button
                      variant="ghost"
                      size="icon"
                      onClick={() => {
                        setEditingFeed(feed);
                        setEditorOpen(true);
                      }}
                      title={m.feeds.editFeedTitle}
                      aria-label={m.feeds.editFeedTitle}
                    >
                      <Pencil className="h-4 w-4" />
                    </Button>

                    <Button
                      variant="ghost"
                      size="icon"
                      onClick={() => setDeletingFeed(feed)}
                      title={m.feeds.deleteFeedTitle}
                      aria-label={m.feeds.deleteFeedTitle}
                      className="text-rose-600 hover:bg-rose-50 hover:text-rose-700 dark:text-rose-400 dark:hover:bg-rose-950/40"
                    >
                      <Trash2 className="h-4 w-4" />
                    </Button>
                  </div>
                </div>
              </Card>
            );
          })}

          {/* Pagination Footer */}
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-zinc-200/90 bg-white px-4 py-2.5 text-xs dark:border-zinc-800 dark:bg-zinc-900">
            <div className="flex flex-wrap items-center gap-3 text-zinc-500 dark:text-zinc-400">
              <span>
                {m.feeds.pagination.showing(
                  pageStart + 1,
                  Math.min(pageStart + pageSize, totalItems),
                  totalItems,
                )}
              </span>
              <div className="flex items-center gap-1.5">
                <span>{m.feeds.pagination.perPage}</span>
                <Select
                  aria-label={m.feeds.pagination.perPage}
                  value={pageSize}
                  onChange={(e) =>
                    handlePageSizeChange(Number(e.target.value) as FeedPageSize)
                  }
                  className="h-7 w-16 px-2 font-mono text-xs"
                >
                  {VALID_PAGE_SIZES.map((sz) => (
                    <option key={sz} value={sz}>
                      {sz}
                    </option>
                  ))}
                </Select>
              </div>
            </div>

            <div className="flex items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                onClick={() => setPage((p) => Math.max(1, p - 1))}
                disabled={safePage <= 1}
              >
                <ChevronLeft className="h-3.5 w-3.5" />
                {m.feeds.pagination.prev}
              </Button>
              <span className="px-1 font-mono text-zinc-600 dark:text-zinc-300">
                {m.feeds.pagination.pageOf(safePage, totalPages)}
              </span>
              <Button
                variant="outline"
                size="sm"
                onClick={() => setPage((p) => Math.min(totalPages, p + 1))}
                disabled={safePage >= totalPages}
              >
                {m.feeds.pagination.next}
                <ChevronRight className="h-3.5 w-3.5" />
              </Button>
            </div>
          </div>
        </div>
      )}

      {/* Create / Edit Feed Modal */}
      {editorOpen && (
        <FeedEditorModal
          open={editorOpen}
          onClose={() => setEditorOpen(false)}
          feed={editingFeed}
          knownTags={allKnownTags}
          prefillUrl={previewInitialUrl}
          prefillReadability={previewInitialReadability}
          prefillProxy={previewInitialProxy}
          onOpenPreview={(draft) => {
            setEditorOpen(false);
            openPreviewModal(draft);
          }}
        />
      )}

      {/* Live Preview & Filter Test Modal */}
      {previewOpen && (
        <FeedPreviewModal
          open={previewOpen}
          onClose={() => setPreviewOpen(false)}
          initialUrl={previewInitialUrl}
          initialFetchFullContent={previewInitialReadability}
          initialUseProxy={previewInitialProxy}
          feedId={previewFeedId}
          onSubscribe={(settings) => {
            setPreviewOpen(false);
            openCreateModal(settings);
          }}
          onNavigateSection={onNavigateSection}
        />
      )}

      {/* Clear Cache Dialog */}
      {clearingFeed && (
        <ClearCacheDialog
          feed={clearingFeed}
          loading={clearCacheMutation.isPending}
          onClose={() => setClearingFeed(null)}
          onConfirm={(pollNow) =>
            clearCacheMutation.mutate({ id: clearingFeed.id, pollNow })
          }
        />
      )}

      {/* OPML Import Modal */}
      {opmlOpen && (
        <OpmlImportModal open={opmlOpen} onClose={() => setOpmlOpen(false)} />
      )}

      {/* Delete Confirmation */}
      <ConfirmDialog
        open={deletingFeed !== null}
        onClose={() => setDeletingFeed(null)}
        onConfirm={() => {
          if (deletingFeed) deleteMutation.mutate(deletingFeed.id);
        }}
        title={m.feeds.deleteModalTitle}
        description={m.feeds.deleteModalDesc(
          deletingFeed?.title || deletingFeed?.url || "",
        )}
        confirmLabel={m.feeds.deleteModalConfirm}
        loading={deleteMutation.isPending}
      />
    </div>
  );
}

// ---------------------------------------------------------------------------
// Sub-component: Feed Editor Modal
// ---------------------------------------------------------------------------

function FeedEditorModal({
  open,
  onClose,
  feed,
  knownTags,
  prefillUrl,
  prefillReadability,
  prefillProxy,
  onOpenPreview,
}: {
  open: boolean;
  onClose: () => void;
  feed: FeedDto | null;
  knownTags: string[];
  prefillUrl: string;
  prefillReadability: boolean;
  prefillProxy: boolean;
  onOpenPreview: (draft: {
    url: string;
    fetch_full_content: boolean;
    use_proxy: boolean;
    feed_id?: number;
  }) => void;
}) {
  const { m } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();
  const isEdit = feed !== null;

  const [url, setUrl] = useState(feed?.url ?? prefillUrl);
  const [title, setTitle] = useState(feed?.title ?? "");
  const [tags, setTags] = useState<string[]>(feed?.tags ?? []);
  const [pollIntervalSecs, setPollIntervalSecs] = useState<number>(
    feed?.poll_interval_secs ?? 1800,
  );
  const [fetchFullContent, setFetchFullContent] = useState<boolean>(
    feed?.fetch_full_content ?? prefillReadability,
  );
  const [useProxy, setUseProxy] = useState<boolean>(
    feed?.use_proxy ?? prefillProxy,
  );
  const [silentInit, setSilentInit] = useState<boolean>(
    feed?.silent_init ?? true,
  );
  const [pushLatestOne, setPushLatestOne] = useState<boolean>(false);
  const [formError, setFormError] = useState<string | null>(null);

  const saveMutation = useMutation({
    mutationFn: async () => {
      if (isEdit && feed) {
        const payload: UpdateFeedRequest = {
          url: url.trim(),
          title: title.trim() || null,
          tags,
          poll_interval_secs: pollIntervalSecs,
          fetch_full_content: fetchFullContent,
          use_proxy: useProxy,
          silent_init: silentInit,
        };
        return api.feeds.update(feed.id, payload);
      }
      const payload: CreateFeedRequest = {
        url: url.trim(),
        title: title.trim() || null,
        tags,
        poll_interval_secs: pollIntervalSecs,
        fetch_full_content: fetchFullContent,
        use_proxy: useProxy,
        silent_init: silentInit,
        push_latest_one: silentInit ? pushLatestOne : undefined,
      };
      return api.feeds.create(payload);
    },
    onSuccess: () => {
      toast.success(isEdit ? m.feeds.toastUpdated : m.feeds.toastAdded);
      void queryClient.invalidateQueries({ queryKey: ["feeds"] });
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
      onClose();
    },
    onError: (err) => {
      setFormError(errorMessage(err));
    },
  });

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    setFormError(null);
    if (!isValidHttpUrl(url)) {
      setFormError(m.feeds.editor.errInvalidUrl);
      return;
    }
    if (!Number.isFinite(pollIntervalSecs) || pollIntervalSecs < 60) {
      setFormError(m.feeds.editor.errMinInterval);
      return;
    }
    saveMutation.mutate();
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      title={isEdit ? m.feeds.editor.editTitle : m.feeds.editor.addTitle}
      description={m.feeds.editor.desc}
      footer={
        <>
          {isValidHttpUrl(url) && (
            <Button
              variant="ghost"
              onClick={() =>
                onOpenPreview({
                  url: url.trim(),
                  fetch_full_content: fetchFullContent,
                  use_proxy: useProxy,
                  feed_id:
                    feed && feed.url === url.trim() ? feed.id : undefined,
                })
              }
              className="mr-auto"
            >
              <Eye className="h-4 w-4" />
              {m.feeds.editor.previewUrl}
            </Button>
          )}
          <Button variant="outline" onClick={onClose}>
            {m.common.cancel}
          </Button>
          <Button onClick={handleSubmit} loading={saveMutation.isPending}>
            {isEdit ? m.feeds.editor.saveChanges : m.feeds.editor.subscribe}
          </Button>
        </>
      }
    >
      <form onSubmit={handleSubmit} className="space-y-4">
        <div>
          <Label htmlFor="feed-url">{m.feeds.editor.urlLabel}</Label>
          <Input
            id="feed-url"
            value={url}
            onChange={(e) => setUrl(e.target.value)}
            placeholder="https://blog.rust-lang.org/feed.xml"
            className="mt-1.5 font-mono text-xs"
            autoFocus
          />
        </div>

        <div className="grid gap-4 sm:grid-cols-2">
          <div>
            <Label htmlFor="feed-title">{m.feeds.editor.titleLabel}</Label>
            <Input
              id="feed-title"
              value={title}
              onChange={(e) => setTitle(e.target.value)}
              placeholder={m.feeds.editor.titlePlaceholder}
              className="mt-1.5"
            />
          </div>

          <div>
            <Label htmlFor="feed-interval">{m.feeds.editor.intervalLabel}</Label>
            <div className="mt-1.5 flex items-center gap-1.5">
              <Input
                id="feed-interval"
                type="number"
                min={60}
                step={60}
                value={pollIntervalSecs}
                onChange={(e) => setPollIntervalSecs(Number(e.target.value))}
                className="w-28 font-mono"
              />
              <div className="flex flex-wrap gap-1">
                {POLL_PRESETS.map((p) => (
                  <button
                    key={p.secs}
                    type="button"
                    onClick={() => setPollIntervalSecs(p.secs)}
                    className={`cursor-pointer rounded border px-2 py-1 font-mono text-[11px] ${
                      pollIntervalSecs === p.secs
                        ? "border-zinc-900 bg-zinc-900 text-white dark:border-zinc-100 dark:bg-zinc-100 dark:text-zinc-900"
                        : "border-zinc-200 text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300"
                    }`}
                  >
                    {p.label}
                  </button>
                ))}
              </div>
            </div>
          </div>
        </div>

        <div>
          <Label>{m.feeds.editor.tagsLabel}</Label>
          <div className="mt-1.5">
            <TagInput
              values={tags}
              onChange={setTags}
              suggestions={knownTags}
              placeholder={m.feeds.editor.tagsPlaceholder}
            />
          </div>
        </div>

        <div className="space-y-3 rounded-lg border border-zinc-200/80 bg-zinc-50/60 p-3.5 dark:border-zinc-800 dark:bg-zinc-950/60">
          <Switch
            id="feed-readability"
            checked={fetchFullContent}
            onCheckedChange={setFetchFullContent}
            label={m.feeds.editor.readabilityLabel}
            description={m.feeds.editor.readabilityDesc}
          />

          <Switch
            id="feed-proxy"
            checked={useProxy}
            onCheckedChange={setUseProxy}
            label={m.feeds.editor.proxyLabel}
            description={m.feeds.editor.proxyDesc}
          />

          <Switch
            id="feed-silent-init"
            checked={silentInit}
            onCheckedChange={setSilentInit}
            label={m.feeds.editor.silentInitLabel}
            description={m.feeds.editor.silentInitDesc}
          />

          {!isEdit && silentInit && (
            <div className="border-t border-zinc-200/70 pt-2.5 dark:border-zinc-800">
              <Switch
                id="feed-push-latest"
                checked={pushLatestOne}
                onCheckedChange={setPushLatestOne}
                label={m.feeds.editor.pushLatestLabel}
                description={m.feeds.editor.pushLatestDesc}
              />
            </div>
          )}
        </div>

        <FieldError message={formError} />
      </form>
    </Modal>
  );
}

// ---------------------------------------------------------------------------
// Sub-component: Clear Cache Dialog (`POST /api/v1/feeds/:id/clear-cache`)
// ---------------------------------------------------------------------------

function ClearCacheDialog({
  feed,
  loading,
  onClose,
  onConfirm,
}: {
  feed: FeedDto;
  loading: boolean;
  onClose: () => void;
  onConfirm: (pollNow: boolean) => void;
}) {
  const { m } = useI18n();
  const [pollNow, setPollNow] = useState(true);

  return (
    <Modal
      open
      onClose={onClose}
      title={m.feeds.clearCache.title}
      size="sm"
      footer={
        <>
          <Button variant="outline" onClick={onClose} disabled={loading}>
            {m.common.cancel}
          </Button>
          <Button
            variant="destructive"
            onClick={() => onConfirm(pollNow)}
            loading={loading}
          >
            {m.feeds.clearCache.confirm}
          </Button>
        </>
      }
    >
      <div className="space-y-4">
        <p className="text-sm leading-relaxed text-zinc-600 dark:text-zinc-300">
          {m.feeds.clearCache.desc(feed.title || feed.url)}
        </p>
        <div className="rounded-lg border border-zinc-200/80 bg-zinc-50/60 p-3 dark:border-zinc-800 dark:bg-zinc-950/60">
          <Switch
            id="clear-cache-poll-now"
            checked={pollNow}
            onCheckedChange={setPollNow}
            label={m.feeds.clearCache.pollNowLabel}
            description={m.feeds.clearCache.pollNowDesc}
          />
        </div>
      </div>
    </Modal>
  );
}

// ---------------------------------------------------------------------------
// Sub-component: Live Feed & Filter Preview Modal (`POST /api/v1/feeds/preview`)
// ---------------------------------------------------------------------------

function FeedPreviewModal({
  open,
  onClose,
  initialUrl,
  initialFetchFullContent,
  initialUseProxy,
  feedId,
  onSubscribe,
  onNavigateSection,
}: {
  open: boolean;
  onClose: () => void;
  initialUrl: string;
  initialFetchFullContent: boolean;
  initialUseProxy: boolean;
  /** Set when opened from an already-subscribed feed. */
  feedId: number | null;
  onSubscribe: (settings: {
    url: string;
    fetch_full_content: boolean;
    use_proxy: boolean;
  }) => void;
  onNavigateSection?: (section: NavSection) => void;
}) {
  const { m, locale: uiLocale } = useI18n();
  const toast = useToast();
  const [url, setUrl] = useState(initialUrl);
  const [fetchFullContent, setFetchFullContent] = useState(
    initialFetchFullContent,
  );
  const [useProxy, setUseProxy] = useState(initialUseProxy);
  const [showFilters, setShowFilters] = useState(false);
  const [includeKeywords, setIncludeKeywords] = useState<string[]>([]);
  const [excludeKeywords, setExcludeKeywords] = useState<string[]>([]);
  const [includeRegex, setIncludeRegex] = useState("");
  const [excludeRegex, setExcludeRegex] = useState("");
  const [validationErr, setValidationErr] = useState<string | null>(null);
  const [expandedFingerprint, setExpandedFingerprint] = useState<string | null>(
    null,
  );

  // --- Debug push (`POST /api/v1/feeds/preview/push`) ---
  const channelsQuery = useQuery({
    queryKey: ["channels"],
    queryFn: () => api.channels.list(),
  });
  const settingsQuery = useQuery({
    queryKey: ["settings"],
    queryFn: () => api.settings.get(),
  });
  const pluginsQuery = useQuery({
    queryKey: ["plugins"],
    queryFn: () => api.plugins.list(),
    enabled: open,
  });
  const systemTimezone = settingsQuery.data?.timezone ?? "UTC";
  const timeZones = useMemo(() => listTimeZones(), []);

  const enabledPluginsWithOptions = useMemo(
    () =>
      (pluginsQuery.data ?? []).filter(
        (p) => p.kind === "processor" && p.enabled && p.compatible,
      ),
    [pluginsQuery.data],
  );

  const channels = channelsQuery.data ?? [];
  const channelsWithDestinations = useMemo(
    () => channels.filter((c) => c.destinations.length > 0),
    [channels],
  );
  const allDestinations = useMemo(() => {
    const out: Array<{
      channel: ChannelDto;
      destination: ChannelDestinationDto;
    }> = [];
    for (const ch of channels) {
      for (const dest of ch.destinations) {
        out.push({ channel: ch, destination: dest });
      }
    }
    return out;
  }, [channels]);

  const [pushDestinationId, setPushDestinationId] = useState<number | null>(
    null,
  );
  const [pushMode, setPushMode] =
    useState<TelegramDeliveryMode>("rich_message");
  const [pushLinkPreview, setPushLinkPreview] = useState(true);
  const [pushShowReadOriginal, setPushShowReadOriginal] = useState(true);
  const [pushLocale, setPushLocale] = useState<Locale>(uiLocale);
  const [pushTimezone, setPushTimezone] = useState("");
  const [pushPluginOptions, setPushPluginOptions] = useState<
    Record<string, Record<string, unknown>>
  >({});
  const [pushingKey, setPushingKey] = useState<string | null>(null);
  const [pushResult, setPushResult] = useState<{
    ok: boolean;
    message: string;
    title: string;
  } | null>(null);

  const updatePushPluginField = (
    pluginId: string,
    propKey: string,
    value: unknown,
  ) => {
    setPushPluginOptions((prev) => {
      const nextPluginObj = { ...(prev[pluginId] ?? {}) };
      if (value === null || value === undefined || value === "") {
        delete nextPluginObj[propKey];
      } else {
        nextPluginObj[propKey] = value;
      }
      const next = { ...prev };
      if (Object.keys(nextPluginObj).length === 0) {
        delete next[pluginId];
      } else {
        next[pluginId] = nextPluginObj;
      }
      return next;
    });
  };

  const activeDestinationId =
    pushDestinationId ?? allDestinations[0]?.destination.id ?? null;
  const activeEntry = allDestinations.find(
    (entry) => entry.destination.id === activeDestinationId,
  );
  const activeChannel = activeEntry?.channel;

  const pushMutation = useMutation({
    mutationFn: ({ fingerprint }: { fingerprint?: string; key: string }) => {
      if (activeDestinationId === null) {
        throw new Error(m.feeds.preview.debugNoDestination);
      }
      const trimmedTz = pushTimezone.trim();
      if (trimmedTz && !timeZones.includes(trimmedTz)) {
        throw new Error(m.feeds.preview.debugInvalidTimezone);
      }
      const cleanedPlugins: Record<string, Record<string, unknown>> = {};
      for (const [pluginId, obj] of Object.entries(pushPluginOptions)) {
        const cleaned: Record<string, unknown> = {};
        for (const [k, v] of Object.entries(obj)) {
          if (v === null || v === undefined || v === "") continue;
          cleaned[k] = v;
        }
        if (Object.keys(cleaned).length > 0) {
          cleanedPlugins[pluginId] = cleaned;
        }
      }
      const locale: SystemLocale = pushLocale;
      const options: NonNullable<FeedPreviewPushRequest["options"]> = {
        locale,
        ...(trimmedTz ? { timezone: trimmedTz } : {}),
        ...(activeChannel?.kind === "telegram"
          ? {
              telegram_mode: pushMode,
              link_preview:
                pushMode === "compact_card" ? pushLinkPreview : undefined,
              show_read_original: pushShowReadOriginal,
            }
          : {}),
        ...(Object.keys(cleanedPlugins).length > 0
          ? { plugins: cleanedPlugins }
          : {}),
      };
      return api.feeds.previewPush({
        url: url.trim(),
        feed_id: feedId ?? undefined,
        fingerprint_sha256: fingerprint,
        fetch_full_content: fetchFullContent,
        use_proxy: useProxy,
        destination_id: activeDestinationId,
        options,
      });
    },
    onMutate: ({ key }) => {
      setPushingKey(key);
      setPushResult(null);
    },
    onSuccess: (res) => {
      setPushResult({
        ok: res.ok,
        message: res.message,
        title: res.entry_title,
      });
      if (res.ok) {
        toast.success(m.feeds.preview.debugPushedTitle, res.entry_title);
      } else {
        toast.error(m.feeds.preview.debugFailedTitle, res.message);
      }
    },
    onError: (err) => {
      setPushResult({ ok: false, message: errorMessage(err), title: "" });
    },
    onSettled: () => setPushingKey(null),
  });

  const previewMutation = useMutation({
    mutationFn: () => {
      const hasFilter =
        includeKeywords.length > 0 ||
        excludeKeywords.length > 0 ||
        includeRegex.trim().length > 0 ||
        excludeRegex.trim().length > 0;

      const filter: ContentFilterRules | undefined = hasFilter
        ? {
            include_keywords: includeKeywords,
            exclude_keywords: excludeKeywords,
            include_regex: includeRegex.trim() || null,
            exclude_regex: excludeRegex.trim() || null,
          }
        : undefined;

      return api.feeds.preview({
        url: url.trim(),
        fetch_full_content: fetchFullContent,
        use_proxy: useProxy,
        filter,
      });
    },
  });

  const handleRunPreview = (e: FormEvent) => {
    e.preventDefault();
    setValidationErr(null);
    if (!isValidHttpUrl(url)) {
      setValidationErr(m.feeds.preview.errInvalidUrl);
      return;
    }
    const incErr = validateRegex(includeRegex);
    if (incErr) {
      setValidationErr(m.feeds.preview.errIncludeRegex(incErr));
      return;
    }
    const excErr = validateRegex(excludeRegex);
    if (excErr) {
      setValidationErr(m.feeds.preview.errExcludeRegex(excErr));
      return;
    }
    previewMutation.mutate();
  };

  const result: FeedPreviewResponse | undefined = previewMutation.data;

  return (
    <Modal
      open={open}
      onClose={onClose}
      title={m.feeds.preview.title}
      description={m.feeds.preview.desc}
      size="2xl"
      footer={
        <>
          <Button variant="outline" onClick={onClose}>
            {m.common.close}
          </Button>
          {isValidHttpUrl(url) && feedId === null && (
            <Button
              onClick={() =>
                onSubscribe({
                  url: url.trim(),
                  fetch_full_content: fetchFullContent,
                  use_proxy: useProxy,
                })
              }
            >
              <Plus className="h-4 w-4" />
              {m.feeds.preview.subscribeWithSettings}
            </Button>
          )}
        </>
      }
    >
      <div className="space-y-4">
        <form onSubmit={handleRunPreview} className="space-y-3">
          <div className="flex flex-col gap-2 sm:flex-row">
            <Input
              value={url}
              onChange={(e) => setUrl(e.target.value)}
              placeholder="https://hnrss.org/frontpage"
              className="flex-1 font-mono text-xs"
            />
            <Button
              type="submit"
              loading={previewMutation.isPending}
              className="shrink-0"
            >
              <Eye className="h-4 w-4" />
              {m.feeds.preview.fetchAndPreview}
            </Button>
          </div>

          <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-zinc-200/80 bg-zinc-50/60 px-3.5 py-2.5 dark:border-zinc-800 dark:bg-zinc-950/60">
            <div className="flex flex-wrap items-center gap-5">
              <div className="flex items-center gap-2">
                <Switch
                  id="preview-readability"
                  checked={fetchFullContent}
                  onCheckedChange={setFetchFullContent}
                />
                <label
                  htmlFor="preview-readability"
                  className="cursor-pointer text-xs font-medium"
                >
                  {m.feeds.preview.readabilitySwitch}
                </label>
              </div>
              <div className="flex items-center gap-2">
                <Switch
                  id="preview-proxy"
                  checked={useProxy}
                  onCheckedChange={setUseProxy}
                />
                <label
                  htmlFor="preview-proxy"
                  className="cursor-pointer text-xs font-medium"
                >
                  {m.feeds.preview.proxySwitch}
                </label>
              </div>
            </div>

            <button
              type="button"
              onClick={() => setShowFilters((v) => !v)}
              className="inline-flex cursor-pointer items-center gap-1 text-xs font-medium text-zinc-600 hover:text-zinc-900 dark:text-zinc-300 dark:hover:text-white"
            >
              <Filter className="h-3.5 w-3.5" />
              {showFilters
                ? m.feeds.preview.hideFilters
                : m.feeds.preview.showFilters}
            </button>
          </div>

          {showFilters && (
            <div className="grid gap-3 rounded-lg border border-zinc-200 p-3.5 sm:grid-cols-2 dark:border-zinc-800">
              <div>
                <Label>{m.feeds.preview.includeKeywordsLabel}</Label>
                <div className="mt-1">
                  <TagInput
                    values={includeKeywords}
                    onChange={setIncludeKeywords}
                    placeholder={m.feeds.preview.includeKeywordsPlaceholder}
                  />
                </div>
              </div>
              <div>
                <Label>{m.feeds.preview.excludeKeywordsLabel}</Label>
                <div className="mt-1">
                  <TagInput
                    values={excludeKeywords}
                    onChange={setExcludeKeywords}
                    placeholder={m.feeds.preview.excludeKeywordsPlaceholder}
                  />
                </div>
              </div>
              <div>
                <Label>{m.feeds.preview.includeRegexLabel}</Label>
                <Input
                  value={includeRegex}
                  onChange={(e) => setIncludeRegex(e.target.value)}
                  placeholder="(?i)\b(rust|tokio)\b"
                  className="mt-1 font-mono text-xs"
                />
              </div>
              <div>
                <Label>{m.feeds.preview.excludeRegexLabel}</Label>
                <Input
                  value={excludeRegex}
                  onChange={(e) => setExcludeRegex(e.target.value)}
                  placeholder="(?i)\bsponsored\b"
                  className="mt-1 font-mono text-xs"
                />
              </div>
            </div>
          )}

          <FieldError
            message={
              validationErr ??
              (previewMutation.isError
                ? errorMessage(previewMutation.error)
                : null)
            }
          />
        </form>

        {/* Debug Push Bar */}
        {isValidHttpUrl(url) && (
          <div className="space-y-3 rounded-lg border border-sky-200/80 bg-sky-50/40 p-3.5 dark:border-sky-900/50 dark:bg-sky-950/20">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex items-center gap-1.5 text-xs font-semibold text-sky-800 dark:text-sky-200">
                <Send className="h-3.5 w-3.5" />
                {m.feeds.preview.debugTitle}
              </div>
              <span className="text-[11px] text-zinc-500 dark:text-zinc-400">
                {m.feeds.preview.debugHint}
              </span>
            </div>

            {allDestinations.length === 0 ? (
              <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-zinc-500 dark:text-zinc-400">
                <span>{m.feeds.preview.debugNoDestination}</span>
                {onNavigateSection && (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    onClick={() => {
                      onClose();
                      onNavigateSection("channels");
                    }}
                  >
                    {m.feeds.preview.goToChannels}
                    <ArrowRight className="h-3.5 w-3.5" />
                  </Button>
                )}
              </div>
            ) : (
              <>
                <div className="grid gap-2.5 sm:grid-cols-2 lg:grid-cols-4">
                  <div className="sm:col-span-2 lg:col-span-1">
                    <Label htmlFor="debug-push-destination">
                      {m.feeds.preview.debugDestination}
                    </Label>
                    <Select
                      id="debug-push-destination"
                      value={activeDestinationId ?? ""}
                      onChange={(e) =>
                        setPushDestinationId(Number(e.target.value))
                      }
                      className="mt-1 h-8 text-xs"
                    >
                      {channelsWithDestinations.map((ch) => (
                        <optgroup
                          key={ch.id}
                          label={`${ch.name} (${ch.kind.toUpperCase()})`}
                        >
                          {ch.destinations.map((dest) => (
                            <option key={dest.id} value={dest.id}>
                              {dest.name}
                            </option>
                          ))}
                        </optgroup>
                      ))}
                    </Select>
                  </div>

                  <div>
                    <Label htmlFor="debug-push-locale">
                      {m.feeds.preview.debugLanguage}
                    </Label>
                    <Select
                      id="debug-push-locale"
                      value={pushLocale}
                      onChange={(e) => setPushLocale(e.target.value as Locale)}
                      className="mt-1 h-8 text-xs"
                    >
                      <option value="zh-CN">简体中文</option>
                      <option value="en">English</option>
                    </Select>
                  </div>

                  <div>
                    <Label htmlFor="debug-push-timezone">
                      {m.feeds.preview.debugTimezone}
                    </Label>
                    <Input
                      id="debug-push-timezone"
                      list="fc-debug-timezone-options"
                      value={pushTimezone}
                      onChange={(e) => setPushTimezone(e.target.value)}
                      placeholder={m.feeds.preview.debugTimezonePlaceholder(
                        systemTimezone,
                      )}
                      autoComplete="off"
                      spellCheck={false}
                      className="mt-1 h-8 font-mono text-xs"
                    />
                    <datalist id="fc-debug-timezone-options">
                      {timeZones.map((tz) => (
                        <option key={tz} value={tz} />
                      ))}
                    </datalist>
                  </div>

                  {activeChannel?.kind === "telegram" && (
                    <div>
                      <Label htmlFor="debug-push-mode">
                        {m.feeds.preview.debugTelegramMode}
                      </Label>
                      <Select
                        id="debug-push-mode"
                        value={pushMode}
                        onChange={(e) =>
                          setPushMode(e.target.value as TelegramDeliveryMode)
                        }
                        className="mt-1 h-8 text-xs"
                      >
                        <option value="rich_message">
                          {m.routes.modes.rich_message.label}
                        </option>
                        <option value="compact_card">
                          {m.routes.modes.compact_card.label}
                        </option>
                        <option value="media_mode">
                          {m.routes.modes.media_mode.label}
                        </option>
                      </Select>
                    </div>
                  )}
                </div>

                {enabledPluginsWithOptions.length > 0 && (
                  <div className="space-y-2 border-t border-sky-200/70 pt-2.5 dark:border-sky-900/40">
                    <div className="flex items-center gap-1.5 text-[11px] font-semibold text-zinc-600 dark:text-zinc-300">
                      <Puzzle className="h-3 w-3 text-sky-600 dark:text-sky-400" />
                      {m.feeds.preview.debugPluginsLabel}
                    </div>
                    <div className="grid gap-2.5 sm:grid-cols-2 lg:grid-cols-3">
                      {enabledPluginsWithOptions.flatMap((plugin) => {
                        const propEntries = Object.entries(
                          plugin.manifest.route_option_schema?.properties ?? {},
                        ) as Array<[string, PluginRouteOptionPropertySchema]>;
                        const currentCfg = pushPluginOptions[plugin.id] ?? {};

                        if (propEntries.length === 0) {
                          const fieldId = `debug-push-plugin-${plugin.id}-enabled`;
                          const isEnabled = currentCfg.enabled === true;
                          return [
                            <div
                              key={`${plugin.id}.enabled`}
                              className="flex items-end pb-1"
                            >
                              <div className="flex items-center gap-2">
                                <Switch
                                  id={fieldId}
                                  checked={isEnabled}
                                  onCheckedChange={(checked) =>
                                    updatePushPluginField(
                                      plugin.id,
                                      "enabled",
                                      checked ? true : null,
                                    )
                                  }
                                />
                                <label
                                  htmlFor={fieldId}
                                  className="cursor-pointer text-xs font-medium"
                                >
                                  {plugin.manifest.name}
                                </label>
                              </div>
                            </div>,
                          ];
                        }

                        return propEntries.map(([propKey, schema]) => {
                          const fieldVal = currentCfg[propKey];
                          const fieldId = `debug-push-plugin-${plugin.id}-${propKey}`;
                          const fieldLabel =
                            propEntries.length === 1
                              ? plugin.manifest.name
                              : `${plugin.manifest.name} · ${schema.title || propKey}`;

                          if (
                            (schema.type === "select" &&
                              schema.source === "plugin_instances") ||
                            propKey === "provider_id"
                          ) {
                            const selectedId =
                              typeof fieldVal === "number" ? fieldVal : null;
                            return (
                              <div key={`${plugin.id}.${propKey}`}>
                                <Label htmlFor={fieldId}>{fieldLabel}</Label>
                                <Select
                                  id={fieldId}
                                  value={
                                    selectedId !== null
                                      ? String(selectedId)
                                      : ""
                                  }
                                  onChange={(e) => {
                                    const raw = e.target.value;
                                    updatePushPluginField(
                                      plugin.id,
                                      propKey,
                                      raw ? Number(raw) : null,
                                    );
                                  }}
                                  className="mt-1 h-8 text-xs"
                                >
                                  {schema.nullable !== false && (
                                    <option value="">
                                      {plugin.instances.length === 0
                                        ? `${m.common.disabled} (${m.feeds.preview.debugPluginNoProviders})`
                                        : m.common.disabled}
                                    </option>
                                  )}
                                  {plugin.instances.map((inst) => (
                                    <option key={inst.id} value={inst.id}>
                                      {inst.name}
                                      {!inst.enabled
                                        ? ` (${m.common.disabled})`
                                        : ""}
                                    </option>
                                  ))}
                                </Select>
                              </div>
                            );
                          }

                          if (
                            Array.isArray(schema.enum) &&
                            schema.enum.length > 0
                          ) {
                            return (
                              <div key={`${plugin.id}.${propKey}`}>
                                <Label htmlFor={fieldId}>{fieldLabel}</Label>
                                <Select
                                  id={fieldId}
                                  value={
                                    fieldVal !== undefined && fieldVal !== null
                                      ? String(fieldVal)
                                      : ""
                                  }
                                  onChange={(e) => {
                                    const raw = e.target.value;
                                    if (!raw) {
                                      updatePushPluginField(
                                        plugin.id,
                                        propKey,
                                        null,
                                      );
                                      return;
                                    }
                                    const matched = schema.enum?.find(
                                      (opt) => String(opt) === raw,
                                    );
                                    updatePushPluginField(
                                      plugin.id,
                                      propKey,
                                      matched !== undefined ? matched : raw,
                                    );
                                  }}
                                  className="mt-1 h-8 text-xs"
                                >
                                  {schema.nullable !== false && (
                                    <option value="">
                                      {m.common.disabled}
                                    </option>
                                  )}
                                  {schema.enum.map((opt) => (
                                    <option
                                      key={String(opt)}
                                      value={String(opt)}
                                    >
                                      {String(opt)}
                                    </option>
                                  ))}
                                </Select>
                              </div>
                            );
                          }

                          if (schema.type === "boolean") {
                            return (
                              <div
                                key={`${plugin.id}.${propKey}`}
                                className="flex items-end pb-1"
                              >
                                <div className="flex items-center gap-2">
                                  <Switch
                                    id={fieldId}
                                    checked={
                                      typeof fieldVal === "boolean"
                                        ? fieldVal
                                        : Boolean(schema.default)
                                    }
                                    onCheckedChange={(checked) =>
                                      updatePushPluginField(
                                        plugin.id,
                                        propKey,
                                        propKey === "enabled" && !checked
                                          ? null
                                          : checked,
                                      )
                                    }
                                  />
                                  <label
                                    htmlFor={fieldId}
                                    className="cursor-pointer text-xs font-medium"
                                  >
                                    {fieldLabel}
                                  </label>
                                </div>
                              </div>
                            );
                          }

                          const isNumeric =
                            schema.type === "number" ||
                            schema.type === "integer";

                          return (
                            <div key={`${plugin.id}.${propKey}`}>
                              <Label htmlFor={fieldId}>{fieldLabel}</Label>
                              <Input
                                id={fieldId}
                                type={isNumeric ? "number" : "text"}
                                step={schema.type === "integer" ? 1 : "any"}
                                value={
                                  Array.isArray(fieldVal)
                                    ? fieldVal.join(", ")
                                    : fieldVal !== undefined &&
                                        fieldVal !== null
                                      ? String(fieldVal)
                                      : ""
                                }
                                onChange={(e) => {
                                  const raw = e.target.value;
                                  if (!raw) {
                                    updatePushPluginField(
                                      plugin.id,
                                      propKey,
                                      null,
                                    );
                                  } else if (schema.type === "array") {
                                    const items = raw
                                      .split(/[\n,]+/)
                                      .map((s) => s.trim())
                                      .filter(Boolean);
                                    updatePushPluginField(
                                      plugin.id,
                                      propKey,
                                      items.length > 0 ? items : null,
                                    );
                                  } else if (isNumeric) {
                                    const num = Number(raw);
                                    if (
                                      Number.isFinite(num) &&
                                      (schema.type !== "integer" ||
                                        Number.isInteger(num))
                                    ) {
                                      updatePushPluginField(
                                        plugin.id,
                                        propKey,
                                        num,
                                      );
                                    }
                                  } else {
                                    updatePushPluginField(
                                      plugin.id,
                                      propKey,
                                      raw,
                                    );
                                  }
                                }}
                                placeholder={schema.placeholder}
                                className="mt-1 h-8 text-xs"
                              />
                            </div>
                          );
                        });
                      })}
                    </div>
                  </div>
                )}

                <div className="space-y-2.5">
                  <div className="flex flex-wrap items-center justify-between gap-3">
                    {activeChannel?.kind === "telegram" ? (
                      <div className="flex flex-wrap items-center gap-4">
                        <div className="flex items-center gap-2">
                          <Switch
                            id="debug-push-show-read-original"
                            checked={pushShowReadOriginal}
                            onCheckedChange={setPushShowReadOriginal}
                          />
                          <label
                            htmlFor="debug-push-show-read-original"
                            className="cursor-pointer text-xs font-medium"
                            title={
                              pushMode === "media_mode"
                                ? m.routes.editor.showReadOriginalMediaDesc
                                : m.routes.editor.showReadOriginalDesc
                            }
                          >
                            {pushMode === "media_mode"
                              ? m.routes.editor.showReadOriginalMediaLabel
                              : m.routes.editor.showReadOriginalLabel}
                          </label>
                        </div>
                        {pushMode === "compact_card" && (
                          <div className="flex items-center gap-2">
                            <Switch
                              id="debug-push-link-preview"
                              checked={pushLinkPreview}
                              onCheckedChange={setPushLinkPreview}
                            />
                            <label
                              htmlFor="debug-push-link-preview"
                              className="cursor-pointer text-xs font-medium"
                            >
                              {m.routes.editor.linkPreviewLabel}
                            </label>
                          </div>
                        )}
                      </div>
                    ) : (
                      <span />
                    )}
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={() => pushMutation.mutate({ key: "latest" })}
                      loading={pushingKey === "latest"}
                      disabled={pushMutation.isPending}
                    >
                      <Send className="h-3.5 w-3.5" />
                      {m.feeds.preview.pushLatest}
                    </Button>
                  </div>
                  {activeChannel?.kind === "telegram" &&
                    pushMode === "media_mode" &&
                    !pushShowReadOriginal && (
                      <div
                        role="status"
                        className="flex items-start gap-2 rounded-lg border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800 dark:border-amber-900/60 dark:bg-amber-950/40 dark:text-amber-200"
                      >
                        <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
                        <span>{m.routes.editor.pureMediaActiveWarning}</span>
                      </div>
                    )}
                </div>
              </>
            )}

            {pushResult && (
              <div
                className={`rounded-md border px-3 py-2 text-xs ${
                  pushResult.ok
                    ? "border-emerald-200 bg-emerald-50 text-emerald-800 dark:border-emerald-900/60 dark:bg-emerald-950/40 dark:text-emerald-200"
                    : "border-rose-200 bg-rose-50 text-rose-700 dark:border-rose-900/60 dark:bg-rose-950/40 dark:text-rose-300"
                }`}
              >
                {pushResult.title && (
                  <div className="font-semibold">{pushResult.title}</div>
                )}
                <div className="break-words whitespace-pre-wrap">
                  {pushResult.message}
                </div>
              </div>
            )}
          </div>
        )}

        {result && (
          <div className="space-y-3 border-t border-zinc-200 pt-3 dark:border-zinc-800">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex items-center gap-2">
                {result.favicon_url && (
                  <img
                    src={result.favicon_url}
                    alt=""
                    className="h-4 w-4 rounded-xs"
                  />
                )}
                <span className="text-sm font-semibold">
                  {result.feed_title || m.feeds.preview.untitledFeed}
                </span>
                <Badge variant="mono">
                  {m.feeds.preview.itemsCount(result.items.length)}
                </Badge>
              </div>
              <span className="text-xs text-zinc-500">
                {m.feeds.preview.matchedSummary}{" "}
                <strong>
                  {result.items.filter((i) => i.matched_filter).length}
                </strong>{" "}
                / {result.items.length}
              </span>
            </div>

            <div className="max-h-96 space-y-2 overflow-y-auto pr-1">
              {result.items.map((item) => {
                const expanded =
                  expandedFingerprint === item.fingerprint_sha256;
                return (
                  <div
                    key={item.fingerprint_sha256}
                    className="rounded-lg border border-zinc-200 bg-white p-3 dark:border-zinc-800 dark:bg-zinc-950"
                  >
                    <div className="flex flex-wrap items-start justify-between gap-2">
                      <div className="min-w-0 flex-1">
                        <div className="flex flex-wrap items-center gap-1.5">
                          {item.matched_filter ? (
                            <Badge variant="success">
                              <Check className="h-3 w-3" />
                              {m.feeds.preview.matchedBadge}
                            </Badge>
                          ) : (
                            <Badge variant="default">
                              <X className="h-3 w-3" />
                              {m.feeds.preview.filteredBadge}
                            </Badge>
                          )}
                          {item.full_content_extracted && (
                            <Badge variant="info">{m.common.readability}</Badge>
                          )}
                          {item.media_urls.length > 0 && (
                            <Badge variant="outline">
                              {m.feeds.preview.mediaCount(
                                item.media_urls.length,
                              )}
                            </Badge>
                          )}
                          <span className="font-mono text-[10px] text-zinc-400">
                            sha256:{item.fingerprint_sha256.slice(0, 12)}
                          </span>
                        </div>
                        <div className="mt-1 text-xs font-semibold text-zinc-900 dark:text-zinc-100">
                          {item.canonical_url ? (
                            <a
                              href={item.canonical_url}
                              target="_blank"
                              rel="noopener noreferrer"
                              className="hover:underline"
                            >
                              {item.title}
                            </a>
                          ) : (
                            item.title
                          )}
                        </div>
                        {item.filter_reason && (
                          <p className="mt-0.5 text-[11px] text-amber-600 dark:text-amber-400">
                            {m.feeds.preview.filterNote(item.filter_reason)}
                          </p>
                        )}
                        {item.first_sentence && (
                          <p className="mt-1 text-xs text-zinc-600 dark:text-zinc-400">
                            <span className="font-mono text-[10px] text-zinc-400">
                              {m.feeds.preview.firstSentenceTag}
                            </span>
                            {item.first_sentence}
                          </p>
                        )}
                      </div>
                      <div className="flex shrink-0 items-center gap-1">
                        {allDestinations.length > 0 && (
                          <Button
                            variant="outline"
                            size="sm"
                            onClick={() =>
                              pushMutation.mutate({
                                key: item.fingerprint_sha256,
                                fingerprint: item.fingerprint_sha256,
                              })
                            }
                            loading={pushingKey === item.fingerprint_sha256}
                            disabled={pushMutation.isPending}
                          >
                            <Send className="h-3.5 w-3.5" />
                            {m.feeds.preview.pushThisItem}
                          </Button>
                        )}
                        <Button
                          variant="ghost"
                          size="sm"
                          onClick={() =>
                            setExpandedFingerprint(
                              expanded ? null : item.fingerprint_sha256,
                            )
                          }
                        >
                          <FileCode2 className="h-3.5 w-3.5" />
                          {expanded
                            ? m.feeds.preview.collapse
                            : m.feeds.preview.body}
                        </Button>
                      </div>
                    </div>

                    {expanded && (
                      <div className="mt-2.5 space-y-2 border-t border-zinc-100 pt-2.5 text-xs dark:border-zinc-800">
                        {item.summary_text && (
                          <p className="whitespace-pre-wrap text-zinc-600 dark:text-zinc-300">
                            {item.summary_text}
                          </p>
                        )}
                        {item.content_html_preview && (
                          <pre className="max-h-44 overflow-auto rounded bg-zinc-900 p-2.5 font-mono text-[11px] text-zinc-200">
                            {item.content_html_preview}
                          </pre>
                        )}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          </div>
        )}
      </div>
    </Modal>
  );
}

// ---------------------------------------------------------------------------
// Sub-component: OPML Import Modal (`POST /api/v1/feeds/opml/import`)
// ---------------------------------------------------------------------------

function OpmlImportModal({
  open,
  onClose,
}: {
  open: boolean;
  onClose: () => void;
}) {
  const { m } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();
  const [opmlXml, setOpmlXml] = useState("");
  const [silentInit, setSilentInit] = useState(true);
  const [err, setErr] = useState<string | null>(null);

  const importMutation = useMutation({
    mutationFn: () =>
      api.feeds.importOpml({
        opml_xml: opmlXml,
        silent_init: silentInit,
      }),
    onSuccess: (res) => {
      toast.success(
        m.feeds.opml.toastDoneTitle,
        m.feeds.opml.toastDoneDesc(
          res.imported_count,
          res.skipped_existing_count,
        ),
      );
      void queryClient.invalidateQueries({ queryKey: ["feeds"] });
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
      onClose();
    },
    onError: (e) => setErr(errorMessage(e)),
  });

  const handleFileUpload = (e: ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    if (!file) return;
    const reader = new FileReader();
    reader.onload = () => {
      if (typeof reader.result === "string") {
        setOpmlXml(reader.result);
        setErr(null);
      }
    };
    reader.readAsText(file);
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      title={m.feeds.opml.title}
      description={m.feeds.opml.desc}
      footer={
        <>
          <Button variant="outline" onClick={onClose}>
            {m.common.cancel}
          </Button>
          <Button
            onClick={() => {
              if (!opmlXml.trim()) {
                setErr(m.feeds.opml.errEmptyXml);
                return;
              }
              importMutation.mutate();
            }}
            loading={importMutation.isPending}
          >
            <Upload className="h-4 w-4" />
            {m.feeds.opml.importBtn}
          </Button>
        </>
      }
    >
      <div className="space-y-4">
        <div>
          <Label htmlFor="opml-file">{m.feeds.opml.fileLabel}</Label>
          <Input
            id="opml-file"
            type="file"
            accept=".opml,.xml,text/xml,application/xml"
            onChange={handleFileUpload}
            className="mt-1.5 cursor-pointer file:mr-3 file:rounded file:border-0 file:bg-zinc-900 file:px-2.5 file:py-1 file:text-xs file:font-medium file:text-white dark:file:bg-zinc-100 dark:file:text-zinc-900"
          />
        </div>

        <div>
          <Label htmlFor="opml-xml">{m.feeds.opml.xmlLabel}</Label>
          <Textarea
            id="opml-xml"
            value={opmlXml}
            onChange={(e) => {
              setOpmlXml(e.target.value);
              setErr(null);
            }}
            placeholder='<?xml version="1.0" encoding="UTF-8"?><opml version="2.0">…</opml>'
            rows={7}
            className="mt-1.5 font-mono text-xs"
          />
          <FieldHint>{m.feeds.opml.dedupHint}</FieldHint>
        </div>

        <div className="rounded-lg border border-zinc-200/80 bg-zinc-50/60 p-3.5 dark:border-zinc-800 dark:bg-zinc-950/60">
          <Switch
            id="opml-silent-init"
            checked={silentInit}
            onCheckedChange={setSilentInit}
            label={m.feeds.opml.silentInitLabel}
            description={m.feeds.opml.silentInitDesc}
          />
        </div>

        <FieldError message={err} />
      </div>
    </Modal>
  );
}
