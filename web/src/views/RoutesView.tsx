import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  AlertTriangle,
  ArrowDown,
  ArrowRight,
  ArrowUp,
  CalendarDays,
  ChevronDown,
  ChevronRight,
  Clock,
  FileText,
  Filter,
  GitFork,
  Globe,
  Image,
  Languages,
  MessageSquareText,
  Pencil,
  Plus,
  Puzzle,
  RotateCcw,
  Trash2,
} from "lucide-react";
import { type FormEvent, useMemo, useState } from "react";
import { api } from "@/api/client";
import type {
  ActiveWindow,
  ChannelDestinationDto,
  ChannelDto,
  ChannelKind,
  CreateRouteRequest,
  FeedDto,
  PluginDto,
  PluginRouteOptionPropertySchema,
  PluginRouteOptionSchema,
  RouteDto,
  RouteOptions,
  SystemLocale,
  TelegramDeliveryMode,
  UpdateRouteRequest,
} from "@/api/types";
import { PluginIcon } from "@/components/plugins/PluginIcon";
import type { NavSection } from "@/components/layout/AppShell";
import {
  buildValidatedSchemaConfig,
  initSchemaFieldValues,
  type SchemaFieldValues,
  SchemaFormFields,
} from "@/components/plugins/SchemaFormFields";
import {
  Badge,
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
} from "@/components/ui/primitives";
import { useToast } from "@/components/ui/toast";
import { type Locale, useI18n } from "@/i18n";
import type { Messages } from "@/i18n/en";
import {
  browserTimeZone,
  currentTimeIn,
  listTimeZones,
  utcOffsetLabel,
} from "@/lib/timezone";
import { errorMessage, validateRegex } from "@/lib/utils";

function telegramModeLabel(
  mode: TelegramDeliveryMode | undefined,
  m: Messages,
): string {
  switch (mode) {
    case "compact_card":
      return m.routes.modes.compact_card.label;
    case "media_mode":
      return m.routes.modes.media_mode.label;
    default:
      return m.routes.modes.rich_message.label;
  }
}

const WEEKDAYS = [1, 2, 3, 4, 5, 6, 7] as const;
const TIME_RE = /^([01]\d|2[0-3]):[0-5]\d$/;

function localeName(locale: SystemLocale): string {
  return locale === "zh-CN" ? "简体中文" : "English";
}

function formatWindow(w: ActiveWindow, allDay: string): string {
  return w.start === w.end ? allDay : `${w.start}–${w.end}`;
}

function isPlainObject(val: unknown): val is Record<string, unknown> {
  return typeof val === "object" && val !== null && !Array.isArray(val);
}

function extractConfiguredRoutePlugins(
  pluginsMap?: Record<string, Record<string, unknown> | null>,
): Array<[string, Record<string, unknown>]> {
  if (!pluginsMap) return [];
  const entries: Array<[string, Record<string, unknown>]> = [];
  for (const [pluginId, raw] of Object.entries(pluginsMap)) {
    if (!isPlainObject(raw)) continue;
    if (raw.enabled === false) continue;
    if (pluginId === "link-rewrite") {
      const hasActiveVal = Object.values(raw).some(
        (v) => v !== null && v !== undefined && v !== "",
      );
      if (!hasActiveVal) continue;
    }
    entries.push([pluginId, raw]);
  }
  return entries;
}

function isSpecialRouteOptionKey(
  key: string,
  prop?: PluginRouteOptionPropertySchema,
): boolean {
  return (
    key === "provider_id" ||
    key === "enabled" ||
    (key === "strict_mode" && prop?.type === "boolean") ||
    prop?.source === "plugin_instances"
  );
}

function buildRemainingRouteOptionSchema(
  rawSchema: PluginRouteOptionSchema | undefined,
): Record<string, unknown> | null {
  if (!rawSchema || !rawSchema.properties) return null;
  const remainingProps: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(rawSchema.properties)) {
    if (isSpecialRouteOptionKey(k, v)) continue;
    remainingProps[k] = v;
  }
  if (Object.keys(remainingProps).length === 0) return null;
  const required = Array.isArray(rawSchema.required)
    ? rawSchema.required.filter((k) => k in remainingProps)
    : [];
  return {
    type: "object",
    properties: remainingProps,
    ...(required.length > 0 ? { required } : {}),
  };
}

function cleanPluginOptionsForSubmit(
  draft: Record<string, Record<string, unknown>>,
): Record<string, Record<string, unknown>> {
  const out: Record<string, Record<string, unknown>> = {};
  for (const [pluginId, obj] of Object.entries(draft)) {
    if (obj.enabled === false) continue;
    const cleaned: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(obj)) {
      if (v === null || v === undefined || v === "") continue;
      cleaned[k] = v;
    }
    if (pluginId === "link-rewrite") {
      if (
        cleaned.provider_id === undefined ||
        cleaned.provider_id === null ||
        cleaned.provider_id === ""
      ) {
        continue;
      }
    }
    out[pluginId] = cleaned;
  }
  return out;
}

export interface RoutesViewProps {
  onNavigateSection?: (section: NavSection) => void;
}

