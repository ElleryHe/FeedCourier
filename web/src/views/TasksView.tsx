import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  AlertTriangle,
  Clock,
  Copy,
  ExternalLink,
  EyeOff,
  FileSearch,
  FileText,
  Film,
  Image as ImageIcon,
  Inbox,
  Info,
  Loader2,
  Music,
  Pause,
  Play,
  RefreshCw,
  RotateCcw,
  Rss,
  Trash2,
} from "lucide-react";
import { useMemo, useState } from "react";
import { api } from "@/api/client";
import type {
  DeleteTasksRequest,
  DeliveryCheckpoint,
  DeliveryTaskDto,
  IgnoreTasksRequest,
  MediaAttachmentDto,
  QueueStateDto,
  RetryTasksRequest,
  TaskStatus,
  UpdateQueueRequest,
} from "@/api/types";
import {
  Badge,
  type BadgeVariant,
  Button,
  Card,
  ConfirmDialog,
  EmptyState,
  FieldError,
  Input,
  Modal,
  Select,
  Switch,
} from "@/components/ui/primitives";
import { useToast } from "@/components/ui/toast";
import { useI18n } from "@/i18n";
import type { Messages } from "@/i18n/en";
import { useMediaQuery } from "@/lib/useMediaQuery";
import {
  cn,
  copyToClipboard,
  errorMessage,
  formatDateTime,
  formatRelativeTime,
  isValidHttpUrl,
} from "@/lib/utils";

const EMPTY_TASKS: DeliveryTaskDto[] = [];

export interface TasksViewProps {
  initialStatusFilter?: TaskStatus | "all";
}

const DELIVERED_WARNING_MARKERS = [
  "Link Rewrite partial",
  "hard-bounced",
  "is disabled; kept original",
  "not found; kept original",
  "failed (",
  "timed out after",
  "capped at",
] as const;

function hasDeliveredWarning(task: DeliveryTaskDto): boolean {
  if (task.status !== "delivered") return false;
  if (typeof task.has_warnings === "boolean") {
    return task.has_warnings;
  }
  if (!task.diagnostic_log) return false;
  return (
    task.diagnostic_log.includes("[warn] ") ||
    DELIVERED_WARNING_MARKERS.some((marker) =>
      task.diagnostic_log?.includes(marker),
    )
  );
}

function isTaskPayloadPurged(task: DeliveryTaskDto): boolean {
  if (typeof task.payload_purged === "boolean") {
    return task.payload_purged;
  }
  return task.entry_title === null && !task.entry_summary;
}

function canRetryTask(task: DeliveryTaskDto): boolean {
  if (
    task.status === "dead_letter" ||
    task.status === "retrying" ||
    task.status === "deferred"
  ) {
    return true;
  }
  if (task.status === "ignored") {
    return !isTaskPayloadPurged(task);
  }
  return false;
}

function canIgnoreTask(task: DeliveryTaskDto): boolean {
  return (
    task.status === "dead_letter" ||
    task.status === "retrying" ||
    task.status === "deferred"
  );
}

function canDeleteTask(task: DeliveryTaskDto): boolean {
  return (
    task.status === "dead_letter" ||
    task.status === "retrying" ||
    task.status === "deferred" ||
    task.status === "ignored"
  );
}

function statusBadge(
  task: DeliveryTaskDto,
  m: Messages,
): {
  label: string;
  variant: BadgeVariant;
  warning?: boolean;
} {
  if (hasDeliveredWarning(task)) {
    return {
      label: m.status.task.deliveredWarning,
      variant: "warning",
      warning: true,
    };
  }
  switch (task.status) {
    case "queued":
      return { label: m.status.task.queued, variant: "default" };
    case "delivering":
      return { label: m.status.task.delivering, variant: "info" };
    case "delivered":
      return { label: m.status.task.delivered, variant: "success" };
    case "retrying":
      return { label: m.status.task.retrying, variant: "warning" };
    case "deferred":
      return { label: m.status.task.deferred, variant: "warning" };
    case "dead_letter":
      return { label: m.status.task.dead_letter, variant: "danger" };
    case "ignored":
      return { label: m.status.task.ignored, variant: "outline" };
  }
}

/**
 * Semantic status code badge variant:
 * - `ignored` -> neutral (`default`)
 * - `202` (Notion async accepted) / `429` (rate limit) / transient SMTP 421/45x -> amber (`warning`)
 * - Other `2xx` -> green (`success`)
 * - Permanent `4xx` / `5xx` -> red (`danger`)
 * - Other -> neutral (`default`)
 */
function statusCodeVariant(code: number, status: TaskStatus): BadgeVariant {
  if (status === "ignored") return "default";
  if (code === 202 || code === 429) return "warning";
  if (code >= 200 && code < 300) return "success";
  if (
    (code === 421 || (code >= 450 && code <= 459)) &&
    (status === "retrying" || status === "deferred")
  ) {
    return "warning";
  }
  if (code >= 400) return "danger";
  return "default";
}

/**
 * Semantic attempt count coloring:
 * - `0x` / `1x` -> neutral (`default`)
 * - `2x..5x` -> amber (`warning`)
 * - `>= 6x` (retry limit) -> red (`danger`) (neutral when task is ignored)
 */
function attemptCountVariant(
  attempts: number,
  status?: TaskStatus,
): BadgeVariant {
  if (status === "ignored") return "default";
  if (attempts >= 6) return "danger";
  if (attempts >= 2) return "warning";
  return "default";
}

/** Diagnostic log preview color in table rows matching task status (amber for delivered with warnings). */
function diagnosticRowTextClass(status: TaskStatus, isWarning = false): string {
  if (isWarning) {
    return "text-amber-700 dark:text-amber-400";
  }
  switch (status) {
    case "delivered":
      return "text-emerald-700 dark:text-emerald-400";
    case "retrying":
    case "deferred":
      return "text-amber-700 dark:text-amber-400";
    case "dead_letter":
      return "text-rose-600 dark:text-rose-400";
    case "ignored":
      return "text-zinc-500 dark:text-zinc-400";
    case "queued":
    case "delivering":
      return "text-zinc-600 dark:text-zinc-400";
  }
}

/** Diagnostic log color inside dark modal `<pre>` matching task status. */
function diagnosticModalTextClass(
  status: TaskStatus,
  isWarning = false,
): string {
  if (isWarning) {
    return "text-amber-300";
  }
  switch (status) {
    case "delivered":
      return "text-emerald-300";
    case "retrying":
    case "deferred":
      return "text-amber-300";
    case "dead_letter":
      return "text-rose-300";
    case "ignored":
      return "text-zinc-400";
    case "queued":
    case "delivering":
      return "text-zinc-200";
  }
}

function summarizeCheckpoint(
  cp: DeliveryCheckpoint | null,
  m: Messages,
): string | null {
  if (!cp) return null;
  switch (cp.kind) {
    case "smtp":
      return cp.sent_recipients && cp.sent_recipients.length > 0
        ? m.tasks.checkpoints.smtpSent(cp.sent_recipients.length)
        : m.tasks.checkpoints.smtp;
    case "telegram":
      if (cp.degraded_to_compact) return m.tasks.checkpoints.tgCompact;
      return m.tasks.checkpoints.tgBatch(cp.next_batch_offset);
    case "notion":
      if (cp.async_task_id) {
        return m.tasks.checkpoints.notionAsync(cp.async_task_id.slice(0, 8));
      }
      if (cp.page_id) {
        return m.tasks.checkpoints.notionPage(cp.page_id.slice(0, 8));
      }
      if (cp.create_initiated) {
        return m.tasks.checkpoints.notionFcId;
      }
      return m.tasks.checkpoints.notionDefault;
    case "plugin":
      return m.tasks.checkpoints.plugin;
  }
}

