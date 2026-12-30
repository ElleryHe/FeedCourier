import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  AlertTriangle,
  Archive,
  ArrowRight,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Circle,
  Clock,
  Database,
  Download,
  Fingerprint,
  PauseCircle,
  RefreshCw,
  Send,
  ShieldAlert,
  Play,
  Sparkles,
  Trash2,
} from "lucide-react";
import { useState } from "react";
import { api } from "@/api/client";
import type { FeedHealthStatus, TaskStatus } from "@/api/types";
import type { NavSection } from "@/components/layout/AppShell";
import {
  Badge,
  Button,
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
  QueryErrorState,
} from "@/components/ui/primitives";
import { useToast } from "@/components/ui/toast";
import { useI18n } from "@/i18n";
import {
  cn,
  errorMessage,
  formatDateTime,
  formatRelativeTime,
} from "@/lib/utils";

export interface OverviewViewProps {
  onNavigateFeeds: (status?: FeedHealthStatus) => void;
  onNavigateTasks: (status?: TaskStatus) => void;
  onNavigateSection: (section: NavSection) => void;
}

export function OverviewView({
  onNavigateFeeds,
  onNavigateTasks,
  onNavigateSection,
}: OverviewViewProps) {
  const { locale, m } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const overviewQuery = useQuery({
    queryKey: ["overview"],
    queryFn: () => api.overview.get(),
    refetchInterval: 15_000,
  });

  const channelsQuery = useQuery({
    queryKey: ["channels"],
    queryFn: () => api.channels.list(),
  });

  const routesQuery = useQuery({
    queryKey: ["routes"],
    queryFn: () => api.routes.list(),
  });

  const [telemetryExpanded, setTelemetryExpanded] = useState(false);

  const queueQuery = useQuery({
    queryKey: ["task-queue"],
    queryFn: () => api.tasks.queue(),
    refetchInterval: 15_000,
  });
  const queue = queueQuery.data;

  const resumeMutation = useMutation({
    mutationFn: () => api.tasks.updateQueue({ action: "resume" }),
    onSuccess: (res) => {
      queryClient.setQueryData(["task-queue"], res);
      toast.success(m.tasks.queue.toastResumed);
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
      void queryClient.invalidateQueries({ queryKey: ["tasks"] });
    },
    onError: (err) => {
      toast.error(m.tasks.queue.toastResumeFailed, errorMessage(err));
    },
  });

  const gcMutation = useMutation({
    mutationFn: () => api.maintenance.runGc(),
    onSuccess: (res) => {
      toast.success(
        m.overview.gcDoneTitle,
        m.overview.gcDoneDesc(res.purged_entries),
      );
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
    },
    onError: (err) => {
      toast.error(m.overview.gcFailedTitle, errorMessage(err));
    },
  });

  const backupMutation = useMutation({
    mutationFn: () => api.maintenance.downloadBackup(),
    onSuccess: (filename) => {
      toast.success(
        m.overview.backupDoneTitle,
        m.overview.backupDoneDesc(filename),
      );
    },
    onError: (err) => {
      toast.error(m.overview.backupFailedTitle, errorMessage(err));
    },
  });

  const data = overviewQuery.data;
  const metricsUnavailable =
    overviewQuery.isLoading || (overviewQuery.isError && !data);

  const totalFeeds =
    (data?.feeds.active ?? 0) +
    (data?.feeds.backoff ?? 0) +
    (data?.feeds.circuit_open ?? 0) +
    (data?.feeds.paused ?? 0);
  const totalTasks =
    (data?.tasks.queued ?? 0) +
    (data?.tasks.delivering ?? 0) +
    (data?.tasks.retrying ?? 0) +
    (data?.tasks.deferred ?? 0) +
    (data?.tasks.dead_letter ?? 0) +
    (data?.tasks.ignored ?? 0) +
    (data?.tasks.delivered ?? 0);
  const channelsList = channelsQuery.data;
  const routesList = routesQuery.data;
  const totalChannels = channelsList?.length ?? 0;
  const totalDestinations = (channelsList ?? []).reduce(
    (sum, ch) => sum + ch.destinations.length,
    0,
  );
  const totalRoutes = routesList?.length ?? 0;

  const setupDataReady = Boolean(data && channelsList && routesList);
  const hasFeeds = totalFeeds > 0;
  const hasDestinations = totalDestinations > 0;
  const hasRoutes = totalRoutes > 0;
  const completedSetupSteps =
    Number(hasFeeds) + Number(hasDestinations) + Number(hasRoutes);
  const setupIncomplete = setupDataReady && completedSetupSteps < 3;
  const allTelemetryZero =
    setupDataReady &&
    totalFeeds === 0 &&
    totalTasks === 0 &&
    (data?.entries.total_fingerprints ?? 0) === 0 &&
    (data?.entries.active_payloads ?? 0) === 0;
  const shouldCollapseTelemetry = setupIncomplete && allTelemetryZero;

  const setupSteps = [
    {
      key: "feeds",
      done: hasFeeds,
      title: m.overview.onboarding.stepFeedsTitle,
      desc: m.overview.onboarding.stepFeedsDesc,
      cta: m.overview.onboarding.stepFeedsCta,
      onClick: () => onNavigateSection("feeds"),
    },
    {
      key: "channels",
      done: hasDestinations,
      title: m.overview.onboarding.stepChannelsTitle,
      desc: m.overview.onboarding.stepChannelsDesc,
      cta: m.overview.onboarding.stepChannelsCta,
      onClick: () => onNavigateSection("channels"),
    },
    {
      key: "routes",
      done: hasRoutes,
      title: m.overview.onboarding.stepRoutesTitle,
      desc: m.overview.onboarding.stepRoutesDesc,
      cta: m.overview.onboarding.stepRoutesCta,
      onClick: () => onNavigateSection("routes"),
    },
  ];

  const feedCards: Array<{
    key: FeedHealthStatus;
    label: string;
    count: number;
    icon: typeof CheckCircle2;
    tone: string;
  }> = [
    {
      key: "active",
      label: m.status.feed.active,
      count: data?.feeds.active ?? 0,
      icon: CheckCircle2,
      tone: "text-emerald-600 dark:text-emerald-400",
    },
    {
      key: "backoff",
      label: m.status.feed.backoff,
      count: data?.feeds.backoff ?? 0,
      icon: Clock,
      tone: "text-amber-600 dark:text-amber-400",
    },
    {
      key: "circuit_open",
      label: m.status.feed.circuit_open,
      count: data?.feeds.circuit_open ?? 0,
      icon: ShieldAlert,
      tone: "text-rose-600 dark:text-rose-400",
    },
    {
      key: "paused",
      label: m.status.feed.paused,
      count: data?.feeds.paused ?? 0,
      icon: PauseCircle,
      tone: "text-zinc-500 dark:text-zinc-400",
    },
  ];

  const taskCards: Array<{
    key: TaskStatus;
    label: string;
    count: number;
    badge: "default" | "info" | "warning" | "danger" | "success" | "outline";
  }> = [
    {
      key: "queued",
      label: m.status.task.queued,
      count: data?.tasks.queued ?? 0,
      badge: "default",
    },
    {
      key: "delivering",
      label: m.status.task.deliveringLeased,
      count: data?.tasks.delivering ?? 0,
      badge: "info",
    },
    {
      key: "retrying",
      label: m.status.task.retrying,
      count: data?.tasks.retrying ?? 0,
      badge: "warning",
    },
    {
      key: "deferred",
      label: m.status.task.quotaDeferred,
      count: data?.tasks.deferred ?? 0,
      badge: "warning",
    },
    {
      key: "dead_letter",
      label: m.status.task.dead_letter,
      count: data?.tasks.dead_letter ?? 0,
      badge: "danger",
    },
    {
      key: "ignored",
      label: m.status.task.ignored,
      count: data?.tasks.ignored ?? 0,
      badge: "outline",
    },
    {
      key: "delivered",
      label: m.status.task.delivered,
      count: data?.tasks.delivered ?? 0,
      badge: "success",
    },
  ];

  return (
    <div className="space-y-6">
      {/* Page Header */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-lg font-bold tracking-tight">
            {m.overview.title}
          </h1>
          <p className="text-xs text-zinc-500 dark:text-zinc-400">
            {m.overview.subtitle}
          </p>
        </div>
        <Button
          variant="outline"
          size="sm"
          onClick={() => void overviewQuery.refetch()}
          loading={overviewQuery.isFetching}
        >
          <RefreshCw className="h-3.5 w-3.5" />
          {m.common.refresh}
        </Button>
      </div>

      {queue?.paused && (
        <Card className="border-amber-300 bg-amber-50/70 dark:border-amber-900/60 dark:bg-amber-950/30">
          <CardContent className="flex flex-wrap items-center justify-between gap-3 pt-5">
            <div className="flex items-start gap-2.5 text-xs text-amber-800 dark:text-amber-200">
              <PauseCircle className="mt-0.5 h-4 w-4 shrink-0" />
              <div>
                <div className="font-semibold">
                  {m.overview.queuePausedTitle}
                </div>
                <p className="mt-0.5 text-amber-700 dark:text-amber-300/90">
                  {queue.resume_at
                    ? m.overview.queuePausedUntil(
                        formatDateTime(queue.resume_at),
                        formatRelativeTime(queue.resume_at),
                      )
                    : m.overview.queuePausedIndefinitely}
                </p>
              </div>
            </div>
            <div className="flex items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                onClick={() => onNavigateSection("tasks")}
              >
                {m.overview.queueManage}
              </Button>
              <Button
                size="sm"
                onClick={() => resumeMutation.mutate()}
                loading={resumeMutation.isPending}
              >
                <Play className="h-3.5 w-3.5" />
                {m.tasks.queue.resumeBtn}
              </Button>
            </div>
          </CardContent>
        </Card>
      )}

      {overviewQuery.isError && (
        <QueryErrorState
          label={m.overview.loadError}
          error={overviewQuery.error}
          onRetry={() => void overviewQuery.refetch()}
          isFetching={overviewQuery.isFetching}
        />
      )}

      {/* Contextual Getting Started Checklist (shown until feeds, destinations & routes exist) */}
      {setupIncomplete && (
        <Card className="border-emerald-200/80 bg-gradient-to-br from-emerald-50/50 via-white to-white dark:border-emerald-900/50 dark:from-emerald-950/20 dark:via-zinc-900 dark:to-zinc-900">
          <CardHeader>
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <CardTitle>{m.overview.onboarding.title}</CardTitle>
                <CardDescription className="mt-1">
                  {m.overview.onboarding.subtitle}
                </CardDescription>
              </div>
              <Badge variant={completedSetupSteps > 0 ? "info" : "outline"}>
                {m.overview.onboarding.progress(completedSetupSteps, 3)}
              </Badge>
            </div>
          </CardHeader>
          <CardContent className="space-y-2.5">
            {setupSteps.map((step, index) => (
              <div
                key={step.key}
                className={cn(
                  "flex flex-wrap items-center justify-between gap-3 rounded-lg border px-3.5 py-3 transition-colors",
                  step.done
                    ? "border-emerald-200/70 bg-emerald-50/40 dark:border-emerald-900/40 dark:bg-emerald-950/20"
                    : "border-zinc-200 bg-white dark:border-zinc-800 dark:bg-zinc-950/40",
                )}
              >
                <div className="flex min-w-0 items-start gap-3">
                  {step.done ? (
                    <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
                  ) : (
                    <Circle className="mt-0.5 h-4 w-4 shrink-0 text-zinc-400 dark:text-zinc-500" />
                  )}
                  <div className="min-w-0">
                    <div className="flex items-center gap-2 text-xs font-semibold text-zinc-900 dark:text-zinc-100">
                      <span>
                        {index + 1}. {step.title}
                      </span>
                      {step.done && (
                        <Badge variant="success">
                          {m.overview.onboarding.doneBadge}
                        </Badge>
                      )}
                    </div>
                    <p className="mt-0.5 text-xs text-zinc-500 dark:text-zinc-400">
                      {step.desc}
                    </p>
                  </div>
                </div>
                <Button
                  variant={step.done ? "ghost" : "outline"}
                  size="sm"
                  onClick={step.onClick}
                >
                  {step.cta}
                  <ArrowRight className="h-3.5 w-3.5" />
                </Button>
              </div>
            ))}
          </CardContent>
        </Card>
      )}

      {/* Compact Delivery Channels Status Card when telemetry is collapsed on fresh install */}
      {shouldCollapseTelemetry && !telemetryExpanded && (
        <Card>
          <CardHeader>
            <div className="flex items-center justify-between">
              <div className="flex items-center gap-2">
                <Send className="h-4 w-4 text-sky-600 dark:text-sky-400" />
                <CardTitle>{m.overview.cooldownsTitle}</CardTitle>
              </div>
              <button
                type="button"
                onClick={() => onNavigateSection("channels")}
                className="cursor-pointer text-xs text-zinc-500 hover:text-zinc-900 dark:hover:text-zinc-200"
              >
                {m.overview.channelsLink}
              </button>
            </div>
            <CardDescription>{m.overview.cooldownsDesc}</CardDescription>
          </CardHeader>
          <CardContent>
            {totalChannels === 0 ? (
              <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-dashed border-zinc-200 px-3.5 py-4 text-xs text-zinc-500 dark:border-zinc-800 dark:text-zinc-400">
                <span>{m.overview.cooldownsNoChannels}</span>
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => onNavigateSection("channels")}
                >
                  {m.overview.goToChannels}
                  <ArrowRight className="h-3.5 w-3.5" />
                </Button>
              </div>
            ) : (
              <div className="flex items-center gap-2.5 rounded-lg border border-dashed border-zinc-200 px-3.5 py-4 text-xs text-zinc-500 dark:border-zinc-800 dark:text-zinc-400">
                <Sparkles className="h-4 w-4 shrink-0 text-emerald-500" />
                <span>{m.overview.noCooldowns}</span>
              </div>
            )}
          </CardContent>
        </Card>
      )}

      {/* Collapsible Telemetry & Maintenance Toggle on Empty First-Run */}
      {shouldCollapseTelemetry && (
        <Card>
          <button
            type="button"
            aria-expanded={telemetryExpanded}
            onClick={() => setTelemetryExpanded((prev) => !prev)}
            className="flex w-full cursor-pointer items-center justify-between gap-3 px-5 py-3.5 text-left transition-colors hover:bg-zinc-50/70 dark:hover:bg-zinc-800/40"
          >
            <div className="flex items-center gap-2.5">
              {telemetryExpanded ? (
                <ChevronDown className="h-4 w-4 text-zinc-500" />
              ) : (
                <ChevronRight className="h-4 w-4 text-zinc-500" />
              )}
              <div>
                <div className="text-xs font-semibold text-zinc-900 dark:text-zinc-100">
                  {m.overview.onboarding.telemetryToggleTitle}
                </div>
                <div className="text-[11px] text-zinc-500 dark:text-zinc-400">
                  {m.overview.onboarding.telemetryToggleDesc}
                </div>
              </div>
            </div>
            <span className="text-xs font-medium text-zinc-600 dark:text-zinc-400">
              {telemetryExpanded
                ? m.overview.onboarding.hideTelemetry
                : m.overview.onboarding.showTelemetry}
            </span>
          </button>
        </Card>
      )}

      {(!shouldCollapseTelemetry || telemetryExpanded) && (
        <div className="space-y-6">
          {/* Feed Health Section */}
      <section className="space-y-2.5">
        <div className="flex items-center justify-between">
          <h2 className="text-xs font-semibold tracking-wider text-zinc-500 uppercase dark:text-zinc-400">
            {m.overview.subscriptionHealth}
          </h2>
          <button
            type="button"
            onClick={() => onNavigateFeeds()}
            className="cursor-pointer text-xs font-medium text-zinc-600 hover:text-zinc-900 dark:text-zinc-400 dark:hover:text-zinc-100"
          >
            {m.overview.manageFeeds}
          </button>
        </div>
        <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
          {feedCards.map((item) => {
            const Icon = item.icon;
            return (
              <button
                key={item.key}
                type="button"
                onClick={() => onNavigateFeeds(item.key)}
                className="cursor-pointer rounded-xl border border-zinc-200/90 bg-white p-4 text-left transition-colors hover:border-zinc-300 hover:bg-zinc-50/70 dark:border-zinc-800 dark:bg-zinc-900 dark:hover:border-zinc-700"
              >
                <div className="flex items-center justify-between">
                  <span className="text-xs font-medium text-zinc-500 dark:text-zinc-400">
                    {item.label}
                  </span>
                  <Icon className={cn("h-4 w-4", item.tone)} />
                </div>
                <div className="mt-2 font-mono text-2xl font-bold tracking-tight">
                  {metricsUnavailable ? "—" : item.count}
                </div>
              </button>
            );
          })}
        </div>
      </section>

      {/* Outbox Pipeline Section */}
      <section className="space-y-2.5">
        <div className="flex items-center justify-between">
          <h2 className="text-xs font-semibold tracking-wider text-zinc-500 uppercase dark:text-zinc-400">
            {m.overview.outboxHeading}
          </h2>
          <button
            type="button"
            onClick={() => onNavigateTasks()}
            className="cursor-pointer text-xs font-medium text-zinc-600 hover:text-zinc-900 dark:text-zinc-400 dark:hover:text-zinc-100"
          >
            {m.overview.inspectOutbox}
          </button>
        </div>
        <div className="grid grid-cols-2 gap-3 sm:grid-cols-4 lg:grid-cols-7">
          {taskCards.map((item) => (
            <button
              key={item.key}
              type="button"
              onClick={() => onNavigateTasks(item.key)}
              className={cn(
                "cursor-pointer rounded-xl border border-zinc-200/90 bg-white p-3.5 text-left transition-colors hover:border-zinc-300 dark:border-zinc-800 dark:bg-zinc-900 dark:hover:border-zinc-700",
                item.key === "dead_letter" &&
                  item.count > 0 &&
                  "border-rose-300 bg-rose-50/40 dark:border-rose-900/70 dark:bg-rose-950/20",
              )}
            >
              <Badge variant={item.badge}>{item.label}</Badge>
              <div className="mt-2.5 font-mono text-xl font-bold">
                {metricsUnavailable ? "—" : item.count}
              </div>
            </button>
          ))}
        </div>
      </section>

      {/* Bottom Grid: Deduplication Store + Channel Cooldowns + Maintenance */}
      <div className="grid gap-4 lg:grid-cols-3">
        {/* Fingerprints vs Ephemeral Payloads */}
        <Card>
          <CardHeader>
            <div className="flex items-center gap-2">
              <Fingerprint className="h-4 w-4 text-emerald-600 dark:text-emerald-400" />
              <CardTitle>{m.overview.fingerprintsTitle}</CardTitle>
            </div>
            <CardDescription>{m.overview.fingerprintsDesc}</CardDescription>
          </CardHeader>
          <CardContent className="space-y-3">
            <div className="flex items-center justify-between rounded-lg bg-zinc-50 px-3.5 py-2.5 dark:bg-zinc-950">
              <div>
                <div className="text-xs font-medium text-zinc-700 dark:text-zinc-300">
                  {m.overview.permanentFingerprints}
                </div>
                <div className="text-[11px] text-zinc-500">
                  {m.overview.permanentFingerprintsSub}
                </div>
              </div>
              <span className="font-mono text-lg font-bold">
                {metricsUnavailable
                  ? "—"
                  : (data?.entries.total_fingerprints ?? 0).toLocaleString(
                      locale,
                    )}
              </span>
            </div>

            <div className="flex items-center justify-between rounded-lg bg-zinc-50 px-3.5 py-2.5 dark:bg-zinc-950">
              <div>
                <div className="text-xs font-medium text-zinc-700 dark:text-zinc-300">
                  {m.overview.activePayloads}
                </div>
                <div className="text-[11px] text-zinc-500">
                  {m.overview.activePayloadsSub}
                </div>
              </div>
              <span className="font-mono text-lg font-bold text-emerald-600 dark:text-emerald-400">
                {metricsUnavailable
                  ? "—"
                  : (data?.entries.active_payloads ?? 0).toLocaleString(locale)}
              </span>
            </div>
          </CardContent>
        </Card>

        {/* Active Channel Cooldowns */}
        <Card>
          <CardHeader>
            <div className="flex items-center justify-between">
              <div className="flex items-center gap-2">
                <Send className="h-4 w-4 text-sky-600 dark:text-sky-400" />
                <CardTitle>{m.overview.cooldownsTitle}</CardTitle>
              </div>
              <button
                type="button"
                onClick={() => onNavigateSection("channels")}
                className="cursor-pointer text-xs text-zinc-500 hover:text-zinc-900 dark:hover:text-zinc-200"
              >
                {m.overview.channelsLink}
              </button>
            </div>
            <CardDescription>{m.overview.cooldownsDesc}</CardDescription>
          </CardHeader>
          <CardContent>
            {overviewQuery.isError && !data ? (
              <div className="flex items-center gap-2.5 rounded-lg border border-dashed border-rose-200 bg-rose-50/40 px-3.5 py-5 text-xs text-rose-700 dark:border-rose-900/60 dark:bg-rose-950/20 dark:text-rose-300">
                <AlertTriangle className="h-4 w-4 shrink-0" />
                <span>{m.overview.cooldownsUnavailable}</span>
              </div>
            ) : channelsList && totalChannels === 0 ? (
              <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-dashed border-zinc-200 px-3.5 py-4 text-xs text-zinc-500 dark:border-zinc-800 dark:text-zinc-400">
                <span>{m.overview.cooldownsNoChannels}</span>
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => onNavigateSection("channels")}
                >
                  {m.overview.goToChannels}
                  <ArrowRight className="h-3.5 w-3.5" />
                </Button>
              </div>
            ) : !data || data.active_cooldowns.length === 0 ? (
              <div className="flex items-center gap-2.5 rounded-lg border border-dashed border-zinc-200 px-3.5 py-5 text-xs text-zinc-500 dark:border-zinc-800 dark:text-zinc-400">
                <Sparkles className="h-4 w-4 shrink-0 text-emerald-500" />
                <span>{m.overview.noCooldowns}</span>
              </div>
            ) : (
              <div className="space-y-2">
                {data.active_cooldowns.map((cd) => (
                  <div
                    key={cd.channel_id}
                    className="flex items-center justify-between rounded-lg border border-amber-200/80 bg-amber-50/50 px-3 py-2 text-xs dark:border-amber-900/60 dark:bg-amber-950/30"
                  >
                    <div className="min-w-0">
                      <div className="truncate font-medium text-zinc-900 dark:text-zinc-100">
                        {cd.channel_name}
                      </div>
                      <div className="font-mono text-[11px] uppercase text-zinc-500">
                        {cd.kind}
                      </div>
                    </div>
                    <Badge
                      variant="warning"
                      title={formatDateTime(cd.cooldown_until)}
                    >
                      {m.overview.resumes(formatRelativeTime(cd.cooldown_until))}
                    </Badge>
                  </div>
                ))}
              </div>
            )}
          </CardContent>
        </Card>

        {/* Maintenance & Online Backup */}
        <Card>
          <CardHeader>
            <div className="flex items-center gap-2">
              <Database className="h-4 w-4 text-zinc-700 dark:text-zinc-300" />
              <CardTitle>{m.overview.maintenanceTitle}</CardTitle>
            </div>
            <CardDescription>
              {m.overview.maintenanceDescPrefix}{" "}
              <code className="font-mono">VACUUM INTO</code>{" "}
              {m.overview.maintenanceDescSuffix}
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-2.5">
            <Button
              variant="outline"
              className="w-full justify-start"
              onClick={() => gcMutation.mutate()}
              loading={gcMutation.isPending}
            >
              <Trash2 className="h-4 w-4 text-zinc-500" />
              {m.overview.runGcNow}
            </Button>

            <Button
              variant="secondary"
              className="w-full justify-start"
              onClick={() => backupMutation.mutate()}
              loading={backupMutation.isPending}
            >
              <Download className="h-4 w-4 text-zinc-700 dark:text-zinc-200" />
              {m.overview.downloadSnapshot}
            </Button>

            <p className="flex items-center gap-1.5 pt-1 text-[11px] text-zinc-500 dark:text-zinc-400">
              <Archive className="h-3.5 w-3.5 shrink-0" />
              {m.overview.snapshotNote}
            </p>
          </CardContent>
        </Card>
      </div>
        </div>
      )}
    </div>
  );
}