export function RoutesView({ onNavigateSection }: RoutesViewProps = {}) {
  const { m, locale: uiLocale } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const settingsQuery = useQuery({
    queryKey: ["settings"],
    queryFn: () => api.settings.get(),
  });
  const systemTimezone = settingsQuery.data?.timezone ?? "UTC";
  const legacyLocale: Locale | null = settingsQuery.data?.locale ?? null;

  const [kindFilter, setKindFilter] = useState<ChannelKind | "all">("all");
  const [accountFilter, setAccountFilter] = useState<number | "all">("all");
  const [editorOpen, setEditorOpen] = useState(false);
  const [editingRoute, setEditingRoute] = useState<RouteDto | null>(null);
  const [deletingRoute, setDeletingRoute] = useState<RouteDto | null>(null);

  const routesQuery = useQuery({
    queryKey: ["routes"],
    queryFn: () => api.routes.list(),
  });

  const feedsQuery = useQuery({
    queryKey: ["feeds"],
    queryFn: () => api.feeds.list(),
  });

  const channelsQuery = useQuery({
    queryKey: ["channels"],
    queryFn: () => api.channels.list(),
  });

  const pluginsQuery = useQuery({
    queryKey: ["plugins"],
    queryFn: () => api.plugins.list(),
  });

  const channels = channelsQuery.data ?? [];
  const plugins = pluginsQuery.data ?? [];

  const pluginsById = useMemo(() => {
    const map = new Map<string, PluginDto>();
    for (const p of plugins) map.set(p.id, p);
    return map;
  }, [plugins]);

  const feedsById = useMemo(() => {
    const map = new Map<number, FeedDto>();
    for (const f of feedsQuery.data ?? []) map.set(f.id, f);
    return map;
  }, [feedsQuery.data]);

  const channelsById = useMemo(() => {
    const map = new Map<number, ChannelDto>();
    for (const c of channels) map.set(c.id, c);
    return map;
  }, [channels]);

  const destinationsById = useMemo(() => {
    const map = new Map<
      number,
      { channel: ChannelDto; destination: ChannelDestinationDto }
    >();
    for (const c of channels) {
      for (const d of c.destinations) {
        map.set(d.id, { channel: c, destination: d });
      }
    }
    return map;
  }, [channels]);

  const filteredAccounts = useMemo(
    () =>
      kindFilter === "all"
        ? channels
        : channels.filter((c) => c.kind === kindFilter),
    [channels, kindFilter],
  );

  const allRoutes = routesQuery.data ?? [];
  const filteredRoutes = useMemo(() => {
    return allRoutes.filter((route) => {
      const targetChannel =
        destinationsById.get(route.destination_id)?.channel ??
        channelsById.get(route.channel_id);
      if (kindFilter !== "all" && targetChannel?.kind !== kindFilter) {
        return false;
      }
      if (accountFilter !== "all" && route.channel_id !== accountFilter) {
        return false;
      }
      return true;
    });
  }, [allRoutes, destinationsById, channelsById, kindFilter, accountFilter]);

  const hasActiveFilter = kindFilter !== "all" || accountFilter !== "all";

  const allFeedTags = useMemo(() => {
    const tags = new Set<string>();
    for (const f of feedsQuery.data ?? []) {
      for (const t of f.tags) tags.add(t);
    }
    return Array.from(tags).sort();
  }, [feedsQuery.data]);

  const toggleMutation = useMutation({
    mutationFn: ({ id, enabled }: { id: number; enabled: boolean }) =>
      api.routes.update(id, { enabled }),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["routes"] });
    },
    onError: (err) => {
      toast.error(m.routes.toastToggleFailed, errorMessage(err));
    },
  });

  const deleteMutation = useMutation({
    mutationFn: (id: number) => api.routes.remove(id),
    onSuccess: () => {
      toast.success(m.routes.toastDeleted);
      setDeletingRoute(null);
      void queryClient.invalidateQueries({ queryKey: ["routes"] });
    },
    onError: (err) => {
      toast.error(m.routes.toastDeleteFailed, errorMessage(err));
    },
  });

  return (
    <div className="space-y-5">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-lg font-bold tracking-tight">{m.routes.title}</h1>
          <p className="text-xs text-zinc-500 dark:text-zinc-400">
            {m.routes.subtitle}
          </p>
        </div>
        <Button
          size="sm"
          onClick={() => {
            setEditingRoute(null);
            setEditorOpen(true);
          }}
        >
          <Plus className="h-3.5 w-3.5" />
          {m.routes.newRoute}
        </Button>
      </div>

      {/* Cascading Filters: Channel Kind -> Account */}
      <div className="flex flex-wrap items-center gap-2.5">
        <div className="flex items-center gap-2">
          <Label
            htmlFor="routes-filter-kind"
            className="whitespace-nowrap text-zinc-500 dark:text-zinc-400"
          >
            {m.routes.filterKindLabel}
          </Label>
          <Select
            id="routes-filter-kind"
            value={kindFilter}
            onChange={(e) => {
              setKindFilter(e.target.value as ChannelKind | "all");
              setAccountFilter("all");
            }}
            className="h-8 w-44 text-xs"
          >
            <option value="all">{m.routes.allKinds}</option>
            <option value="telegram">{m.channels.kindLabels.telegram}</option>
            <option value="smtp">{m.channels.kindLabels.smtp}</option>
            <option value="notion">{m.channels.kindLabels.notion}</option>
            <option value="plugin">{m.channels.kindLabels.plugin}</option>
          </Select>
        </div>

        <div className="flex items-center gap-2">
          <Label
            htmlFor="routes-filter-account"
            className="whitespace-nowrap text-zinc-500 dark:text-zinc-400"
          >
            {m.routes.filterAccountLabel}
          </Label>
          <Select
            id="routes-filter-account"
            value={accountFilter === "all" ? "all" : String(accountFilter)}
            onChange={(e) =>
              setAccountFilter(
                e.target.value === "all" ? "all" : Number(e.target.value),
              )
            }
            className="h-8 w-52 text-xs"
          >
            <option value="all">{m.routes.allAccounts}</option>
            {filteredAccounts.map((acc) => (
              <option key={acc.id} value={acc.id}>
                {acc.name} ({acc.kind.toUpperCase()})
              </option>
            ))}
          </Select>
        </div>

        {hasActiveFilter && (
          <Button
            variant="ghost"
            size="sm"
            onClick={() => {
              setKindFilter("all");
              setAccountFilter("all");
            }}
          >
            <RotateCcw className="h-3.5 w-3.5" />
            {m.routes.clearFilters}
          </Button>
        )}
      </div>

      {/* Routes List */}
      {routesQuery.isLoading ? (
        <Card className="p-8 text-center text-xs text-zinc-500">
          {m.routes.loading}
        </Card>
      ) : routesQuery.isError ? (
        <QueryErrorState
          label={m.routes.loadError}
          error={routesQuery.error}
          onRetry={() => void routesQuery.refetch()}
          isFetching={routesQuery.isFetching}
        />
      ) : allRoutes.length === 0 ? (
        !channelsQuery.isLoading &&
        !channelsQuery.isError &&
        destinationsById.size === 0 &&
        onNavigateSection ? (
          <EmptyState
            icon={GitFork}
            title={m.routes.emptyTitle}
            description={m.routes.emptyNeedChannelDesc}
            action={
              <Button
                size="sm"
                onClick={() => onNavigateSection("channels")}
              >
                {m.routes.goToChannels}
                <ArrowRight className="h-3.5 w-3.5" />
              </Button>
            }
          />
        ) : (
          <EmptyState
            icon={GitFork}
            title={m.routes.emptyTitle}
            description={m.routes.emptyDesc}
            action={
              <Button
                size="sm"
                onClick={() => {
                  setEditingRoute(null);
                  setEditorOpen(true);
                }}
              >
                <Plus className="h-3.5 w-3.5" />
                {m.routes.createFirst}
              </Button>
            }
          />
        )
      ) : filteredRoutes.length === 0 ? (
        <EmptyState
          icon={GitFork}
          title={m.routes.emptyFilteredTitle}
          description={m.routes.emptyFilteredDesc}
          action={
            <Button
              variant="outline"
              size="sm"
              onClick={() => {
                setKindFilter("all");
                setAccountFilter("all");
              }}
            >
              <RotateCcw className="h-3.5 w-3.5" />
              {m.routes.clearFilters}
            </Button>
          }
        />
      ) : (
        <div className="space-y-3">
          {filteredRoutes.map((route) => {
            const destEntry = destinationsById.get(route.destination_id);
            const targetChannel =
              destEntry?.channel ?? channelsById.get(route.channel_id);
            const targetDest = destEntry?.destination;
            const targetDisabled = Boolean(
              targetChannel &&
                targetDest &&
                (!targetChannel.enabled || !targetDest.enabled),
            );
            const routeTz = route.options.timezone?.trim() || null;
            const effectiveTz = routeTz ?? systemTimezone;
            const hasFilters =
              route.include_keywords.length > 0 ||
              route.exclude_keywords.length > 0 ||
              Boolean(route.include_regex) ||
              Boolean(route.exclude_regex);
            const configuredPlugins = extractConfiguredRoutePlugins(
              route.options.plugins,
            );

            return (
              <Card key={route.id} className="p-4">
                <div className="flex flex-col justify-between gap-3 lg:flex-row lg:items-center">
                  <div className="min-w-0 flex-1 space-y-2">
                    {/* Title + Badges */}
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-sm font-semibold">
                        {route.name}
                      </span>
                      {!route.enabled && (
                        <Badge variant="default">{m.common.disabled}</Badge>
                      )}
                      {targetChannel?.kind === "telegram" && (
                        <>
                          <Badge variant="info">
                            {telegramModeLabel(route.options.telegram_mode, m)}
                            {route.options.telegram_mode === "compact_card" &&
                              (route.options.link_preview === false
                                ? m.routes.previewOff
                                : m.routes.previewOn)}
                          </Badge>
                          {route.options.show_read_original === false && (
                            <Badge variant="outline">
                              {route.options.telegram_mode === "media_mode"
                                ? m.routes.pureMediaBadge
                                : m.routes.readOriginalHiddenBadge}
                            </Badge>
                          )}
                        </>
                      )}
                      <Badge variant="outline">
                        <Languages className="h-3 w-3" />
                        {localeName(
                          route.options.locale ?? legacyLocale ?? uiLocale,
                        )}
                      </Badge>
                      <Badge
                        variant={routeTz ? "mono" : "outline"}
                        title={m.routes.routeTzBadgeTitle(
                          effectiveTz,
                          !routeTz,
                        )}
                      >
                        <Globe className="h-3 w-3" />
                        {routeTz ?? m.routes.inheritSystemTzBadge}
                      </Badge>
                      {(route.options.active_windows ?? []).length > 0 && (
                        <Badge
                          variant="warning"
                          title={m.routes.windowBadgeTitle(effectiveTz)}
                        >
                          <Clock className="h-3 w-3" />
                          {(route.options.active_windows ?? [])
                            .map((w) => formatWindow(w, m.routes.allDay))
                            .join(", ")}
                        </Badge>
                      )}
                      {(route.options.active_weekdays ?? []).length > 0 &&
                        (route.options.active_weekdays ?? []).length < 7 && (
                          <Badge variant="warning">
                            <CalendarDays className="h-3 w-3" />
                            {[...(route.options.active_weekdays ?? [])]
                              .sort((a, b) => a - b)
                              .map((d) => m.routes.weekdaysShort[d - 1] ?? d)
                              .join(" ")}
                          </Badge>
                        )}
                    </div>

                    {/* Source -> Account -> Destination Flow */}
                    <div className="flex flex-wrap items-center gap-2 text-xs">
                      <div className="flex flex-wrap items-center gap-1">
                        {route.feed_ids.map((fid) => {
                          const f = feedsById.get(fid);
                          return (
                            <Badge key={fid} variant="outline">
                              {f?.title || f?.url || m.routes.feedFallback(fid)}
                            </Badge>
                          );
                        })}
                        {route.match_tags.map((tag) => (
                          <Badge key={tag} variant="mono">
                            #{tag}
                          </Badge>
                        ))}
                      </div>

                      <ArrowRight className="h-3.5 w-3.5 shrink-0 text-zinc-400" />

                      <Badge
                        variant={
                          targetChannel && targetDest
                            ? targetDisabled
                              ? "warning"
                              : "success"
                            : "danger"
                        }
                      >
                        {targetChannel && targetDest
                          ? `${targetChannel.name} → ${targetDest.name} (${targetChannel.kind.toUpperCase()})${targetDisabled ? ` (${m.common.disabled})` : ""}`
                          : targetChannel
                            ? `${targetChannel.name} → ${m.routes.destinationFallback(route.destination_id)}`
                            : m.routes.destinationFallback(
                                route.destination_id,
                              )}
                      </Badge>
                    </div>

                    {/* Filter Summary */}
                    {hasFilters && (
                      <div className="flex flex-wrap items-center gap-1.5 pt-0.5 text-[11px] text-zinc-500">
                        <Filter className="h-3 w-3 shrink-0" />
                        {route.include_keywords.length > 0 && (
                          <span>
                            +kw:{" "}
                            <code className="font-mono">
                              {route.include_keywords.join(", ")}
                            </code>
                          </span>
                        )}
                        {route.exclude_keywords.length > 0 && (
                          <span>
                            -kw:{" "}
                            <code className="font-mono">
                              {route.exclude_keywords.join(", ")}
                            </code>
                          </span>
                        )}
                        {route.include_regex && (
                          <span>
                            +re:{" "}
                            <code className="font-mono">
                              /{route.include_regex}/
                            </code>
                          </span>
                        )}
                        {route.exclude_regex && (
                          <span>
                            -re:{" "}
                            <code className="font-mono">
                              /{route.exclude_regex}/
                            </code>
                          </span>
                        )}
                      </div>
                    )}

                    {/* Compact Configured Plugin Badges */}
                    {configuredPlugins.length > 0 && (
                      <div className="flex flex-wrap items-center gap-1.5 pt-0.5">
                        {configuredPlugins.map(([pluginId, pluginCfg]) => {
                          const plugin = pluginsById.get(pluginId);
                          const providerId =
                            typeof pluginCfg.provider_id === "number"
                              ? pluginCfg.provider_id
                              : null;
                          const instance =
                            providerId !== null
                              ? plugin?.instances.find(
                                  (i) => i.id === providerId,
                                )
                              : undefined;

                          const warningReasons: string[] = [];
                          if (!plugin) {
                            warningReasons.push(
                              m.routes.editor.pluginWarningPluginMissing,
                            );
                          } else if (!plugin.enabled) {
                            warningReasons.push(
                              m.routes.editor.pluginWarningPluginDisabled,
                            );
                          }
                          if (providerId !== null) {
                            if (!instance) {
                              warningReasons.push(
                                m.routes.editor.pluginWarningProviderMissing,
                              );
                            } else if (!instance.enabled) {
                              warningReasons.push(
                                m.routes.editor.pluginWarningProviderDisabled,
                              );
                            }
                          }

                          const hasWarning = warningReasons.length > 0;
                          const pluginName = plugin?.manifest.name ?? pluginId;
                          const baseTooltip = instance
                            ? `${pluginName} · ${instance.name}`
                            : providerId !== null
                              ? `${pluginName} · #${providerId}`
                              : pluginName;
                          const tooltip = hasWarning
                            ? `${baseTooltip} (${warningReasons.join(", ")})`
                            : baseTooltip;
                          const shortLabel = instance
                            ? instance.name
                            : providerId !== null
                              ? `#${providerId}`
                              : pluginName;

                          return (
                            <Badge
                              key={pluginId}
                              variant={hasWarning ? "warning" : "outline"}
                              title={tooltip}
                              className={`gap-1 py-0.5 text-[11px] ${
                                hasWarning ? "opacity-80" : ""
                              }`}
                            >
                              <PluginIcon
                                icon={plugin?.manifest.icon}
                                className={`h-3 w-3 shrink-0 ${
                                  hasWarning
                                    ? ""
                                    : "text-emerald-600 dark:text-emerald-400"
                                }`}
                              />
                              <span className="max-w-[160px] truncate">
                                {shortLabel}
                              </span>
                              {hasWarning && (
                                <AlertTriangle className="h-3 w-3 shrink-0 text-amber-600 dark:text-amber-400" />
                              )}
                            </Badge>
                          );
                        })}
                      </div>
                    )}
                  </div>

                  {/* Controls */}
                  <div className="flex shrink-0 items-center gap-2">
                    <Switch
                      checked={route.enabled}
                      onCheckedChange={(enabled) =>
                        toggleMutation.mutate({ id: route.id, enabled })
                      }
                    />
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={() => {
                        setEditingRoute(route);
                        setEditorOpen(true);
                      }}
                    >
                      <Pencil className="h-3.5 w-3.5" />
                      {m.common.edit}
                    </Button>
                    <Button
                      variant="ghost"
                      size="icon"
                      onClick={() => setDeletingRoute(route)}
                      title={m.common.delete}
                      aria-label={m.common.delete}
                      className="text-rose-600 hover:bg-rose-50 dark:text-rose-400 dark:hover:bg-rose-950/40"
                    >
                      <Trash2 className="h-4 w-4" />
                    </Button>
                  </div>
                </div>
              </Card>
            );
          })}
        </div>
      )}

      {/* Route Editor Modal */}
      {editorOpen && (
        <RouteEditorModal
          open={editorOpen}
          onClose={() => setEditorOpen(false)}
          route={editingRoute}
          feeds={feedsQuery.data ?? []}
          channels={channels}
          plugins={plugins}
          knownTags={allFeedTags}
          systemTimezone={systemTimezone}
          legacyLocale={legacyLocale}
          onNavigateSection={onNavigateSection}
        />
      )}

      {/* Delete Confirmation */}
      <ConfirmDialog
        open={deletingRoute !== null}
        onClose={() => setDeletingRoute(null)}
        onConfirm={() => {
          if (deletingRoute) deleteMutation.mutate(deletingRoute.id);
        }}
        title={m.routes.deleteModalTitle}
        description={m.routes.deleteModalDesc(deletingRoute?.name ?? "")}
        confirmLabel={m.routes.deleteModalConfirm}
        loading={deleteMutation.isPending}
      />
    </div>
  );
}