function formatBytes(bytes: number | null): string | null {
  if (bytes === null || !Number.isFinite(bytes) || bytes <= 0) return null;
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function mediaKindIcon(kind: MediaAttachmentDto["kind"]) {
  switch (kind) {
    case "image":
      return ImageIcon;
    case "video":
      return Film;
    case "audio":
      return Music;
    case "document":
      return FileText;
  }
}

const PAUSE_PRESETS = [
  { id: "forever", secs: null },
  { id: "15m", secs: 15 * 60 },
  { id: "30m", secs: 30 * 60 },
  { id: "1h", secs: 60 * 60 },
  { id: "3h", secs: 3 * 60 * 60 },
  { id: "6h", secs: 6 * 60 * 60 },
  { id: "custom", secs: null },
] as const;

type PausePresetId = (typeof PAUSE_PRESETS)[number]["id"];

function isFuture(value: string | null | undefined): boolean {
  if (!value) return false;
  const t = Date.parse(value);
  return Number.isFinite(t) && t > Date.now();
}

function QueueControlBar({ queue }: { queue: QueueStateDto | undefined }) {
  const { m } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();
  const [preset, setPreset] = useState<PausePresetId>("forever");
  const [customAt, setCustomAt] = useState("");
  const [error, setError] = useState<string | null>(null);

  const paused = queue?.paused === true;

  const mutation = useMutation({
    mutationFn: (payload: UpdateQueueRequest) => api.tasks.updateQueue(payload),
    onSuccess: (res) => {
      queryClient.setQueryData(["task-queue"], res);
      void queryClient.invalidateQueries({ queryKey: ["tasks"] });
      toast.success(
        res.paused ? m.tasks.queue.toastPaused : m.tasks.queue.toastResumed,
      );
      setError(null);
    },
    onError: (err) => {
      setError(errorMessage(err));
    },
  });

  const handlePause = () => {
    setError(null);
    const chosen = PAUSE_PRESETS.find((p) => p.id === preset);
    if (preset === "custom") {
      const when = customAt ? new Date(customAt) : null;
      if (
        !when ||
        Number.isNaN(when.getTime()) ||
        when.getTime() <= Date.now()
      ) {
        setError(m.tasks.queue.errCustomPast);
        return;
      }
      mutation.mutate({ action: "pause", resume_at: when.toISOString() });
      return;
    }
    mutation.mutate(
      chosen?.secs
        ? { action: "pause", resume_in_secs: chosen.secs }
        : { action: "pause" },
    );
  };

  return (
    <Card
      className={`p-3.5 ${
        paused
          ? "border-amber-300 bg-amber-50/70 dark:border-amber-900/60 dark:bg-amber-950/30"
          : ""
      }`}
    >
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex min-w-0 items-center gap-2.5">
          {paused ? (
            <Pause className="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
          ) : (
            <Play className="h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
          )}
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-xs font-semibold">
                {m.tasks.queue.title}
              </span>
              <Badge variant={paused ? "warning" : "success"}>
                {paused ? m.tasks.queue.paused : m.tasks.queue.running}
              </Badge>
            </div>
            <p className="mt-0.5 text-[11px] text-zinc-500 dark:text-zinc-400">
              {paused
                ? queue?.resume_at
                  ? m.tasks.queue.pausedUntil(
                      formatDateTime(queue.resume_at),
                      formatRelativeTime(queue.resume_at),
                    )
                  : m.tasks.queue.pausedIndefinitely
                : m.tasks.queue.runningHint}
            </p>
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Select
            value={preset}
            onChange={(e) => {
              setPreset(e.target.value as PausePresetId);
              setError(null);
            }}
            aria-label={m.tasks.queue.durationLabel}
            className="h-8 w-auto text-xs"
          >
            {PAUSE_PRESETS.map((p) => (
              <option key={p.id} value={p.id}>
                {m.tasks.queue.presets[p.id]}
              </option>
            ))}
          </Select>
          {preset === "custom" && (
            <Input
              type="datetime-local"
              value={customAt}
              onChange={(e) => {
                setCustomAt(e.target.value);
                setError(null);
              }}
              aria-label={m.tasks.queue.customLabel}
              className="h-8 w-auto text-xs"
            />
          )}
          <Button
            variant="outline"
            size="sm"
            onClick={handlePause}
            loading={
              mutation.isPending && mutation.variables?.action === "pause"
            }
          >
            <Pause className="h-3.5 w-3.5" />
            {paused ? m.tasks.queue.updatePause : m.tasks.queue.pauseBtn}
          </Button>
          {paused && (
            <Button
              size="sm"
              onClick={() => mutation.mutate({ action: "resume" })}
              loading={
                mutation.isPending && mutation.variables?.action === "resume"
              }
            >
              <Play className="h-3.5 w-3.5" />
              {m.tasks.queue.resumeBtn}
            </Button>
          )}
        </div>
      </div>
      <FieldError message={error} />
      <p className="mt-2 text-[11px] text-zinc-500 dark:text-zinc-400">
        {m.tasks.queue.orderHint}
      </p>
    </Card>
  );
}

// ---------------------------------------------------------------------------
// Task Inspector Modal (RSS Entry Metadata + Checkpoint + Diagnostic Log)
// ---------------------------------------------------------------------------

function TaskInspectorModal({
  task,
  onClose,
  onRetry,
  onIgnore,
  onRequestDelete,
  actionPending,
}: {
  task: DeliveryTaskDto;
  onClose: () => void;
  onRetry: (id: number) => void;
  onIgnore: (id: number) => void;
  onRequestDelete: (id: number) => void;
  actionPending: boolean;
}) {
  const { m } = useI18n();
  const toast = useToast();
  const [contentTab, setContentTab] = useState<"summary" | "html" | null>(null);

  const entryQuery = useQuery({
    queryKey: ["task-entry", task.id],
    queryFn: () => api.tasks.getEntry(task.id),
  });

  const entry = entryQuery.data;
  const isPayloadPurged = entry
    ? entry.payload_purged
    : isTaskPayloadPurged(task);

  const showRetryBtn =
    task.status === "dead_letter" ||
    task.status === "retrying" ||
    task.status === "deferred" ||
    (task.status === "ignored" && !isPayloadPurged);
  const showIgnoreBtn = canIgnoreTask(task);
  const showDeleteBtn = canDeleteTask(task);

  const handleCopy = async (value: string) => {
    const ok = await copyToClipboard(value);
    if (ok) {
      toast.success(m.tasks.toastCopied);
    }
  };

  const hasSummary = Boolean(
    entry && (entry.summary_text?.trim() || entry.first_sentence?.trim()),
  );
  const hasHtml = Boolean(entry?.content_html?.trim());
  const effectiveContentTab: "summary" | "html" =
    contentTab ?? (hasSummary ? "summary" : hasHtml ? "html" : "summary");

  const modalBadge = statusBadge(task, m);

  return (
    <Modal
      open
      onClose={onClose}
      title={m.tasks.modal.title(task.id)}
      description={`${task.route_name} → ${task.channel_name}${task.destination_name ? ` / ${task.destination_name}` : ""} (${task.channel_kind.toUpperCase()})`}
      size="xl"
      footer={
        <div className="flex w-full flex-wrap items-center justify-between gap-2">
          <div>
            {showDeleteBtn && (
              <Button
                variant="outline"
                size="sm"
                onClick={() => onRequestDelete(task.id)}
                disabled={actionPending}
                className="border-rose-200 text-rose-600 hover:border-rose-300 hover:bg-rose-50 dark:border-rose-900/60 dark:text-rose-400 dark:hover:bg-rose-950/40"
              >
                <Trash2 className="h-3.5 w-3.5" />
                {m.tasks.modal.deleteBtn}
              </Button>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-2">
            {showIgnoreBtn && (
              <Button
                variant="outline"
                size="sm"
                onClick={() => {
                  onIgnore(task.id);
                  onClose();
                }}
                disabled={actionPending}
              >
                <EyeOff className="h-3.5 w-3.5" />
                {m.tasks.modal.ignoreBtn}
              </Button>
            )}
            {showRetryBtn && (
              <Button
                size="sm"
                onClick={() => {
                  onRetry(task.id);
                  onClose();
                }}
                disabled={actionPending || isPayloadPurged}
                title={
                  isPayloadPurged ? m.tasks.modal.requeuePurgedHint : undefined
                }
              >
                <RotateCcw className="h-3.5 w-3.5" />
                {m.tasks.modal.requeueBtn}
              </Button>
            )}
            <Button variant="outline" size="sm" onClick={onClose}>
              {m.common.close}
            </Button>
          </div>
        </div>
      }
    >
      <div className="space-y-4 text-xs">
        {/* Task Status & Timing Summary */}
        <div className="grid grid-cols-2 gap-3 rounded-lg border border-zinc-200 bg-zinc-50/60 p-3 sm:grid-cols-3 dark:border-zinc-800 dark:bg-zinc-950">
          <div>
            <div className="text-zinc-500">{m.tasks.modal.status}</div>
            <div className="mt-1">
              <Badge variant={modalBadge.variant}>
                {modalBadge.warning && (
                  <AlertTriangle className="h-3 w-3 shrink-0" />
                )}
                {modalBadge.label}
              </Badge>
            </div>
          </div>
          <div>
            <div className="text-zinc-500">{m.tasks.modal.attempts}</div>
            <div className="mt-1">
              <Badge
                variant={attemptCountVariant(task.attempt_count, task.status)}
                className="font-mono"
              >
                {task.attempt_count}x
              </Badge>
            </div>
          </div>
          <div>
            <div className="text-zinc-500">{m.tasks.modal.lastStatusCode}</div>
            <div className="mt-1">
              {task.last_status_code !== null ? (
                <Badge
                  variant={statusCodeVariant(
                    task.last_status_code,
                    task.status,
                  )}
                  className="font-mono"
                >
                  {task.last_status_code}
                </Badge>
              ) : (
                <span className="font-mono font-semibold text-zinc-400">—</span>
              )}
            </div>
          </div>
          <div>
            <div className="text-zinc-500">{m.tasks.modal.leaseUntil}</div>
            <div className="mt-0.5 font-mono text-[11px]">
              {formatDateTime(task.lease_until)}
            </div>
          </div>
          <div>
            <div className="text-zinc-500">{m.tasks.modal.nextAttempt}</div>
            <div className="mt-0.5 font-mono text-[11px]">
              {formatDateTime(task.next_attempt_at)}
            </div>
          </div>
          <div>
            <div className="text-zinc-500">{m.tasks.modal.completedAt}</div>
            <div className="mt-0.5 font-mono text-[11px]">
              {formatDateTime(task.completed_at)}
            </div>
          </div>
        </div>

        {/* RSS Entry Metadata Card */}
        <div className="space-y-3 rounded-lg border border-zinc-200 bg-white p-3.5 dark:border-zinc-800 dark:bg-zinc-950/60">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-1.5 font-semibold text-zinc-800 dark:text-zinc-200">
              <Rss className="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
              <span>{m.tasks.modal.entryHeading}</span>
            </div>
            <Badge variant="mono">
              {m.tasks.modal.entryIdBadge(entry?.entry_id ?? task.entry_id)}
            </Badge>
          </div>

          {entryQuery.isLoading ? (
            <div className="flex items-center gap-2 py-2 text-zinc-500">
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
              <span>{m.tasks.modal.entryLoading}</span>
            </div>
          ) : entryQuery.isError ? (
            <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-rose-200 bg-rose-50/60 px-3 py-2 text-rose-700 dark:border-rose-900/60 dark:bg-rose-950/30 dark:text-rose-300">
              <span className="min-w-0 flex-1 break-words">
                {m.tasks.modal.entryLoadError} {errorMessage(entryQuery.error)}
              </span>
              <Button
                variant="outline"
                size="sm"
                onClick={() => void entryQuery.refetch()}
                loading={entryQuery.isFetching}
              >
                <RefreshCw className="h-3 w-3" />
                {m.common.retry}
              </Button>
            </div>
          ) : entry ? (
            <div className="space-y-3">
              {entry.payload_purged && (
                <div className="flex items-start gap-2 rounded-md border border-zinc-200 bg-zinc-50 px-3 py-2 text-[11px] leading-relaxed text-zinc-600 dark:border-zinc-800 dark:bg-zinc-900/80 dark:text-zinc-400">
                  <Info className="mt-0.5 h-3.5 w-3.5 shrink-0 text-zinc-400" />
                  <span>
                    {m.tasks.modal.entryPurgedNotice(
                      entry.payload_purged_at
                        ? formatDateTime(entry.payload_purged_at)
                        : null,
                    )}
                  </span>
                </div>
              )}

              {/* Title + Original Link */}
              <div className="space-y-1">
                <div className="text-[11px] text-zinc-500">
                  {m.tasks.modal.entryTitleLabel}
                </div>
                {entry.title ? (
                  <div className="font-semibold text-zinc-900 dark:text-zinc-100">
                    {entry.title}
                  </div>
                ) : (
                  <div className="italic text-zinc-400">
                    {m.tasks.modal.entryUntitled}
                  </div>
                )}
                {entry.canonical_url && (
                  <div className="flex items-center gap-1.5 pt-0.5">
                    <span className="shrink-0 text-[11px] text-zinc-500">
                      {m.tasks.modal.entryOriginalLink}:
                    </span>
                    {isValidHttpUrl(entry.canonical_url) ? (
                      <a
                        href={entry.canonical_url}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="inline-flex min-w-0 flex-1 items-center gap-1 truncate font-mono text-[11px] text-sky-700 hover:underline dark:text-sky-400"
                        title={entry.canonical_url}
                      >
                        <span className="truncate">{entry.canonical_url}</span>
                        <ExternalLink className="h-3 w-3 shrink-0" />
                      </a>
                    ) : (
                      <span
                        className="min-w-0 flex-1 truncate font-mono text-[11px] text-zinc-600 dark:text-zinc-400"
                        title={entry.canonical_url}
                      >
                        {entry.canonical_url}
                      </span>
                    )}
                    <button
                      type="button"
                      onClick={() => void handleCopy(entry.canonical_url ?? "")}
                      title={m.tasks.modal.entryCopyUrl}
                      aria-label={m.tasks.modal.entryCopyUrl}
                      className="shrink-0 cursor-pointer rounded p-1 text-zinc-400 hover:bg-zinc-100 hover:text-zinc-700 dark:hover:bg-zinc-800 dark:hover:text-zinc-200"
                    >
                      <Copy className="h-3 w-3" />
                    </button>
                  </div>
                )}
              </div>

              {/* Feed / Author / Timestamps / Fingerprint Grid */}
              <div className="grid gap-2.5 rounded-md border border-zinc-200/80 bg-zinc-50/50 p-2.5 sm:grid-cols-2 dark:border-zinc-800 dark:bg-zinc-900/50">
                <div className="min-w-0 sm:col-span-2">
                  <div className="text-[11px] text-zinc-500">
                    {m.tasks.modal.entryFeedLabel}
                  </div>
                  <div className="mt-0.5 flex flex-wrap items-center gap-1.5">
                    <span className="font-medium text-zinc-800 dark:text-zinc-200">
                      {entry.feed_title || entry.feed_url}
                    </span>
                    {entry.feed_site_url &&
                      isValidHttpUrl(entry.feed_site_url) && (
                        <a
                          href={entry.feed_site_url}
                          target="_blank"
                          rel="noopener noreferrer"
                          className="inline-flex items-center text-zinc-400 hover:text-zinc-700 dark:hover:text-zinc-200"
                          title={entry.feed_site_url}
                        >
                          <ExternalLink className="h-3 w-3" />
                        </a>
                      )}
                  </div>
                  <div className="mt-0.5 flex items-center gap-1.5">
                    <span className="shrink-0 text-[10px] text-zinc-400">
                      {m.tasks.modal.entryFeedXmlUrl}:
                    </span>
                    <span
                      className="min-w-0 flex-1 truncate font-mono text-[11px] text-zinc-500 dark:text-zinc-400"
                      title={entry.feed_url}
                    >
                      {entry.feed_url}
                    </span>
                    <button
                      type="button"
                      onClick={() => void handleCopy(entry.feed_url)}
                      title={m.tasks.modal.entryCopyFeedUrl}
                      aria-label={m.tasks.modal.entryCopyFeedUrl}
                      className="shrink-0 cursor-pointer rounded p-1 text-zinc-400 hover:bg-zinc-100 hover:text-zinc-700 dark:hover:bg-zinc-800 dark:hover:text-zinc-200"
                    >
                      <Copy className="h-3 w-3" />
                    </button>
                  </div>
                </div>

                <div className="min-w-0">
                  <div className="text-[11px] text-zinc-500">
                    {m.tasks.modal.entryAuthor}
                  </div>
                  <div
                    className="mt-0.5 truncate text-zinc-800 dark:text-zinc-200"
                    title={entry.author ?? undefined}
                  >
                    {entry.author || "—"}
                  </div>
                </div>

                <div className="min-w-0">
                  <div className="text-[11px] text-zinc-500">
                    {m.tasks.modal.entryFingerprint}
                  </div>
                  <div className="mt-0.5 flex items-center gap-1.5">
                    <code
                      className="truncate font-mono text-[11px] text-zinc-700 dark:text-zinc-300"
                      title={entry.fingerprint_sha256}
                    >
                      {entry.fingerprint_sha256.length > 24
                        ? `${entry.fingerprint_sha256.slice(0, 14)}…${entry.fingerprint_sha256.slice(-8)}`
                        : entry.fingerprint_sha256}
                    </code>
                    <button
                      type="button"
                      onClick={() => void handleCopy(entry.fingerprint_sha256)}
                      title={m.tasks.modal.entryCopyFingerprint}
                      aria-label={m.tasks.modal.entryCopyFingerprint}
                      className="shrink-0 cursor-pointer rounded p-1 text-zinc-400 hover:bg-zinc-100 hover:text-zinc-700 dark:hover:bg-zinc-800 dark:hover:text-zinc-200"
                    >
                      <Copy className="h-3 w-3" />
                    </button>
                  </div>
                </div>

                <div className="min-w-0">
                  <div className="text-[11px] text-zinc-500">
                    {m.tasks.modal.entryPublishedAt}
                  </div>
                  <div className="mt-0.5 font-mono text-[11px] text-zinc-700 dark:text-zinc-300">
                    {entry.published_at ? (
                      <span title={formatRelativeTime(entry.published_at)}>
                        {formatDateTime(entry.published_at)}
                      </span>
                    ) : (
                      "—"
                    )}
                  </div>
                </div>

                <div className="min-w-0">
                  <div className="text-[11px] text-zinc-500">
                    {m.tasks.modal.entryDiscoveredAt}
                  </div>
                  <div
                    className="mt-0.5 font-mono text-[11px] text-zinc-700 dark:text-zinc-300"
                    title={formatRelativeTime(entry.discovered_at)}
                  >
                    {formatDateTime(entry.discovered_at)}
                  </div>
                </div>
              </div>

              {/* Extracted Media Attachments */}
              {entry.media.length > 0 && (
                <div className="space-y-1.5">
                  <div className="font-medium text-zinc-700 dark:text-zinc-300">
                    {m.tasks.modal.entryMediaHeading(entry.media.length)}
                  </div>
                  <div className="max-h-40 space-y-1.5 overflow-y-auto rounded-md border border-zinc-200/80 bg-zinc-50/40 p-2 dark:border-zinc-800 dark:bg-zinc-900/40">
                    {entry.media.map((att, idx) => {
                      const MediaIcon = mediaKindIcon(att.kind);
                      const sizeLabel = formatBytes(att.length_bytes);
                      return (
                        <div
                          key={`${att.url}-${idx}`}
                          className="space-y-1 rounded border border-zinc-200/70 bg-white px-2.5 py-1.5 dark:border-zinc-800 dark:bg-zinc-950"
                        >
                          <div className="flex flex-wrap items-center gap-1.5">
                            <Badge variant="default" className="text-[10px]">
                              <MediaIcon className="h-3 w-3 shrink-0" />
                              {m.tasks.modal.entryMediaKind[att.kind]}
                            </Badge>
                            {att.mime_type && (
                              <Badge variant="mono" className="text-[10px]">
                                {att.mime_type}
                              </Badge>
                            )}
                            {sizeLabel && (
                              <span className="font-mono text-[10px] text-zinc-400">
                                {sizeLabel}
                              </span>
                            )}
                            {att.poster_url &&
                              (isValidHttpUrl(att.poster_url) ? (
                                <a
                                  href={att.poster_url}
                                  target="_blank"
                                  rel="noopener noreferrer"
                                  title={att.poster_url}
                                >
                                  <Badge
                                    variant="info"
                                    className="text-[10px] hover:underline"
                                  >
                                    {m.tasks.modal.entryMediaPoster}
                                    <ExternalLink className="h-2.5 w-2.5" />
                                  </Badge>
                                </a>
                              ) : (
                                <Badge variant="info" className="text-[10px]">
                                  {m.tasks.modal.entryMediaPoster}
                                </Badge>
                              ))}
                          </div>
                          <div className="flex items-center gap-1.5">
                            {isValidHttpUrl(att.url) ? (
                              <a
                                href={att.url}
                                target="_blank"
                                rel="noopener noreferrer"
                                className="inline-flex min-w-0 flex-1 items-center gap-1 truncate font-mono text-[11px] text-sky-700 hover:underline dark:text-sky-400"
                                title={att.url}
                              >
                                <span className="truncate">{att.url}</span>
                                <ExternalLink className="h-2.5 w-2.5 shrink-0" />
                              </a>
                            ) : (
                              <span
                                className="min-w-0 flex-1 truncate font-mono text-[11px] text-zinc-500"
                                title={att.url}
                              >
                                {att.url}
                              </span>
                            )}
                          </div>
                          {att.caption && (
                            <p className="truncate text-[11px] text-zinc-500 dark:text-zinc-400">
                              {att.caption}
                            </p>
                          )}
                        </div>
                      );
                    })}
                  </div>
                </div>
              )}

              {/* Switchable Summary / Raw Sanitized HTML Preview (strictly read-only, never dangerouslySetInnerHTML) */}
              {!entry.payload_purged && (hasSummary || hasHtml) && (
                <div className="space-y-1.5">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <span className="font-medium text-zinc-700 dark:text-zinc-300">
                        {m.tasks.modal.entryContentHeading}
                      </span>
                      <div className="inline-flex items-center gap-0.5 rounded-md border border-zinc-200 bg-zinc-50 p-0.5 dark:border-zinc-800 dark:bg-zinc-900">
                        <button
                          type="button"
                          onClick={() => setContentTab("summary")}
                          className={cn(
                            "cursor-pointer rounded px-2 py-0.5 text-[11px] font-medium transition-colors",
                            effectiveContentTab === "summary"
                              ? "bg-zinc-900 text-white dark:bg-zinc-100 dark:text-zinc-900"
                              : "text-zinc-600 hover:text-zinc-900 dark:text-zinc-400 dark:hover:text-zinc-100",
                          )}
                        >
                          {m.tasks.modal.entryTabSummary}
                        </button>
                        <button
                          type="button"
                          onClick={() => setContentTab("html")}
                          className={cn(
                            "cursor-pointer rounded px-2 py-0.5 text-[11px] font-medium transition-colors",
                            effectiveContentTab === "html"
                              ? "bg-zinc-900 text-white dark:bg-zinc-100 dark:text-zinc-900"
                              : "text-zinc-600 hover:text-zinc-900 dark:text-zinc-400 dark:hover:text-zinc-100",
                          )}
                        >
                          {m.tasks.modal.entryTabHtml}
                        </button>
                      </div>
                    </div>
                    {effectiveContentTab === "html" && entry.content_html && (
                      <Button
                        variant="ghost"
                        size="sm"
                        className="h-6 px-2 text-[11px]"
                        onClick={() => void handleCopy(entry.content_html ?? "")}
                      >
                        <Copy className="h-3 w-3" />
                        {m.tasks.modal.entryCopyHtml}
                      </Button>
                    )}
                  </div>

                  {effectiveContentTab === "summary" ? (
                    <div className="space-y-1.5">
                      {entry.first_sentence &&
                        entry.first_sentence.trim() !==
                          entry.summary_text?.trim() && (
                          <div className="rounded-md border border-zinc-200/80 bg-zinc-50/70 px-2.5 py-1.5 text-[11px] text-zinc-600 dark:border-zinc-800 dark:bg-zinc-900/60 dark:text-zinc-300">
                            <span className="mr-1 font-medium text-zinc-500">
                              {m.tasks.modal.entryFirstSentenceLabel}
                            </span>
                            {entry.first_sentence}
                          </div>
                        )}
                      <pre className="max-h-48 overflow-auto whitespace-pre-wrap break-words rounded-lg border border-zinc-200 bg-zinc-50 p-3 font-sans text-xs leading-relaxed text-zinc-700 dark:border-zinc-800 dark:bg-zinc-950 dark:text-zinc-300">
                        {entry.summary_text?.trim() ||
                          entry.first_sentence?.trim() ||
                          m.tasks.modal.entryNoSummary}
                      </pre>
                    </div>
                  ) : (
                    <pre className="max-h-56 overflow-auto whitespace-pre-wrap break-all rounded-lg bg-zinc-900 p-3 font-mono text-[11px] text-zinc-200">
                      {entry.content_html || m.tasks.modal.entryNoHtml}
                    </pre>
                  )}
                </div>
              )}
            </div>
          ) : null}
        </div>

        {/* Resume Checkpoint */}
        <div>
          <div className="mb-1 font-semibold text-zinc-700 dark:text-zinc-300">
            {m.tasks.modal.resumeCheckpoint} (
            <code className="font-mono">checkpoint_json</code>)
          </div>
          <pre className="overflow-x-auto rounded-lg bg-zinc-900 p-3 font-mono text-[11px] text-emerald-300">
            {task.checkpoint
              ? JSON.stringify(task.checkpoint, null, 2)
              : m.tasks.modal.noCheckpoint}
          </pre>
        </div>

        {/* Downstream Diagnostic Log */}
        <div>
          <div className="mb-1 font-semibold text-zinc-700 dark:text-zinc-300">
            {m.tasks.modal.diagnosticLog}
          </div>
          <pre
            className={cn(
              "max-h-56 overflow-auto whitespace-pre-wrap rounded-lg bg-zinc-900 p-3 font-mono text-[11px]",
              task.diagnostic_log
                ? diagnosticModalTextClass(
                    task.status,
                    hasDeliveredWarning(task),
                  )
                : "text-zinc-400",
            )}
          >
            {task.diagnostic_log || m.tasks.modal.noDiagnosticLog}
          </pre>
        </div>
      </div>
    </Modal>
  );
}

// ---------------------------------------------------------------------------
// Main Outbox & Dead-Letter View
// ---------------------------------------------------------------------------

export function TasksView({ initialStatusFilter = "all" }: TasksViewProps) {
  const { m } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();
  const isDesktop = useMediaQuery("(min-width: 1024px)");

  const [statusFilter, setStatusFilter] = useState<TaskStatus | "all">(
    initialStatusFilter,
  );
  const [limit, setLimit] = useState<number>(100);
  const [selectedIds, setSelectedIds] = useState<number[]>([]);
  const [inspectingTask, setInspectingTask] =
    useState<DeliveryTaskDto | null>(null);
  const [confirmRetryAllOpen, setConfirmRetryAllOpen] = useState(false);
  const [confirmIgnoreAllOpen, setConfirmIgnoreAllOpen] = useState(false);
  const [confirmDeleteAllOpen, setConfirmDeleteAllOpen] = useState(false);
  const [deleteAllIncludeIgnored, setDeleteAllIncludeIgnored] = useState(false);
  const [pendingDeleteIds, setPendingDeleteIds] = useState<number[] | null>(
    null,
  );

  const tasksQuery = useQuery({
    queryKey: ["tasks", statusFilter, limit],
    queryFn: () =>
      api.tasks.list({
        status: statusFilter === "all" ? undefined : statusFilter,
        limit,
      }),
    refetchInterval: 10_000,
  });

  const overviewQuery = useQuery({
    queryKey: ["overview"],
    queryFn: () => api.overview.get(),
    refetchInterval: 20_000,
  });

  const queueQuery = useQuery({
    queryKey: ["task-queue"],
    queryFn: () => api.tasks.queue(),
    refetchInterval: 10_000,
  });
  const queuePaused = queueQuery.data?.paused === true;

  const retryMutation = useMutation({
    mutationFn: (payload: RetryTasksRequest) => api.tasks.retry(payload),
    onSuccess: (res) => {
      toast.success(
        m.tasks.toastRequeuedTitle,
        m.tasks.toastRequeuedDesc(res.requeued_count),
      );
      setSelectedIds([]);
      setConfirmRetryAllOpen(false);
      void queryClient.invalidateQueries({ queryKey: ["tasks"] });
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
    },
    onError: (err) => {
      toast.error(m.tasks.toastRetryFailed, errorMessage(err));
    },
  });

  const ignoreMutation = useMutation({
    mutationFn: (payload: IgnoreTasksRequest) => api.tasks.ignore(payload),
    onSuccess: (res) => {
      toast.success(
        m.tasks.toastIgnoredTitle,
        m.tasks.toastIgnoredDesc(res.ignored_count),
      );
      setSelectedIds([]);
      setConfirmIgnoreAllOpen(false);
      void queryClient.invalidateQueries({ queryKey: ["tasks"] });
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
    },
    onError: (err) => {
      toast.error(m.tasks.toastIgnoreFailed, errorMessage(err));
    },
  });

  const deleteMutation = useMutation({
    mutationFn: (payload: DeleteTasksRequest) => api.tasks.remove(payload),
    onSuccess: (res, variables) => {
      toast.success(
        m.tasks.toastDeletedTitle,
        m.tasks.toastDeletedDesc(res.deleted_count),
      );
      setSelectedIds([]);
      setPendingDeleteIds(null);
      setConfirmDeleteAllOpen(false);
      setDeleteAllIncludeIgnored(false);
      if (
        inspectingTask &&
        (variables.all_dead_letter ||
          variables.task_ids?.includes(inspectingTask.id))
      ) {
        setInspectingTask(null);
      }
      void queryClient.invalidateQueries({ queryKey: ["tasks"] });
      void queryClient.invalidateQueries({ queryKey: ["overview"] });
    },
    onError: (err) => {
      toast.error(m.tasks.toastDeleteFailed, errorMessage(err));
    },
  });

  const anyActionPending =
    retryMutation.isPending ||
    ignoreMutation.isPending ||
    deleteMutation.isPending;

  const tasks = tasksQuery.data ?? EMPTY_TASKS;
  const deadLetterCount =
    overviewQuery.data?.tasks.dead_letter ??
    tasks.filter((t) => t.status === "dead_letter").length;
  const ignoredCount =
    overviewQuery.data?.tasks.ignored ??
    tasks.filter((t) => t.status === "ignored").length;

  const selectedIdSet = useMemo(() => new Set(selectedIds), [selectedIds]);
  const selectableTasks = useMemo(
    () => tasks.filter(canDeleteTask),
    [tasks],
  );
  const selectedTasks = useMemo(
    () => selectableTasks.filter((t) => selectedIdSet.has(t.id)),
    [selectableTasks, selectedIdSet],
  );
  const visibleSelectedIds = useMemo(
    () => selectedTasks.map((t) => t.id),
    [selectedTasks],
  );
  const selectedRetryableIds = useMemo(
    () => selectedTasks.filter(canRetryTask).map((t) => t.id),
    [selectedTasks],
  );
  const selectedIgnorableIds = useMemo(
    () => selectedTasks.filter(canIgnoreTask).map((t) => t.id),
    [selectedTasks],
  );
  const allSelectableSelected =
    selectableTasks.length > 0 &&
    visibleSelectedIds.length === selectableTasks.length;

  const toggleSelect = (id: number) => {
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    );
  };

  const toggleSelectAll = () => {
    if (allSelectableSelected) {
      setSelectedIds([]);
    } else {
      setSelectedIds(selectableTasks.map((t) => t.id));
    }
  };

  return (
    <div className="space-y-5">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-lg font-bold tracking-tight">{m.tasks.title}</h1>
          <p className="text-xs text-zinc-500 dark:text-zinc-400">
            {m.tasks.subtitle}
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="secondary"
            size="sm"
            onClick={() => setConfirmRetryAllOpen(true)}
            disabled={deadLetterCount === 0 || anyActionPending}
          >
            <RotateCcw className="h-3.5 w-3.5" />
            {m.tasks.retryAllDeadLetter}
          </Button>
          <Button
            variant="outline"
            size="sm"
            onClick={() => setConfirmIgnoreAllOpen(true)}
            disabled={deadLetterCount === 0 || anyActionPending}
          >
            <EyeOff className="h-3.5 w-3.5" />
            {m.tasks.ignoreAllDeadLetter}
          </Button>
          <Button
            variant="outline"
            size="sm"
            onClick={() => {
              setDeleteAllIncludeIgnored(false);
              setConfirmDeleteAllOpen(true);
            }}
            disabled={deadLetterCount === 0 || anyActionPending}
            className="text-rose-600 hover:border-rose-300 hover:bg-rose-50 dark:text-rose-400 dark:hover:border-rose-900 dark:hover:bg-rose-950/40"
          >
            <Trash2 className="h-3.5 w-3.5" />
            {m.tasks.deleteAllDeadLetter}
          </Button>
          <Button
            variant="outline"
            size="sm"
            onClick={() => void tasksQuery.refetch()}
            loading={tasksQuery.isFetching}
          >
            <RefreshCw className="h-3.5 w-3.5" />
            {m.common.refresh}
          </Button>
        </div>
      </div>

      {/* Global Queue Control */}
      <QueueControlBar queue={queueQuery.data} />

      {/* Filter Bar */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-1 rounded-lg border border-zinc-200 bg-white p-1 dark:border-zinc-800 dark:bg-zinc-900">
          {(
            [
              { id: "all", label: m.common.all },
              { id: "queued", label: m.status.task.queued },
              { id: "delivering", label: m.status.task.delivering },
              { id: "retrying", label: m.status.task.retrying },
              { id: "deferred", label: m.status.task.deferred },
              { id: "dead_letter", label: m.status.task.dead_letter },
              { id: "ignored", label: m.status.task.ignored },
              { id: "delivered", label: m.status.task.delivered },
            ] as const
          ).map((tab) => (
            <button
              key={tab.id}
              type="button"
              onClick={() => {
                setStatusFilter(tab.id);
                setSelectedIds([]);
              }}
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

        <div className="flex items-center gap-2">
          <span className="text-xs text-zinc-500">{m.common.rows}</span>
          <Select
            value={limit}
            onChange={(e) => setLimit(Number(e.target.value))}
            className="h-8 w-24 font-mono text-xs"
          >
            <option value={50}>50</option>
            <option value={100}>100</option>
            <option value={250}>250</option>
          </Select>
        </div>
      </div>

      {/* Bulk Selection Toolbar */}
      {visibleSelectedIds.length > 0 && (
        <Card className="border-zinc-300 bg-zinc-50/90 px-3.5 py-2.5 dark:border-zinc-700 dark:bg-zinc-900/90">
          <div className="flex flex-wrap items-center justify-between gap-2.5">
            <span className="text-xs font-semibold text-zinc-800 dark:text-zinc-200">
              {m.tasks.selectedSummary(visibleSelectedIds.length)}
            </span>
            <div className="flex flex-wrap items-center gap-2">
              {selectedRetryableIds.length > 0 && (
                <Button
                  size="sm"
                  onClick={() =>
                    retryMutation.mutate({ task_ids: selectedRetryableIds })
                  }
                  loading={retryMutation.isPending}
                  disabled={anyActionPending}
                >
                  <RotateCcw className="h-3.5 w-3.5" />
                  {m.tasks.retrySelected(selectedRetryableIds.length)}
                </Button>
              )}
              {selectedIgnorableIds.length > 0 && (
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() =>
                    ignoreMutation.mutate({ task_ids: selectedIgnorableIds })
                  }
                  loading={ignoreMutation.isPending}
                  disabled={anyActionPending}
                >
                  <EyeOff className="h-3.5 w-3.5" />
                  {m.tasks.ignoreSelected(selectedIgnorableIds.length)}
                </Button>
              )}
              <Button
                variant="destructive"
                size="sm"
                onClick={() => setPendingDeleteIds(visibleSelectedIds)}
                disabled={anyActionPending}
              >
                <Trash2 className="h-3.5 w-3.5" />
                {m.tasks.deleteSelected(visibleSelectedIds.length)}
              </Button>
              <Button
                variant="ghost"
                size="sm"
                onClick={() => setSelectedIds([])}
              >
                {m.common.clear}
              </Button>
            </div>
          </div>
        </Card>
      )}

      {/* Tasks Table */}
      {tasksQuery.isLoading ? (
        <Card className="p-8 text-center text-xs text-zinc-500">
          {m.tasks.loading}
        </Card>
      ) : tasksQuery.isError ? (
        <Card className="border-rose-200 bg-rose-50/50 p-4 dark:border-rose-900/60 dark:bg-rose-950/20">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="flex items-center gap-2.5 text-xs text-rose-700 dark:text-rose-300">
              <AlertTriangle className="h-4 w-4 shrink-0" />
              <span>
                {m.tasks.loadError} {errorMessage(tasksQuery.error)}
              </span>
            </div>
            <Button
              variant="outline"
              size="sm"
              onClick={() => void tasksQuery.refetch()}
              loading={tasksQuery.isFetching}
            >
              <RefreshCw className="h-3.5 w-3.5" />
              {m.common.retry}
            </Button>
          </div>
        </Card>
      ) : tasks.length === 0 ? (
        <EmptyState
          icon={Inbox}
          title={m.tasks.emptyTitle}
          description={m.tasks.emptyDesc}
        />
      ) : isDesktop ? (
          /* Desktop fixed-layout table (>= lg, zero horizontal scroll) */
          <Card className="overflow-hidden" data-testid="tasks-desktop-table">
            <table className="w-full table-fixed text-left text-xs">
              <colgroup>
                <col className="w-9" />
                <col className="w-[24%]" />
                <col className="w-[18%]" />
                <col className="w-[18%]" />
                <col />
                <col className="w-[152px]" />
              </colgroup>
              <thead className="border-b border-zinc-200 bg-zinc-50/80 text-[11px] text-zinc-500 uppercase dark:border-zinc-800 dark:bg-zinc-950/60">
                <tr>
                  <th className="px-2.5 py-2.5">
                    {selectableTasks.length > 0 ? (
                      <input
                        type="checkbox"
                        checked={allSelectableSelected}
                        onChange={toggleSelectAll}
                        aria-label={m.tasks.selectAllAria}
                        className="accent-zinc-900 dark:accent-emerald-500"
                      />
                    ) : (
                      <span className="sr-only">{m.tasks.colSelect}</span>
                    )}
                  </th>
                  <th className="px-3 py-2.5 font-medium">
                    {m.tasks.colEntry}
                  </th>
                  <th className="px-3 py-2.5 font-medium">
                    {m.tasks.colRouteChannel}
                  </th>
                  <th className="px-3 py-2.5 font-medium">
                    {m.tasks.colStatusTiming}
                  </th>
                  <th className="px-3 py-2.5 font-medium">
                    {m.tasks.colDiagnostics}
                  </th>
                  <th className="px-2.5 py-2.5 text-right font-medium">
                    {m.tasks.colActions}
                  </th>
                </tr>
              </thead>
              <tbody className="divide-y divide-zinc-100 dark:divide-zinc-800/80">
                {tasks.map((task) => {
                  const badge = statusBadge(task, m);
                  const isPartialWarning = Boolean(badge.warning);
                  const cpSummary = summarizeCheckpoint(task.checkpoint, m);
                  const canRetry = canRetryTask(task);
                  const canIgnore = canIgnoreTask(task);
                  const canDelete = canDeleteTask(task);

                  return (
                    <tr
                      key={task.id}
                      className="align-top hover:bg-zinc-50/70 dark:hover:bg-zinc-950/40"
                    >
                      <td className="px-2.5 py-3">
                        {canDelete && (
                          <input
                            type="checkbox"
                            checked={selectedIdSet.has(task.id)}
                            onChange={() => toggleSelect(task.id)}
                            aria-label={m.tasks.selectTaskAria(task.id)}
                            className="mt-0.5 accent-zinc-900 dark:accent-emerald-500"
                          />
                        )}
                      </td>

                      <td className="min-w-0 px-3 py-3">
                        <div className="flex min-w-0 items-center gap-1.5">
                          <span className="shrink-0 font-mono text-[10px] text-zinc-400">
                            #{task.id}
                          </span>
                          {task.entry_title ? (
                            <span
                              className="min-w-0 flex-1 truncate font-medium text-zinc-900 dark:text-zinc-100"
                              title={task.entry_title}
                            >
                              {task.entry_title}
                            </span>
                          ) : isTaskPayloadPurged(task) ? (
                            <span className="min-w-0 flex-1 truncate italic text-zinc-400">
                              {m.tasks.payloadPurged(task.entry_id)}
                            </span>
                          ) : task.entry_summary ? (
                            <span
                              className="min-w-0 flex-1 truncate font-medium text-zinc-800 dark:text-zinc-200"
                              title={task.entry_summary}
                            >
                              {task.entry_summary}
                            </span>
                          ) : (
                            <span className="min-w-0 flex-1 truncate italic text-zinc-500 dark:text-zinc-400">
                              {m.tasks.untitledEntry(task.entry_id)}
                            </span>
                          )}
                          {task.entry_url && isValidHttpUrl(task.entry_url) && (
                            <a
                              href={task.entry_url}
                              target="_blank"
                              rel="noopener noreferrer"
                              className="shrink-0 text-zinc-400 hover:text-zinc-700 dark:hover:text-zinc-200"
                            >
                              <ExternalLink className="h-3 w-3" />
                            </a>
                          )}
                        </div>
                        {task.feed_title && (
                          <div
                            className="mt-0.5 truncate text-[11px] text-zinc-500"
                            title={task.feed_title}
                          >
                            {task.feed_title}
                          </div>
                        )}
                      </td>

                      <td className="min-w-0 px-3 py-3">
                        <div
                          className="truncate font-medium text-zinc-800 dark:text-zinc-200"
                          title={task.route_name}
                        >
                          {task.route_name}
                        </div>
                        <div
                          className="mt-0.5 truncate text-[11px] text-zinc-500"
                          title={`${task.channel_name}${task.destination_name ? ` / ${task.destination_name}` : ""} (${task.channel_kind.toUpperCase()})`}
                        >
                          <span>→ {task.channel_name}</span>
                          {task.destination_name && (
                            <>
                              <span className="mx-1 text-zinc-400">/</span>
                              <span className="font-medium text-zinc-700 dark:text-zinc-300">
                                {task.destination_name}
                              </span>
                            </>
                          )}
                          <span className="ml-1 font-mono text-[10px] uppercase text-zinc-400">
                            ({task.channel_kind})
                          </span>
                        </div>
                      </td>

                      <td className="min-w-0 px-3 py-3">
                        <div className="flex flex-wrap items-center gap-1">
                          <Badge variant={badge.variant}>
                            {isPartialWarning && (
                              <AlertTriangle className="h-3 w-3 shrink-0" />
                            )}
                            {badge.label}
                          </Badge>
                          {cpSummary && (
                            <Badge variant="mono">{cpSummary}</Badge>
                          )}
                          {queuePaused &&
                            (task.status === "queued" ||
                              task.status === "retrying" ||
                              task.status === "deferred") && (
                              <Badge variant="warning">
                                <Pause className="h-3 w-3" />
                                {m.tasks.queue.heldBadge}
                              </Badge>
                            )}
                        </div>
                        {(task.status === "queued" ||
                          task.status === "deferred") &&
                          isFuture(task.next_attempt_at) && (
                            <div
                              className="mt-1 inline-flex max-w-full items-center gap-1 truncate text-[10px] text-amber-700 dark:text-amber-400"
                              title={formatDateTime(task.next_attempt_at)}
                            >
                              <Clock className="h-3 w-3 shrink-0" />
                              <span className="truncate">
                                {m.tasks.scheduledPrefix(
                                  formatRelativeTime(task.next_attempt_at),
                                )}
                              </span>
                            </div>
                          )}
                        {task.lease_until && task.status === "delivering" && (
                          <div
                            className="mt-1 truncate font-mono text-[10px] text-sky-600 dark:text-sky-400"
                            title={formatDateTime(task.lease_until)}
                          >
                            {m.tasks.leasePrefix(
                              formatRelativeTime(task.lease_until),
                            )}
                          </div>
                        )}
                        <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[10px] text-zinc-500">
                          <span
                            className="truncate"
                            title={formatDateTime(task.created_at)}
                          >
                            {m.tasks.createdPrefix(
                              formatRelativeTime(task.created_at),
                            )}
                          </span>
                          {task.completed_at ? (
                            <span
                              className="truncate"
                              title={formatDateTime(task.completed_at)}
                            >
                              {m.tasks.donePrefix(
                                formatRelativeTime(task.completed_at),
                              )}
                            </span>
                          ) : task.next_attempt_at &&
                            !(
                              (task.status === "queued" ||
                                task.status === "deferred") &&
                              isFuture(task.next_attempt_at)
                            ) ? (
                            <span
                              className="truncate"
                              title={formatDateTime(task.next_attempt_at)}
                            >
                              {m.tasks.nextPrefix(
                                formatRelativeTime(task.next_attempt_at),
                              )}
                            </span>
                          ) : null}
                        </div>
                      </td>

                      <td className="min-w-0 px-3 py-3">
                        <div className="flex flex-wrap items-center gap-1.5 font-mono">
                          <Badge
                            variant={attemptCountVariant(
                              task.attempt_count,
                              task.status,
                            )}
                            className="font-mono text-[11px]"
                          >
                            {task.attempt_count}x
                          </Badge>
                          {task.last_status_code !== null && (
                            <Badge
                              variant={statusCodeVariant(
                                task.last_status_code,
                                task.status,
                              )}
                              className="font-mono text-[11px]"
                            >
                              {task.last_status_code}
                            </Badge>
                          )}
                        </div>
                        {task.diagnostic_log && (
                          <p
                            className={cn(
                              "mt-1 line-clamp-2 break-words font-sans text-[11px] leading-snug",
                              diagnosticRowTextClass(
                                task.status,
                                isPartialWarning,
                              ),
                            )}
                            title={task.diagnostic_log}
                          >
                            {task.diagnostic_log}
                          </p>
                        )}
                      </td>

                      <td className="px-2 py-3 text-right">
                        <div className="inline-flex items-center justify-end gap-0.5">
                          {canRetry && (
                            <Button
                              variant="ghost"
                              size="icon"
                              onClick={() =>
                                retryMutation.mutate({ task_ids: [task.id] })
                              }
                              disabled={anyActionPending}
                              title={m.common.retry}
                              aria-label={m.common.retry}
                            >
                              <RotateCcw className="h-3.5 w-3.5" />
                            </Button>
                          )}
                          {canIgnore && (
                            <Button
                              variant="ghost"
                              size="icon"
                              onClick={() =>
                                ignoreMutation.mutate({ task_ids: [task.id] })
                              }
                              disabled={anyActionPending}
                              title={m.tasks.ignoreAction}
                              aria-label={m.tasks.ignoreAction}
                            >
                              <EyeOff className="h-3.5 w-3.5" />
                            </Button>
                          )}
                          {canDelete && (
                            <Button
                              variant="ghost"
                              size="icon"
                              onClick={() => setPendingDeleteIds([task.id])}
                              disabled={anyActionPending}
                              title={m.tasks.deleteAction}
                              aria-label={m.tasks.deleteAction}
                              className="text-rose-600 hover:bg-rose-50 hover:text-rose-700 dark:text-rose-400 dark:hover:bg-rose-950/40"
                            >
                              <Trash2 className="h-3.5 w-3.5" />
                            </Button>
                          )}
                          <Button
                            variant="ghost"
                            size="icon"
                            onClick={() => setInspectingTask(task)}
                            title={m.tasks.inspectTitle}
                            aria-label={m.tasks.inspectTitle}
                          >
                            <FileSearch className="h-4 w-4" />
                          </Button>
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </Card>
      ) : (
          /* Compact vertical cards for smaller viewports (< lg) */
          <div className="space-y-2.5" data-testid="tasks-mobile-cards">
            {tasks.map((task) => {
              const badge = statusBadge(task, m);
              const isPartialWarning = Boolean(badge.warning);
              const cpSummary = summarizeCheckpoint(task.checkpoint, m);
              const canRetry = canRetryTask(task);
              const canIgnore = canIgnoreTask(task);
              const canDelete = canDeleteTask(task);

              return (
                <Card key={task.id} className="p-3.5 text-xs">
                  <div className="flex items-start gap-2.5">
                    {canDelete && (
                      <input
                        type="checkbox"
                        checked={selectedIdSet.has(task.id)}
                        onChange={() => toggleSelect(task.id)}
                        aria-label={m.tasks.selectTaskAria(task.id)}
                        className="mt-1 shrink-0 accent-zinc-900 dark:accent-emerald-500"
                      />
                    )}
                    <div className="min-w-0 flex-1 space-y-2">
                      <div className="flex items-start justify-between gap-2">
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-1.5">
                            <span className="shrink-0 font-mono text-[10px] text-zinc-400">
                              #{task.id}
                            </span>
                            {task.entry_title ? (
                              <span
                                className="min-w-0 flex-1 truncate font-medium text-zinc-900 dark:text-zinc-100"
                                title={task.entry_title}
                              >
                                {task.entry_title}
                              </span>
                            ) : isTaskPayloadPurged(task) ? (
                              <span className="min-w-0 flex-1 truncate italic text-zinc-400">
                                {m.tasks.payloadPurged(task.entry_id)}
                              </span>
                            ) : task.entry_summary ? (
                              <span
                                className="min-w-0 flex-1 truncate font-medium text-zinc-800 dark:text-zinc-200"
                                title={task.entry_summary}
                              >
                                {task.entry_summary}
                              </span>
                            ) : (
                              <span className="min-w-0 flex-1 truncate italic text-zinc-500 dark:text-zinc-400">
                                {m.tasks.untitledEntry(task.entry_id)}
                              </span>
                            )}
                            {task.entry_url &&
                              isValidHttpUrl(task.entry_url) && (
                                <a
                                  href={task.entry_url}
                                  target="_blank"
                                  rel="noopener noreferrer"
                                  className="shrink-0 text-zinc-400 hover:text-zinc-700 dark:hover:text-zinc-200"
                                >
                                  <ExternalLink className="h-3 w-3" />
                                </a>
                              )}
                          </div>
                          {task.feed_title && (
                            <div className="mt-0.5 truncate text-[11px] text-zinc-500">
                              {task.feed_title}
                            </div>
                          )}
                        </div>

                        <div className="flex shrink-0 items-center gap-0.5">
                          {canRetry && (
                            <Button
                              variant="ghost"
                              size="icon"
                              onClick={() =>
                                retryMutation.mutate({ task_ids: [task.id] })
                              }
                              disabled={anyActionPending}
                              title={m.common.retry}
                              aria-label={m.common.retry}
                            >
                              <RotateCcw className="h-3.5 w-3.5" />
                            </Button>
                          )}
                          {canIgnore && (
                            <Button
                              variant="ghost"
                              size="icon"
                              onClick={() =>
                                ignoreMutation.mutate({ task_ids: [task.id] })
                              }
                              disabled={anyActionPending}
                              title={m.tasks.ignoreAction}
                              aria-label={m.tasks.ignoreAction}
                            >
                              <EyeOff className="h-3.5 w-3.5" />
                            </Button>
                          )}
                          {canDelete && (
                            <Button
                              variant="ghost"
                              size="icon"
                              onClick={() => setPendingDeleteIds([task.id])}
                              disabled={anyActionPending}
                              title={m.tasks.deleteAction}
                              aria-label={m.tasks.deleteAction}
                              className="text-rose-600 hover:bg-rose-50 hover:text-rose-700 dark:text-rose-400 dark:hover:bg-rose-950/40"
                            >
                              <Trash2 className="h-3.5 w-3.5" />
                            </Button>
                          )}
                          <Button
                            variant="ghost"
                            size="icon"
                            onClick={() => setInspectingTask(task)}
                            title={m.tasks.inspectTitle}
                            aria-label={m.tasks.inspectTitle}
                          >
                            <FileSearch className="h-4 w-4" />
                          </Button>
                        </div>
                      </div>

                      <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-zinc-500">
                        <span className="font-medium text-zinc-800 dark:text-zinc-200">
                          {task.route_name}
                        </span>
                        <span>→ {task.channel_name}</span>
                        {task.destination_name && (
                          <>
                            <span className="text-zinc-400">/</span>
                            <span className="font-medium text-zinc-700 dark:text-zinc-300">
                              {task.destination_name}
                            </span>
                          </>
                        )}
                        <span className="font-mono text-[10px] uppercase text-zinc-400">
                          ({task.channel_kind})
                        </span>
                      </div>

                      <div className="flex flex-wrap items-center gap-1.5">
                        <Badge variant={badge.variant}>
                          {isPartialWarning && (
                            <AlertTriangle className="h-3 w-3 shrink-0" />
                          )}
                          {badge.label}
                        </Badge>
                        {cpSummary && (
                          <Badge variant="mono">{cpSummary}</Badge>
                        )}
                        <Badge
                          variant={attemptCountVariant(
                            task.attempt_count,
                            task.status,
                          )}
                          className="font-mono text-[11px]"
                        >
                          {task.attempt_count}x
                        </Badge>
                        {task.last_status_code !== null && (
                          <Badge
                            variant={statusCodeVariant(
                              task.last_status_code,
                              task.status,
                            )}
                            className="font-mono text-[11px]"
                          >
                            {task.last_status_code}
                          </Badge>
                        )}
                        {queuePaused &&
                          (task.status === "queued" ||
                            task.status === "retrying" ||
                            task.status === "deferred") && (
                            <Badge variant="warning">
                              <Pause className="h-3 w-3" />
                              {m.tasks.queue.heldBadge}
                            </Badge>
                          )}
                      </div>

                      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-zinc-500">
                        {(task.status === "queued" ||
                          task.status === "deferred") &&
                          isFuture(task.next_attempt_at) && (
                            <span
                              className="inline-flex items-center gap-1 text-amber-700 dark:text-amber-400"
                              title={formatDateTime(task.next_attempt_at)}
                            >
                              <Clock className="h-3 w-3" />
                              {m.tasks.scheduledPrefix(
                                formatRelativeTime(task.next_attempt_at),
                              )}
                            </span>
                          )}
                        {task.lease_until && task.status === "delivering" && (
                          <span
                            className="font-mono text-sky-600 dark:text-sky-400"
                            title={formatDateTime(task.lease_until)}
                          >
                            {m.tasks.leasePrefix(
                              formatRelativeTime(task.lease_until),
                            )}
                          </span>
                        )}
                        <span title={formatDateTime(task.created_at)}>
                          {m.tasks.createdPrefix(
                            formatRelativeTime(task.created_at),
                          )}
                        </span>
                        {task.completed_at && (
                          <span title={formatDateTime(task.completed_at)}>
                            {m.tasks.donePrefix(
                              formatRelativeTime(task.completed_at),
                            )}
                          </span>
                        )}
                        {!task.completed_at &&
                          task.next_attempt_at &&
                          !(
                            (task.status === "queued" ||
                              task.status === "deferred") &&
                            isFuture(task.next_attempt_at)
                          ) && (
                            <span title={formatDateTime(task.next_attempt_at)}>
                              {m.tasks.nextPrefix(
                                formatRelativeTime(task.next_attempt_at),
                              )}
                            </span>
                          )}
                      </div>

                      {task.diagnostic_log && (
                        <p
                          className={cn(
                            "line-clamp-2 break-words text-[11px] leading-snug",
                            diagnosticRowTextClass(
                              task.status,
                              isPartialWarning,
                            ),
                          )}
                          title={task.diagnostic_log}
                        >
                          {task.diagnostic_log}
                        </p>
                      )}
                    </div>
                  </div>
                </Card>
              );
            })}
          </div>
      )}

      {/* Task Diagnostic, RSS Entry & Checkpoint Inspector Modal */}
      {inspectingTask && (
        <TaskInspectorModal
          key={inspectingTask.id}
          task={inspectingTask}
          onClose={() => {
            if (pendingDeleteIds === null) {
              setInspectingTask(null);
            }
          }}
          onRetry={(id) => retryMutation.mutate({ task_ids: [id] })}
          onIgnore={(id) => ignoreMutation.mutate({ task_ids: [id] })}
          onRequestDelete={(id) => setPendingDeleteIds([id])}
          actionPending={anyActionPending}
        />
      )}

      {/* Confirm Retry All Dead-Letter */}
      <ConfirmDialog
        open={confirmRetryAllOpen}
        onClose={() => setConfirmRetryAllOpen(false)}
        onConfirm={() => retryMutation.mutate({ all_dead_letter: true })}
        title={m.tasks.confirmAllTitle}
        description={m.tasks.confirmAllDesc}
        confirmLabel={m.tasks.confirmAllBtn}
        destructive={false}
        loading={retryMutation.isPending}
      />

      {/* Confirm Ignore All Dead-Letter */}
      <ConfirmDialog
        open={confirmIgnoreAllOpen}
        onClose={() => setConfirmIgnoreAllOpen(false)}
        onConfirm={() => ignoreMutation.mutate({ all_dead_letter: true })}
        title={m.tasks.confirmIgnoreAllTitle}
        description={m.tasks.confirmIgnoreAllDesc}
        confirmLabel={m.tasks.confirmIgnoreAllBtn}
        destructive={false}
        loading={ignoreMutation.isPending}
      />

      {/* Confirm Delete Single or Selected Tasks */}
      <ConfirmDialog
        open={pendingDeleteIds !== null}
        onClose={() => setPendingDeleteIds(null)}
        onConfirm={() => {
          if (pendingDeleteIds && pendingDeleteIds.length > 0) {
            deleteMutation.mutate({ task_ids: pendingDeleteIds });
          }
        }}
        title={
          pendingDeleteIds && pendingDeleteIds.length === 1
            ? m.tasks.confirmDeleteSingleTitle
            : m.tasks.confirmDeleteSelectedTitle
        }
        description={
          pendingDeleteIds && pendingDeleteIds.length === 1
            ? m.tasks.confirmDeleteSingleDesc(pendingDeleteIds[0])
            : m.tasks.confirmDeleteSelectedDesc(pendingDeleteIds?.length ?? 0)
        }
        confirmLabel={m.tasks.confirmDeleteBtn}
        destructive
        loading={deleteMutation.isPending}
      />

      {/* Confirm Delete All Dead-Letter (with optional include_ignored toggle) */}
      <Modal
        open={confirmDeleteAllOpen}
        onClose={() => setConfirmDeleteAllOpen(false)}
        title={m.tasks.confirmDeleteAllTitle}
        size="sm"
        footer={
          <>
            <Button
              variant="outline"
              onClick={() => setConfirmDeleteAllOpen(false)}
              disabled={deleteMutation.isPending}
            >
              {m.common.cancel}
            </Button>
            <Button
              variant="destructive"
              onClick={() =>
                deleteMutation.mutate({
                  all_dead_letter: true,
                  include_ignored: deleteAllIncludeIgnored,
                })
              }
              loading={deleteMutation.isPending}
            >
              {m.tasks.confirmDeleteBtn}
            </Button>
          </>
        }
      >
        <div className="space-y-4">
          <p className="text-sm leading-relaxed text-zinc-600 dark:text-zinc-300">
            {m.tasks.confirmDeleteAllDesc}
          </p>
          {ignoredCount > 0 && (
            <div className="rounded-lg border border-zinc-200/80 bg-zinc-50/60 p-3 dark:border-zinc-800 dark:bg-zinc-950/60">
              <Switch
                id="delete-all-include-ignored"
                checked={deleteAllIncludeIgnored}
                onCheckedChange={setDeleteAllIncludeIgnored}
                label={m.tasks.confirmDeleteAllIncludeIgnoredLabel}
                description={m.tasks.confirmDeleteAllIncludeIgnoredDesc}
              />
            </div>
          )}
        </div>
      </Modal>
    </div>
  );
}