// ---------------------------------------------------------------------------
// Route Editor Modal
// ---------------------------------------------------------------------------

function RouteEditorModal({
  open,
  onClose,
  route,
  feeds,
  channels,
  plugins,
  knownTags,
  systemTimezone,
  legacyLocale,
  onNavigateSection,
}: {
  open: boolean;
  onClose: () => void;
  route: RouteDto | null;
  feeds: FeedDto[];
  channels: ChannelDto[];
  plugins: PluginDto[];
  knownTags: string[];
  systemTimezone: string;
  legacyLocale: Locale | null;
  onNavigateSection?: (section: NavSection) => void;
}) {
  const { m, locale: uiLocale } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();
  const isEdit = route !== null;

  const timeZones = useMemo(() => listTimeZones(), []);
  const detectedZone = useMemo(() => browserTimeZone(), []);

  const channelsWithDestinations = useMemo(
    () => channels.filter((c) => c.destinations.length > 0),
    [channels],
  );

  const destinationsById = useMemo(() => {
    const map = new Map<
      number,
      { channel: ChannelDto; destination: ChannelDestinationDto }
    >();
    for (const c of channels) {
      for (const d of c.destinations) {
        map.set(d.id, { channel: c, destination: d });
      }
    }
    return map;
  }, [channels]);

  const firstDestinationId =
    channelsWithDestinations[0]?.destinations[0]?.id ?? 0;

  const [name, setName] = useState(route?.name ?? "");
  const [feedIds, setFeedIds] = useState<number[]>(route?.feed_ids ?? []);
  const [matchTags, setMatchTags] = useState<string[]>(
    route?.match_tags ?? [],
  );
  const [destinationId, setDestinationId] = useState<number>(
    route?.destination_id ?? firstDestinationId,
  );
  const effectiveDestinationId =
    destinationId || (!isEdit ? firstDestinationId : 0);
  const [includeKeywords, setIncludeKeywords] = useState<string[]>(
    route?.include_keywords ?? [],
  );
  const [excludeKeywords, setExcludeKeywords] = useState<string[]>(
    route?.exclude_keywords ?? [],
  );
  const [includeRegex, setIncludeRegex] = useState(
    route?.include_regex ?? "",
  );
  const [excludeRegex, setExcludeRegex] = useState(
    route?.exclude_regex ?? "",
  );
  const [telegramMode, setTelegramMode] = useState<TelegramDeliveryMode>(
    route?.options.telegram_mode ?? "rich_message",
  );
  const [linkPreview, setLinkPreview] = useState<boolean>(
    route?.options.link_preview ?? true,
  );
  const [showReadOriginal, setShowReadOriginal] = useState<boolean>(
    route?.options.show_read_original ?? true,
  );
  const [deliveryLocale, setDeliveryLocale] = useState<SystemLocale>(
    route ? (route.options.locale ?? legacyLocale ?? uiLocale) : uiLocale,
  );
  const [routeTimezone, setRouteTimezone] = useState<string>(
    route?.options.timezone ?? "",
  );
  const [activeWindows, setActiveWindows] = useState<ActiveWindow[]>(
    route?.options.active_windows?.map((w) => ({ ...w })) ?? [],
  );
  const [activeWeekdays, setActiveWeekdays] = useState<number[]>(
    route?.options.active_weekdays ?? [],
  );
  const [initialPluginIds] = useState<ReadonlySet<string>>(
    () =>
      new Set(
        extractConfiguredRoutePlugins(route?.options.plugins).map(
          ([pid]) => pid,
        ),
      ),
  );
  const [pluginOptions, setPluginOptions] = useState<
    Record<string, Record<string, unknown>>
  >(() => {
    const initial: Record<string, Record<string, unknown>> = {};
    for (const [pid, cfg] of extractConfiguredRoutePlugins(
      route?.options.plugins,
    )) {
      initial[pid] = { ...cfg };
    }
    return initial;
  });
  const [pluginSchemaValues, setPluginSchemaValues] = useState<
    Record<string, SchemaFieldValues>
  >(() => {
    const initial: Record<string, SchemaFieldValues> = {};
    for (const [pid, cfg] of extractConfiguredRoutePlugins(
      route?.options.plugins,
    )) {
      const target = plugins.find((p) => p.id === pid);
      const remaining = buildRemainingRouteOptionSchema(
        target?.manifest.route_option_schema,
      );
      if (remaining) {
        initial[pid] = initSchemaFieldValues(
          remaining,
          cfg,
          target?.manifest.allowed_hosts,
        );
      }
    }
    return initial;
  });
  const [pluginOrder, setPluginOrder] = useState<string[]>(() => {
    const configured = extractConfiguredRoutePlugins(
      route?.options.plugins,
    ).map(([pid]) => pid);
    const saved = (route?.options.plugin_order ?? []).filter((id) =>
      configured.includes(id),
    );
    for (const id of configured) {
      if (!saved.includes(id)) saved.push(id);
    }
    return saved;
  });
  const [pluginsSectionOpen, setPluginsSectionOpen] = useState<boolean>(
    () => extractConfiguredRoutePlugins(route?.options.plugins).length > 0,
  );
  const [enabled, setEnabled] = useState<boolean>(route?.enabled ?? true);
  const [formError, setFormError] = useState<string | null>(null);

  const cleanedPluginOptions = useMemo(
    () => cleanPluginOptionsForSubmit(pluginOptions),
    [pluginOptions],
  );

  const visiblePlugins = useMemo(() => {
    const filtered = plugins.filter(
      (p) =>
        p.kind !== "channel" &&
        ((p.enabled && p.compatible) ||
          pluginOptions[p.id] !== undefined ||
          initialPluginIds.has(p.id)),
    );
    if (pluginOrder.length === 0) return filtered;
    const rank = new Map<string, number>();
    pluginOrder.forEach((id, idx) => rank.set(id, idx));
    return [...filtered].sort((a, b) => {
      const ra = rank.get(a.id) ?? Number.MAX_SAFE_INTEGER;
      const rb = rank.get(b.id) ?? Number.MAX_SAFE_INTEGER;
      if (ra !== rb) return ra - rb;
      return a.id.localeCompare(b.id);
    });
  }, [plugins, pluginOptions, initialPluginIds, pluginOrder]);

  const enabledPluginIds = useMemo(
    () =>
      visiblePlugins
        .map((p) => p.id)
        .filter((id) => cleanedPluginOptions[id] !== undefined),
    [visiblePlugins, cleanedPluginOptions],
  );

  const movePlugin = (pluginId: string, direction: -1 | 1) => {
    const idx = enabledPluginIds.indexOf(pluginId);
    const target = idx + direction;
    if (idx < 0 || target < 0 || target >= enabledPluginIds.length) return;
    const next = [...enabledPluginIds];
    [next[idx], next[target]] = [next[target], next[idx]];
    setPluginOrder(next);
  };
  const activePluginCount = enabledPluginIds.length;

  const toggleRoutePlugin = (pluginId: string, enabledOnRoute: boolean) => {
    if (enabledOnRoute) {
      const targetPlugin = plugins.find((p) => p.id === pluginId);
      setPluginOptions((prev) => {
        const current: Record<string, unknown> = { ...(prev[pluginId] ?? {}) };
        if (current.enabled === false) {
          delete current.enabled;
        }
        const rawSchema = targetPlugin?.manifest.route_option_schema;
        const requiredSet = new Set<string>(
          Array.isArray(rawSchema?.required)
            ? rawSchema.required.filter((k): k is string => typeof k === "string")
            : [],
        );
        const props = rawSchema?.properties ?? {};
        for (const [propKey, propSchema] of Object.entries(props)) {
          if (!isSpecialRouteOptionKey(propKey, propSchema)) continue;
          if (current[propKey] !== undefined) continue;
          if (propSchema.default !== undefined && propSchema.default !== null) {
            current[propKey] = propSchema.default;
          } else if (
            (propKey === "provider_id" ||
              propSchema.source === "plugin_instances") &&
            (requiredSet.has(propKey) || propSchema.nullable === false) &&
            targetPlugin &&
            targetPlugin.instances.length > 0
          ) {
            const preferred =
              targetPlugin.instances.find((i) => i.enabled) ??
              targetPlugin.instances[0];
            current[propKey] = preferred.id;
          }
        }
        return { ...prev, [pluginId]: current };
      });
      const remainingSchema = buildRemainingRouteOptionSchema(
        targetPlugin?.manifest.route_option_schema,
      );
      if (remainingSchema) {
        setPluginSchemaValues((prev) => ({
          ...prev,
          [pluginId]: initSchemaFieldValues(
            remainingSchema,
            pluginOptions[pluginId],
            targetPlugin?.manifest.allowed_hosts,
          ),
        }));
      }
      setPluginOrder((prev) =>
        prev.includes(pluginId) ? prev : [...prev, pluginId],
      );
    } else {
      setPluginOptions((prev) => {
        const next = { ...prev };
        delete next[pluginId];
        return next;
      });
      setPluginSchemaValues((prev) => {
        if (!(pluginId in prev)) return prev;
        const next = { ...prev };
        delete next[pluginId];
        return next;
      });
      setPluginOrder((prev) => prev.filter((id) => id !== pluginId));
    }
  };

  const updatePluginField = (
    pluginId: string,
    propKey: string,
    value: unknown,
  ) => {
    let removedLinkRewrite = false;
    setPluginOptions((prev) => {
      const nextPluginObj = { ...(prev[pluginId] ?? {}) };
      if (value === null || value === undefined || value === "") {
        delete nextPluginObj[propKey];
      } else {
        nextPluginObj[propKey] = value;
      }
      const next = { ...prev };
      if (
        pluginId === "link-rewrite" &&
        Object.keys(nextPluginObj).length === 0
      ) {
        delete next[pluginId];
        removedLinkRewrite = true;
      } else {
        next[pluginId] = nextPluginObj;
      }
      return next;
    });
    if (pluginId === "link-rewrite") {
      if (removedLinkRewrite || value === null || value === undefined || value === "") {
        setPluginOrder((prev) => prev.filter((id) => id !== pluginId));
      } else {
        setPluginOrder((prev) =>
          prev.includes(pluginId) ? prev : [...prev, pluginId],
        );
      }
    }
  };

  const selectedChannel = destinationsById.get(effectiveDestinationId)?.channel;

  const trimmedTz = routeTimezone.trim();
  const effectiveTz = trimmedTz || systemTimezone;
  const isEffectiveTzValid = timeZones.includes(effectiveTz);
  const tzNow = isEffectiveTzValid ? currentTimeIn(effectiveTz) : null;
  const tzOffset = isEffectiveTzValid ? utcOffsetLabel(effectiveTz) : null;

  const telegramModes: Array<{
    id: TelegramDeliveryMode;
    label: string;
    summary: string;
    icon: typeof FileText;
  }> = [
    {
      id: "rich_message",
      label: m.routes.modes.rich_message.label,
      summary: m.routes.modes.rich_message.summary,
      icon: FileText,
    },
    {
      id: "compact_card",
      label: m.routes.modes.compact_card.label,
      summary: m.routes.modes.compact_card.summary,
      icon: MessageSquareText,
    },
    {
      id: "media_mode",
      label: m.routes.modes.media_mode.label,
      summary: m.routes.modes.media_mode.summary,
      icon: Image,
    },
  ];

  const toggleFeedSelection = (id: number) => {
    setFeedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    );
  };

  const saveMutation = useMutation({
    mutationFn: async (
      finalPlugins: Record<string, Record<string, unknown>>,
    ) => {
      const options: RouteOptions = {
        ...(selectedChannel?.kind === "telegram"
          ? {
              telegram_mode: telegramMode,
              link_preview:
                telegramMode === "compact_card" ? linkPreview : undefined,
              show_read_original: showReadOriginal,
            }
          : {}),
        locale: deliveryLocale,
        timezone: trimmedTz || null,
        active_windows: activeWindows,
        active_weekdays: [...activeWeekdays].sort((a, b) => a - b),
        plugins: finalPlugins,
        plugin_order: visiblePlugins
          .map((p) => p.id)
          .filter((id) => finalPlugins[id] !== undefined),
      };

      if (isEdit && route) {
        const payload: UpdateRouteRequest = {
          name: name.trim(),
          feed_ids: feedIds,
          match_tags: matchTags,
          destination_id: effectiveDestinationId,
          include_keywords: includeKeywords,
          exclude_keywords: excludeKeywords,
          include_regex: includeRegex.trim() || null,
          exclude_regex: excludeRegex.trim() || null,
          options,
          enabled,
        };
        return api.routes.update(route.id, payload);
      }

      const payload: CreateRouteRequest = {
        name: name.trim(),
        feed_ids: feedIds,
        match_tags: matchTags,
        destination_id: effectiveDestinationId,
        include_keywords: includeKeywords,
        exclude_keywords: excludeKeywords,
        include_regex: includeRegex.trim() || null,
        exclude_regex: excludeRegex.trim() || null,
        options,
        enabled,
      };
      return api.routes.create(payload);
    },
    onSuccess: () => {
      toast.success(isEdit ? m.routes.toastUpdated : m.routes.toastCreated);
      void queryClient.invalidateQueries({ queryKey: ["routes"] });
      onClose();
    },
    onError: (err) => {
      setFormError(errorMessage(err));
    },
  });

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    setFormError(null);

    if (!name.trim()) {
      setFormError(m.routes.editor.errEmptyName);
      return;
    }
    if (!effectiveDestinationId) {
      setFormError(m.routes.editor.errNoDestination);
      return;
    }
    if (feedIds.length === 0 && matchTags.length === 0) {
      setFormError(m.routes.editor.errNoSource);
      return;
    }
    if (trimmedTz && !timeZones.includes(trimmedTz)) {
      setFormError(m.routes.editor.errInvalidTimezone);
      return;
    }
    if (
      activeWindows.some((w) => !TIME_RE.test(w.start) || !TIME_RE.test(w.end))
    ) {
      setFormError(m.routes.editor.errWindowTime);
      return;
    }
    const incErr = validateRegex(includeRegex);
    if (incErr) {
      setFormError(m.routes.editor.errIncludeRegex(incErr));
      return;
    }
    const excErr = validateRegex(excludeRegex);
    if (excErr) {
      setFormError(m.routes.editor.errExcludeRegex(excErr));
      return;
    }

    const basePlugins = cleanPluginOptionsForSubmit(pluginOptions);
    const finalPlugins: Record<string, Record<string, unknown>> = {};
    for (const [pluginId, rawCfg] of Object.entries(basePlugins)) {
      const targetPlugin = plugins.find((p) => p.id === pluginId);
      const remainingSchema = buildRemainingRouteOptionSchema(
        targetPlugin?.manifest.route_option_schema,
      );
      if (!remainingSchema) {
        finalPlugins[pluginId] = rawCfg;
        continue;
      }
      const remProps = (remainingSchema.properties ?? {}) as Record<
        string,
        unknown
      >;
      const values =
        pluginSchemaValues[pluginId] ??
        initSchemaFieldValues(
          remainingSchema,
          rawCfg,
          targetPlugin?.manifest.allowed_hosts,
        );
      const { config, error } = buildValidatedSchemaConfig(
        remainingSchema,
        values,
        false,
        undefined,
        m,
      );
      if (error || !config) {
        const prefix = targetPlugin?.manifest.name ?? pluginId;
        setFormError(`${prefix}: ${error ?? "Invalid plugin option"}`);
        return;
      }
      const merged: Record<string, unknown> = {};
      for (const [k, v] of Object.entries(rawCfg)) {
        if (!(k in remProps)) {
          merged[k] = v;
        }
      }
      Object.assign(merged, config);
      finalPlugins[pluginId] = merged;
    }

    saveMutation.mutate(finalPlugins);
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      title={
        isEdit
          ? m.routes.editor.editTitle(route?.name ?? "")
          : m.routes.editor.newTitle
      }
      description={m.routes.editor.desc}
      size="xl"
      footer={
        <>
          <Button variant="outline" onClick={onClose}>
            {m.common.cancel}
          </Button>
          <Button onClick={handleSubmit} loading={saveMutation.isPending}>
            {isEdit ? m.routes.editor.saveRoute : m.routes.editor.createRoute}
          </Button>
        </>
      }
    >
      <form onSubmit={handleSubmit} className="space-y-5">
        <div className="grid gap-4 sm:grid-cols-2">
          <div>
            <Label htmlFor="route-name">{m.routes.editor.nameLabel}</Label>
            <Input
              id="route-name"
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder={m.routes.editor.namePlaceholder}
              className="mt-1.5"
            />
          </div>

          <div>
            <Label htmlFor="route-destination">
              {m.routes.editor.destinationLabel}
            </Label>
            <Select
              id="route-destination"
              value={effectiveDestinationId || ""}
              onChange={(e) => setDestinationId(Number(e.target.value))}
              className="mt-1.5"
            >
              {channelsWithDestinations.length === 0 ? (
                <option value="">{m.routes.editor.noDestinationsOption}</option>
              ) : (
                channelsWithDestinations.map((ch) => (
                  <optgroup
                    key={ch.id}
                    label={`${ch.name} (${ch.kind.toUpperCase()})`}
                  >
                    {ch.destinations.map((dest) => (
                      <option key={dest.id} value={dest.id}>
                        {dest.name}
                        {!ch.enabled || !dest.enabled
                          ? ` (${m.common.disabled})`
                          : ""}
                      </option>
                    ))}
                  </optgroup>
                ))
              )}
            </Select>
            {channelsWithDestinations.length === 0 && onNavigateSection && (
              <div className="mt-2 flex flex-wrap items-center justify-between gap-2 rounded-lg border border-amber-200/80 bg-amber-50/70 px-3 py-2 text-xs text-amber-900 dark:border-amber-900/60 dark:bg-amber-950/40 dark:text-amber-200">
                <span>{m.routes.editor.noDestinationsHint}</span>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => {
                    onClose();
                    onNavigateSection("channels");
                  }}
                >
                  {m.routes.goToChannels}
                  <ArrowRight className="h-3.5 w-3.5" />
                </Button>
              </div>
            )}
          </div>
        </div>

        {/* Source Selector */}
        <div className="space-y-3 rounded-xl border border-zinc-200 p-4 dark:border-zinc-800">
          <div className="flex items-center justify-between">
            <h3 className="text-xs font-semibold tracking-wider text-zinc-500 uppercase">
              {m.routes.editor.sourceHeading}
            </h3>
            {feeds.length > 0 && (
              <div className="flex items-center gap-2 text-xs">
                <button
                  type="button"
                  onClick={() => setFeedIds(feeds.map((f) => f.id))}
                  className="cursor-pointer text-zinc-600 hover:underline dark:text-zinc-300"
                >
                  {m.routes.editor.selectAll(feeds.length)}
                </button>
                <span className="text-zinc-300">·</span>
                <button
                  type="button"
                  onClick={() => setFeedIds([])}
                  className="cursor-pointer text-zinc-500 hover:underline"
                >
                  {m.common.clear}
                </button>
              </div>
            )}
          </div>

          <div>
            <Label>{m.routes.editor.matchTagsLabel}</Label>
            <div className="mt-1">
              <TagInput
                values={matchTags}
                onChange={setMatchTags}
                suggestions={knownTags}
                placeholder={m.routes.editor.matchTagsPlaceholder}
              />
            </div>
          </div>

          <div>
            <Label>{m.routes.editor.explicitFeedsLabel(feedIds.length)}</Label>
            {feeds.length === 0 ? (
              <div className="mt-1.5 flex flex-wrap items-center justify-between gap-2 rounded-lg border border-zinc-200/80 bg-zinc-50/70 px-3 py-2 text-xs text-zinc-600 dark:border-zinc-800 dark:bg-zinc-950/40 dark:text-zinc-400">
                <span>{m.routes.editor.noFeedsHint}</span>
                {onNavigateSection && (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    onClick={() => {
                      onClose();
                      onNavigateSection("feeds");
                    }}
                  >
                    {m.routes.goToFeeds}
                    <ArrowRight className="h-3.5 w-3.5" />
                  </Button>
                )}
              </div>
            ) : (
              <div className="mt-1.5 grid max-h-36 gap-1.5 overflow-y-auto rounded-lg border border-zinc-200 bg-zinc-50/50 p-2 sm:grid-cols-2 dark:border-zinc-800 dark:bg-zinc-950">
                {feeds.map((f) => {
                  const checked = feedIds.includes(f.id);
                  return (
                    <label
                      key={f.id}
                      className={`flex cursor-pointer items-center gap-2 rounded-md px-2.5 py-1.5 text-xs ${
                        checked
                          ? "bg-zinc-900 text-white dark:bg-zinc-100 dark:text-zinc-900"
                          : "hover:bg-zinc-100 dark:hover:bg-zinc-900"
                      }`}
                    >
                      <input
                        type="checkbox"
                        checked={checked}
                        onChange={() => toggleFeedSelection(f.id)}
                        className="accent-emerald-500"
                      />
                      <span className="truncate font-medium">
                        {f.title || f.url}
                      </span>
                    </label>
                  );
                })}
              </div>
            )}
          </div>
        </div>

        {/* Telegram Presentation Options (3 Modes) */}
        {selectedChannel?.kind === "telegram" && (
          <div className="space-y-3 rounded-xl border border-zinc-200 p-4 dark:border-zinc-800">
            <h3 className="text-xs font-semibold tracking-wider text-zinc-500 uppercase">
              {m.routes.editor.tgHeading}
            </h3>

            {(selectedChannel.capabilities.supports_rich_message === false ||
              Boolean(selectedChannel.capabilities.fallback_reason)) &&
              telegramMode === "rich_message" && (
                <div className="flex items-start gap-2 rounded-lg border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800 dark:border-amber-900/60 dark:bg-amber-950/40 dark:text-amber-200">
                  <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
                  <span>{m.routes.editor.tgFallbackNotice}</span>
                </div>
              )}

            <div className="grid gap-2.5 sm:grid-cols-3">
              {telegramModes.map((modeOpt) => {
                const Icon = modeOpt.icon;
                const active = telegramMode === modeOpt.id;
                return (
                  <button
                    key={modeOpt.id}
                    type="button"
                    onClick={() => setTelegramMode(modeOpt.id)}
                    className={`flex cursor-pointer flex-col justify-between rounded-lg border p-3 text-left transition-colors ${
                      active
                        ? "border-zinc-900 bg-zinc-900 text-white dark:border-zinc-100 dark:bg-zinc-100 dark:text-zinc-900"
                        : "border-zinc-200 bg-white hover:bg-zinc-50 dark:border-zinc-800 dark:bg-zinc-950"
                    }`}
                  >
                    <div className="flex items-center gap-2">
                      <Icon className="h-4 w-4 shrink-0" />
                      <span className="text-xs font-semibold">
                        {modeOpt.label}
                      </span>
                    </div>
                    <p
                      className={`mt-2 text-[11px] leading-snug ${
                        active
                          ? "text-zinc-300 dark:text-zinc-600"
                          : "text-zinc-500 dark:text-zinc-400"
                      }`}
                    >
                      {modeOpt.summary}
                    </p>
                  </button>
                );
              })}
            </div>

            <div className="space-y-3 rounded-lg border border-zinc-200/80 bg-zinc-50/70 p-3 dark:border-zinc-800 dark:bg-zinc-950/60">
              <Switch
                id="tg-show-read-original"
                checked={showReadOriginal}
                onCheckedChange={setShowReadOriginal}
                label={
                  telegramMode === "media_mode"
                    ? m.routes.editor.showReadOriginalMediaLabel
                    : m.routes.editor.showReadOriginalLabel
                }
                description={
                  telegramMode === "media_mode"
                    ? m.routes.editor.showReadOriginalMediaDesc
                    : m.routes.editor.showReadOriginalDesc
                }
              />
              {telegramMode === "media_mode" && !showReadOriginal && (
                <div
                  role="status"
                  className="flex items-start gap-2 rounded-lg border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800 dark:border-amber-900/60 dark:bg-amber-950/40 dark:text-amber-200"
                >
                  <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
                  <span>{m.routes.editor.pureMediaActiveWarning}</span>
                </div>
              )}
              {telegramMode === "compact_card" && (
                <div className="border-t border-zinc-200/70 pt-3 dark:border-zinc-800">
                  <Switch
                    id="tg-link-preview"
                    checked={linkPreview}
                    onCheckedChange={setLinkPreview}
                    label={m.routes.editor.linkPreviewLabel}
                    description={m.routes.editor.linkPreviewDesc}
                  />
                </div>
              )}
            </div>
          </div>
        )}

        {/* Delivery Language */}
        <div className="space-y-3 rounded-xl border border-zinc-200 p-4 dark:border-zinc-800">
          <h3 className="flex items-center gap-1.5 text-xs font-semibold tracking-wider text-zinc-500 uppercase">
            <Languages className="h-3.5 w-3.5" />
            {m.routes.editor.languageHeading}
          </h3>
          <div className="grid gap-2.5 sm:grid-cols-2">
            {(["zh-CN", "en"] as const).map((loc) => {
              const active = deliveryLocale === loc;
              return (
                <button
                  key={loc}
                  type="button"
                  onClick={() => setDeliveryLocale(loc)}
                  className={`flex cursor-pointer items-center justify-between rounded-lg border px-3.5 py-2 text-left transition-colors ${
                    active
                      ? "border-zinc-900 bg-zinc-900 text-white dark:border-zinc-100 dark:bg-zinc-100 dark:text-zinc-900"
                      : "border-zinc-200 bg-white text-zinc-700 hover:bg-zinc-50 dark:border-zinc-800 dark:bg-zinc-950 dark:text-zinc-300 dark:hover:bg-zinc-800/70"
                  }`}
                >
                  <span className="text-xs font-semibold">
                    {localeName(loc)}
                  </span>
                  <span
                    className={`font-mono text-[11px] ${
                      active
                        ? "text-zinc-300 dark:text-zinc-600"
                        : "text-zinc-500"
                    }`}
                  >
                    {loc}
                  </span>
                </button>
              );
            })}
          </div>
          <FieldHint>{m.routes.editor.languageHint}</FieldHint>
        </div>

        {/* Route Timezone */}
        <div className="space-y-3 rounded-xl border border-zinc-200 p-4 dark:border-zinc-800">
          <h3 className="flex items-center gap-1.5 text-xs font-semibold tracking-wider text-zinc-500 uppercase">
            <Globe className="h-3.5 w-3.5" />
            {m.routes.editor.timezoneHeading}
          </h3>
          <div>
            <Label htmlFor="route-timezone">
              {m.routes.editor.timezoneLabel}
            </Label>
            <div className="mt-1.5 flex flex-wrap items-center gap-2">
              <Input
                id="route-timezone"
                list="fc-route-timezone-options"
                value={routeTimezone}
                onChange={(e) => {
                  setRouteTimezone(e.target.value);
                  setFormError(null);
                }}
                placeholder={m.routes.editor.timezonePlaceholder(
                  systemTimezone,
                )}
                autoComplete="off"
                spellCheck={false}
                className="max-w-xs font-mono text-xs"
              />
              <datalist id="fc-route-timezone-options">
                {timeZones.map((tz) => (
                  <option key={tz} value={tz} />
                ))}
              </datalist>
              {trimmedTz && (
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => {
                    setRouteTimezone("");
                    setFormError(null);
                  }}
                >
                  {m.routes.editor.timezoneInheritBtn}
                </Button>
              )}
              {detectedZone && detectedZone !== trimmedTz && (
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => {
                    setRouteTimezone(detectedZone);
                    setFormError(null);
                  }}
                >
                  {m.settings.timezoneUseBrowser(detectedZone)}
                </Button>
              )}
              {tzNow && (
                <Badge variant="mono">
                  {m.settings.timezoneNow(tzNow, tzOffset)}
                </Badge>
              )}
            </div>
            <FieldHint>{m.routes.editor.timezoneHint}</FieldHint>
          </div>
        </div>

        {/* Active Windows */}
        <div className="space-y-3 rounded-xl border border-zinc-200 p-4 dark:border-zinc-800">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="flex items-center gap-1.5 text-xs font-semibold tracking-wider text-zinc-500 uppercase">
              <Clock className="h-3.5 w-3.5" />
              {m.routes.editor.windowsHeading}
            </h3>
            <Badge variant="mono">
              {m.routes.editor.timezoneBadge(effectiveTz, !trimmedTz)}
            </Badge>
          </div>
          <FieldHint className="mt-0">
            {m.routes.editor.windowsHint(effectiveTz)}
          </FieldHint>

          {activeWindows.length === 0 ? (
            <p className="rounded-lg border border-dashed border-zinc-200 px-3 py-2 text-xs text-zinc-500 dark:border-zinc-800 dark:text-zinc-400">
              {m.routes.editor.windowsAlways}
            </p>
          ) : (
            <div className="space-y-2">
              {activeWindows.map((w, idx) => (
                <div
                  // biome-ignore lint/suspicious/noArrayIndexKey: rows are positional and editable
                  key={idx}
                  className="flex flex-wrap items-center gap-2"
                >
                  <Input
                    type="time"
                    value={w.start}
                    onChange={(e) =>
                      setActiveWindows((prev) =>
                        prev.map((x, i) =>
                          i === idx ? { ...x, start: e.target.value } : x,
                        ),
                      )
                    }
                    aria-label={m.routes.editor.windowStart}
                    className="w-32 font-mono"
                  />
                  <span className="text-xs text-zinc-400">–</span>
                  <Input
                    type="time"
                    value={w.end}
                    onChange={(e) =>
                      setActiveWindows((prev) =>
                        prev.map((x, i) =>
                          i === idx ? { ...x, end: e.target.value } : x,
                        ),
                      )
                    }
                    aria-label={m.routes.editor.windowEnd}
                    className="w-32 font-mono"
                  />
                  {w.start && w.start === w.end ? (
                    <Badge variant="info">{m.routes.allDay}</Badge>
                  ) : (
                    w.start &&
                    w.end &&
                    w.end < w.start && (
                      <Badge variant="info">
                        {m.routes.editor.windowWraps}
                      </Badge>
                    )
                  )}
                  <Button
                    variant="ghost"
                    size="icon"
                    onClick={() =>
                      setActiveWindows((prev) =>
                        prev.filter((_, i) => i !== idx),
                      )
                    }
                    title={m.routes.editor.removeWindow}
                    aria-label={m.routes.editor.removeWindow}
                    className="text-rose-600 hover:bg-rose-50 dark:text-rose-400 dark:hover:bg-rose-950/40"
                  >
                    <Trash2 className="h-4 w-4" />
                  </Button>
                </div>
              ))}
            </div>
          )}

          <Button
            variant="outline"
            size="sm"
            onClick={() =>
              setActiveWindows((prev) => [
                ...prev,
                { start: "09:00", end: "18:00" },
              ])
            }
          >
            <Plus className="h-3.5 w-3.5" />
            {m.routes.editor.addWindow}
          </Button>

          <div className="space-y-1.5 border-t border-zinc-100 pt-3 dark:border-zinc-800">
            <Label>{m.routes.editor.weekdaysLabel}</Label>
            <div className="flex flex-wrap gap-1.5">
              {WEEKDAYS.map((d) => {
                const active = activeWeekdays.includes(d);
                return (
                  <button
                    key={d}
                    type="button"
                    aria-pressed={active}
                    onClick={() =>
                      setActiveWeekdays((prev) =>
                        prev.includes(d)
                          ? prev.filter((x) => x !== d)
                          : [...prev, d],
                      )
                    }
                    className={`min-w-11 cursor-pointer rounded-md border px-2.5 py-1 text-xs font-medium transition-colors ${
                      active
                        ? "border-zinc-900 bg-zinc-900 text-white dark:border-zinc-100 dark:bg-zinc-100 dark:text-zinc-900"
                        : "border-zinc-200 bg-white text-zinc-600 hover:bg-zinc-50 dark:border-zinc-800 dark:bg-zinc-950 dark:text-zinc-400 dark:hover:bg-zinc-800/70"
                    }`}
                  >
                    {m.routes.weekdaysShort[d - 1]}
                  </button>
                );
              })}
            </div>
            <FieldHint>
              {activeWeekdays.length === 0
                ? m.routes.editor.weekdaysEveryDay
                : m.routes.editor.weekdaysHint}
            </FieldHint>
          </div>
          <FieldHint>{m.routes.editor.queuedOutsideHint}</FieldHint>
        </div>

        {/* Content Filter Rules */}
        <div className="space-y-3 rounded-xl border border-zinc-200 p-4 dark:border-zinc-800">
          <h3 className="text-xs font-semibold tracking-wider text-zinc-500 uppercase">
            {m.routes.editor.filtersHeading}
          </h3>
          <div className="grid gap-3 sm:grid-cols-2">
            <div>
              <Label>{m.routes.editor.includeKeywordsLabel}</Label>
              <div className="mt-1">
                <TagInput
                  values={includeKeywords}
                  onChange={setIncludeKeywords}
                  placeholder={m.routes.editor.includeKeywordsPlaceholder}
                />
              </div>
            </div>
            <div>
              <Label>{m.routes.editor.excludeKeywordsLabel}</Label>
              <div className="mt-1">
                <TagInput
                  values={excludeKeywords}
                  onChange={setExcludeKeywords}
                  placeholder={m.routes.editor.excludeKeywordsPlaceholder}
                />
              </div>
            </div>
            <div>
              <Label>{m.routes.editor.includeRegexLabel}</Label>
              <Input
                value={includeRegex}
                onChange={(e) => setIncludeRegex(e.target.value)}
                placeholder="(?i)\b(release|cve-\d+)\b"
                className="mt-1 font-mono text-xs"
              />
              <FieldHint>{m.routes.editor.regexHint}</FieldHint>
            </div>
            <div>
              <Label>{m.routes.editor.excludeRegexLabel}</Label>
              <Input
                value={excludeRegex}
                onChange={(e) => setExcludeRegex(e.target.value)}
                placeholder="(?i)\b(digest|advertisement)\b"
                className="mt-1 font-mono text-xs"
              />
            </div>
          </div>
        </div>

        {/* Collapsible Plugins Section */}
        <div className="rounded-xl border border-zinc-200 dark:border-zinc-800">
          <button
            type="button"
            onClick={() => setPluginsSectionOpen((openState) => !openState)}
            className="flex w-full cursor-pointer items-center justify-between px-4 py-3 text-left transition-colors hover:bg-zinc-50/70 dark:hover:bg-zinc-950/40"
          >
            <div className="flex items-center gap-2">
              {pluginsSectionOpen ? (
                <ChevronDown className="h-3.5 w-3.5 text-zinc-400" />
              ) : (
                <ChevronRight className="h-3.5 w-3.5 text-zinc-400" />
              )}
              <Puzzle className="h-3.5 w-3.5 text-zinc-500" />
              <span className="text-xs font-semibold tracking-wider text-zinc-500 uppercase">
                {m.routes.editor.pluginsHeading}
              </span>
            </div>
            {activePluginCount > 0 && (
              <Badge variant="info">
                {m.routes.editor.pluginsActiveCount(activePluginCount)}
              </Badge>
            )}
          </button>

          {pluginsSectionOpen && (
            <div className="space-y-3 border-t border-zinc-100 p-4 dark:border-zinc-800">
              {enabledPluginIds.length > 1 && (
                <p className="text-[11px] text-zinc-500 dark:text-zinc-400">
                  {m.routes.editor.pluginOrderHint}
                </p>
              )}
              {visiblePlugins.length === 0 ? (
                <p className="text-xs text-zinc-500 dark:text-zinc-400">
                  {m.routes.editor.pluginsNoneEnabled}
                </p>
              ) : (
                visiblePlugins.map((plugin) => {
                  const properties =
                    plugin.manifest.route_option_schema?.properties ?? {};
                  const propEntries = Object.entries(properties) as Array<
                    [string, PluginRouteOptionPropertySchema]
                  >;
                  const instanceSelectEntries = propEntries.filter(
                    ([propKey, schema]) =>
                      propKey === "provider_id" ||
                      schema.source === "plugin_instances",
                  );
                  const strictModeEntry = propEntries.find(
                    ([propKey, schema]) =>
                      propKey === "strict_mode" && schema.type === "boolean",
                  );
                  const remainingSchema = buildRemainingRouteOptionSchema(
                    plugin.manifest.route_option_schema,
                  );
                  const hasAnyOption =
                    instanceSelectEntries.length > 0 ||
                    strictModeEntry !== undefined ||
                    remainingSchema !== null;
                  const currentCfg = pluginOptions[plugin.id] ?? {};
                  const isDynamicProcessor = plugin.id !== "link-rewrite";
                  const isEnabledOnRoute =
                    cleanedPluginOptions[plugin.id] !== undefined;
                  const enabledIdx = enabledPluginIds.indexOf(plugin.id);

                  return (
                    <div
                      key={plugin.id}
                      className="space-y-2.5 rounded-lg border border-zinc-200/80 bg-zinc-50/50 p-3 dark:border-zinc-800 dark:bg-zinc-950/50"
                    >
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div className="flex items-center gap-2">
                          <PluginIcon
                            icon={plugin.manifest.icon}
                            className="h-3.5 w-3.5 text-zinc-600 dark:text-zinc-300"
                          />
                          <span className="text-xs font-semibold text-zinc-900 dark:text-zinc-100">
                            {plugin.manifest.name}
                          </span>
                          {!plugin.enabled && (
                            <Badge variant="warning">
                              {m.routes.editor.pluginsGloballyDisabled}
                            </Badge>
                          )}
                        </div>
                        <div className="flex items-center gap-2">
                          {isEnabledOnRoute && enabledPluginIds.length > 1 && (
                            <div className="flex items-center gap-1">
                              <Button
                                variant="ghost"
                                size="icon"
                                disabled={enabledIdx <= 0}
                                onClick={() => movePlugin(plugin.id, -1)}
                                title={m.routes.editor.pluginMoveUp}
                                aria-label={m.routes.editor.pluginMoveUp}
                                className="h-6 w-6"
                              >
                                <ArrowUp className="h-3.5 w-3.5" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="icon"
                                disabled={
                                  enabledIdx < 0 ||
                                  enabledIdx === enabledPluginIds.length - 1
                                }
                                onClick={() => movePlugin(plugin.id, 1)}
                                title={m.routes.editor.pluginMoveDown}
                                aria-label={m.routes.editor.pluginMoveDown}
                                className="h-6 w-6"
                              >
                                <ArrowDown className="h-3.5 w-3.5" />
                              </Button>
                            </div>
                          )}
                          {isDynamicProcessor && (
                            <Switch
                              id={`route-plugin-enable-${plugin.id}`}
                              checked={isEnabledOnRoute}
                              onCheckedChange={(checked) =>
                                toggleRoutePlugin(plugin.id, checked)
                              }
                              label={m.routes.editor.pluginEnableOnRoute}
                            />
                          )}
                        </div>
                      </div>

                      {(!isDynamicProcessor || isEnabledOnRoute) &&
                        (!hasAnyOption ? (
                          <p className="text-[11px] text-zinc-500 dark:text-zinc-400">
                            {m.routes.editor.pluginNoRouteOptionsHint}
                          </p>
                        ) : (
                          <div className="space-y-3">
                            {instanceSelectEntries.map(([propKey, schema]) => {
                              const fieldVal = currentCfg[propKey];
                              const fieldId = `route-plugin-${plugin.id}-${propKey}`;
                              const selectedId =
                                typeof fieldVal === "number" ? fieldVal : null;
                              const missingSelected =
                                selectedId !== null &&
                                !plugin.instances.some(
                                  (i) => i.id === selectedId,
                                );

                              return (
                                <div key={propKey}>
                                  <Label htmlFor={fieldId}>
                                    {schema.title || propKey}
                                  </Label>
                                  <Select
                                    id={fieldId}
                                    value={
                                      selectedId !== null
                                        ? String(selectedId)
                                        : ""
                                    }
                                    onChange={(e) => {
                                      const raw = e.target.value;
                                      updatePluginField(
                                        plugin.id,
                                        propKey,
                                        raw ? Number(raw) : null,
                                      );
                                    }}
                                    className="mt-1 h-8 text-xs"
                                  >
                                    {schema.nullable !== false && (
                                      <option value="">
                                        {m.common.disabled}
                                      </option>
                                    )}
                                    {missingSelected && selectedId !== null && (
                                      <option value={String(selectedId)}>
                                        {m.routes.editor.pluginsMissingProvider(
                                          selectedId,
                                        )}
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
                                  {plugin.instances.length === 0 && (
                                    <FieldHint>
                                      {m.routes.editor.pluginsNoProviders}
                                    </FieldHint>
                                  )}
                                </div>
                              );
                            })}

                            {strictModeEntry && (() => {
                              const [propKey, schema] = strictModeEntry;
                              const fieldVal = currentCfg[propKey];
                              const fieldId = `route-plugin-${plugin.id}-${propKey}`;
                              return (
                                <div key={propKey}>
                                  <Switch
                                    id={fieldId}
                                    checked={
                                      typeof fieldVal === "boolean"
                                        ? fieldVal
                                        : Boolean(schema.default)
                                    }
                                    onCheckedChange={(checked) =>
                                      updatePluginField(
                                        plugin.id,
                                        propKey,
                                        checked,
                                      )
                                    }
                                    label={schema.title || propKey}
                                    description={schema.description}
                                  />
                                </div>
                              );
                            })()}

                            {remainingSchema && (
                              <SchemaFormFields
                                idPrefix={`route-plugin-${plugin.id}`}
                                schema={remainingSchema}
                                values={
                                  pluginSchemaValues[plugin.id] ??
                                  initSchemaFieldValues(
                                    remainingSchema,
                                    currentCfg,
                                    plugin.manifest.allowed_hosts,
                                  )
                                }
                                allowedHosts={plugin.manifest.allowed_hosts}
                                onChange={(nextValues) => {
                                  setPluginSchemaValues((prev) => ({
                                    ...prev,
                                    [plugin.id]: nextValues,
                                  }));
                                  setFormError(null);
                                }}
                              />
                            )}
                          </div>
                        ))}
                    </div>
                  );
                })
              )}
            </div>
          )}
        </div>

        <div className="rounded-lg border border-zinc-200/80 bg-zinc-50/60 p-3.5 dark:border-zinc-800 dark:bg-zinc-950/60">
          <Switch
            id="route-enabled"
            checked={enabled}
            onCheckedChange={setEnabled}
            label={m.routes.editor.activeLabel}
            description={m.routes.editor.activeDesc}
          />
        </div>

        <FieldError message={formError} />
      </form>
    </Modal>
  );
}
