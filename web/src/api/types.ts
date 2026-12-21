/**
 * Canonical REST API Contract (`/api/v1`) for FeedCourier v0.3.5.
 *
 * Aligned 1-to-1 with `src/channels/mod.rs`, `src/api/dto.rs`, `src/plugins/mod.rs`,
 * and `src/db/models.rs`:
 * - `ChannelAccountCreate` deserializes directly into `crate::channels::ChannelConfig`
 * - `ChannelAccountView` matches `ChannelConfig::redacted_view()`
 * - `DestinationConfigCreate` deserializes directly into `crate::channels::DestinationConfig`
 * - `DestinationConfigView` matches `DestinationConfig::view()`
 * - `ChannelCapabilities` matches `crate::channels::TelegramCapabilities`
 * - `RouteOptions` matches `crate::channels::RouteOptions`
 * - `DeliveryCheckpoint` matches `crate::channels::DeliveryCheckpoint`
 * - Timestamps are ISO 8601 / RFC 3339 UTC strings (`unix_to_rfc3339`), with UI helpers
 *   also accepting Unix epoch seconds (`number`) defensively.
 */

// ---------------------------------------------------------------------------
// Common & Error Envelope
// ---------------------------------------------------------------------------

/** Route reference returned inside 409 Conflict responses when deleting a referenced resource. */
export interface RouteReferenceDto {
  id: number;
  name: string;
}

/** Channel reference returned inside 409 Conflict responses when deleting a referenced plugin. */
export interface ChannelReferenceDto {
  id: number;
  name: string;
}

/** Standard JSON error body returned by Axum `AppError` on non-2xx responses. */
export interface ApiErrorBody {
  error: string;
  code?: string;
  message?: string;
  referencing_routes?: RouteReferenceDto[];
  referencing_channels?: ChannelReferenceDto[];
}

export interface ActionAckResponse {
  ok: boolean;
}

// ---------------------------------------------------------------------------
// 1. Auth & Compliance Metadata (`/api/v1/auth/*`)
// ---------------------------------------------------------------------------

export const DEFAULT_REPO_URL = "https://github.com/ElleryHe/FeedCourier";
export const DEFAULT_LICENSE = "AGPL-3.0";
export const DEFAULT_VERSION = "0.3.5";

/** `GET /api/v1/auth/status` */
export interface AuthStatusResponse {
  /** True when no admin password hash exists yet (neither `ADMIN_PASSWORD` env nor DB). */
  setup_required: boolean;
  /** True when the current HttpOnly session cookie is valid. */
  authenticated: boolean;
  /** Build version (e.g. `"0.3.5"`). */
  version: string;
  /** Source repository URL (AGPLv3 Section 13 compliance). */
  repo_url: string;
  /** License identifier (`"AGPL-3.0"`). */
  license: string;
}

/** `POST /api/v1/auth/setup` & `POST /api/v1/auth/login` */
export interface AuthPasswordRequest {
  /** Admin username (setup defaults to `"Courier"` on the server when omitted). */
  username?: string;
  password: string;
}

/** `POST /api/v1/auth/login` */
export interface AuthLoginRequest {
  username: string;
  password: string;
}

/** `POST /api/v1/auth/login` response (2FA aware). */
export interface AuthLoginResponse {
  ok: boolean;
  /** True when the credentials were valid but a TOTP / recovery code is still required. */
  mfa_required: boolean;
  /** Short-lived (5 min) challenge token for `POST /auth/login/2fa`. */
  mfa_token?: string;
}

/** `POST /api/v1/auth/login/2fa` */
export interface AuthLogin2faRequest {
  mfa_token: string;
  /** 6-digit TOTP or recovery code (`XXXX-XXXX-XXXX`). */
  code: string;
}

// ---------------------------------------------------------------------------
// 1b. Account & Security (`/api/v1/account*`)
// ---------------------------------------------------------------------------

export interface AccountDto {
  username: string;
  /** True when `ADMIN_USERNAME` env overrides the stored username at every restart. */
  username_env_managed: boolean;
  totp_enabled: boolean;
  recovery_codes_remaining: number;
}

/** `PATCH /api/v1/account` */
export interface UpdateAccountRequest {
  current_password: string;
  new_username?: string;
  new_password?: string;
  /** TOTP / recovery code; required when changing the password with 2FA enabled. */
  code?: string;
}

/** `POST /api/v1/account/2fa/setup` */
export interface TotpSetupRequest {
  current_password: string;
}

export interface TotpSetupResponse {
  /** Base32 secret for manual entry. */
  secret: string;
  otpauth_url: string;
  /** Inline `<svg>` markup rendered by the backend. */
  qr_svg: string;
}

/** `POST /api/v1/account/2fa/enable` */
export interface TotpEnableRequest {
  code: string;
}

export interface RecoveryCodesResponse {
  /** Shown ONCE. */
  recovery_codes: string[];
}

/** `POST /api/v1/account/2fa/disable` */
export interface TotpDisableRequest {
  current_password: string;
  code: string;
}

/** `POST /api/v1/account/2fa/recovery-codes` */
export interface RegenerateRecoveryCodesRequest {
  current_password: string;
}

// ---------------------------------------------------------------------------
// 2. Overview & Maintenance (`/api/v1/overview`, `/api/v1/maintenance/*`)
// ---------------------------------------------------------------------------

export type FeedHealthStatus = "active" | "backoff" | "circuit_open" | "paused";

export type ChannelKind = "smtp" | "telegram" | "notion" | "plugin";

export type TaskStatus =
  | "queued"
  | "delivering"
  | "delivered"
  | "retrying"
  | "deferred"
  | "dead_letter"
  | "ignored";

export interface FeedHealthCounts {
  active: number;
  backoff: number;
  circuit_open: number;
  paused: number;
}

export interface EntryCounts {
  /** Total permanent SHA-256 dedup fingerprints stored in `entries`. */
  total_fingerprints: number;
  /** Entries whose transient HTML/media payload has NOT yet been purged by GC. */
  active_payloads: number;
}

export interface TaskStatusCounts {
  queued: number;
  delivering: number;
  retrying: number;
  deferred: number;
  dead_letter: number;
  ignored?: number;
  delivered: number;
}

export interface ChannelCooldownSummary {
  channel_id: number;
  channel_name: string;
  kind: ChannelKind;
  /** ISO 8601 UTC timestamp when rate-limit / downstream cooldown expires. */
  cooldown_until: string;
}

/** `GET /api/v1/overview` */
export interface OverviewResponse {
  feeds: FeedHealthCounts;
  entries: EntryCounts;
  tasks: TaskStatusCounts;
  active_cooldowns: ChannelCooldownSummary[];
}

/** `POST /api/v1/maintenance/gc` */
export interface GcResponse {
  purged_entries: number;
}

// Note: `GET /api/v1/maintenance/backup` streams binary `application/octet-stream`
// produced via SQLite `VACUUM INTO`.

// ---------------------------------------------------------------------------
// 3. Feeds & OPML (`/api/v1/feeds*`)
// ---------------------------------------------------------------------------

export interface FeedDto {
  id: number;
  url: string;
  title: string;
  site_url: string | null;
  favicon_url: string | null;
  tags: string[];
  poll_interval_secs: number;
  fetch_full_content: boolean;
  use_proxy: boolean;
  silent_init: boolean;
  health_status: FeedHealthStatus;
  consecutive_failures: number;
  next_poll_at: string | null;
  last_error: string | null;
  created_at: string;
  updated_at: string;
}

/** `POST /api/v1/feeds` */
export interface CreateFeedRequest {
  url: string;
  title?: string | null;
  tags?: string[];
  poll_interval_secs?: number;
  fetch_full_content?: boolean;
  use_proxy?: boolean;
  silent_init?: boolean;
  /**
   * Optional convenience flag (`feedcourier.md` §四.2): when `silent_init` is true,
   * still enqueue the single newest entry to verify end-to-end delivery.
   */
  push_latest_one?: boolean;
}

/** `PATCH /api/v1/feeds/:id` */
export interface UpdateFeedRequest {
  url?: string;
  title?: string | null;
  tags?: string[];
  poll_interval_secs?: number;
  fetch_full_content?: boolean;
  use_proxy?: boolean;
  silent_init?: boolean;
  /** Allows pausing (`"paused"`) or resuming (`"active"`) polling. */
  health_status?: "active" | "paused";
}

/** `POST /api/v1/feeds/:id/poll` (resets circuit breaker & polls immediately) */
export interface PollFeedResponse {
  feed: FeedDto;
  new_entries: number;
  enqueued_tasks: number;
  not_modified: boolean;
}

/** Reusable content filter rule set (shared by Feed Preview and Routes). */
export interface ContentFilterRules {
  include_keywords: string[];
  exclude_keywords: string[];
  include_regex: string | null;
  exclude_regex: string | null;
}

/** `POST /api/v1/feeds/preview` */
export interface FeedPreviewRequest {
  url: string;
  fetch_full_content: boolean;
  use_proxy: boolean;
  filter?: ContentFilterRules;
}

export interface FeedPreviewItem {
  fingerprint_sha256: string;
  title: string;
  canonical_url: string | null;
  author: string | null;
  published_at: string | null;
  first_sentence: string | null;
  summary_text: string | null;
  content_html_preview: string | null;
  media_urls: string[];
  full_content_extracted: boolean;
  matched_filter: boolean;
  filter_reason: string | null;
}

/** `POST /api/v1/feeds/:id/clear-cache` */
export interface ClearFeedCacheRequest {
  /** Default `true`: re-fetch and enqueue the full backlog immediately. */
  poll_now?: boolean;
}

export interface ClearFeedCacheResponse {
  deleted_entries: number;
  poll: PollFeedResponse | null;
  poll_error?: string;
}

/** Debug-push route option overrides (`POST /api/v1/feeds/preview/push`). */
export interface DebugPushOptions {
  telegram_mode?: TelegramDeliveryMode;
  link_preview?: boolean;
  show_read_original?: boolean;
  locale?: SystemLocale;
  timezone?: string | null;
  plugins?: Record<string, Record<string, unknown> | null>;
}

/** `POST /api/v1/feeds/preview/push` (stateless debug push). */
export interface FeedPreviewPushRequest {
  url: string;
  feed_id?: number;
  /** Omit to push the latest item. */
  fingerprint_sha256?: string;
  fetch_full_content?: boolean;
  use_proxy?: boolean;
  destination_id: number;
  channel_id?: number;
  options?: DebugPushOptions;
}

export interface FeedPreviewPushResponse {
  ok: boolean;
  message: string;
  entry_title: string;
  entry_url: string | null;
}

export interface FeedPreviewResponse {
  feed_title: string | null;
  site_url: string | null;
  favicon_url: string | null;
  items: FeedPreviewItem[];
}

/** `POST /api/v1/feeds/opml/import` */
export interface OpmlImportRequest {
  opml_xml: string;
  silent_init: boolean;
}

export interface OpmlImportResponse {
  imported_count: number;
  skipped_existing_count: number;
  feeds: FeedDto[];
}

// Note: `GET /api/v1/feeds/opml/export` returns OPML 2.0 XML (`application/xml`).

// ---------------------------------------------------------------------------
// 4. Trusted Channels (Accounts) & Destinations (`/api/v1/channels*`, `/api/v1/destinations*`)
// ---------------------------------------------------------------------------

/** Matches `crate::channels::SmtpSecurity` (`#[serde(rename_all = "snake_case")]`). */
export type SmtpSecurity = "start_tls" | "tls" | "plain";

/**
 * Standard 8-column Notion data source mapping (`crate::channels::NotionColumnMapping`).
 * `title` and `fc_id` are strictly required; optional columns may be `null` to skip.
 */
export interface NotionColumnMapping {
  /** Required (`title`): article title (standard name: `"Title"`). */
  title: string;
  /** Required (`rich_text`): SHA-256 fingerprint for idempotency reconciliation (standard name: `"FC-ID"`). */
  fc_id: string;
  /** Optional (`url`): canonical article link (standard name: `"Link"`). */
  link: string | null;
  /** Optional (`url`): shortened article link written by Link Rewrite plugin (standard name: `"Short URL"`). */
  short_url?: string | null;
  /** Optional (`select`): feed source title (standard name: `"Source"`). */
  source: string | null;
  /** Optional (`date`): published timestamp (standard name: `"Published"`). */
  published: string | null;
  /** Optional (`select`): `"UnRead"` / `"Read"` status (standard name: `"State"`). */
  state: string | null;
  /** Optional (`multi_select`): synced feed tags (standard name: `"Tag"`). */
  tag: string | null;
}

export const DEFAULT_NOTION_COLUMN_MAPPING: NotionColumnMapping = {
  title: "Title",
  fc_id: "FC-ID",
  link: "Link",
  short_url: null,
  source: "Source",
  published: "Published",
  state: "State",
  tag: "Tag",
};

/**
 * Masked, secret-safe account-level channel view returned on `GET /api/v1/channels`.
 * Matches `crate::channels::ChannelConfig::redacted_view()` 1-to-1.
 * Raw secrets (`password`, `bot_token`, `integration_secret`) are NEVER returned.
 */
export type ChannelAccountView =
  | {
      kind: "smtp";
      host: string;
      port: number;
      username: string | null;
      has_password: boolean;
      security: SmtpSecurity;
      from_address: string;
      sender_identity?: string | null;
    }
  | {
      kind: "telegram";
      /** Masked hint from `mask_secret(&cfg.bot_token)`, e.g. `"1234••••wxyz"`. */
      bot_token_hint: string;
      api_base_url: string | null;
    }
  | {
      kind: "notion";
      /** Masked hint from `mask_secret(&cfg.integration_secret)`, e.g. `"ntn_••••abcd"`. */
      secret_hint: string;
    }
  | {
      kind: "plugin";
      plugin_id: string;
      config: Record<string, unknown>;
    };

/**
 * Create payload for account-level channel credentials (`POST /api/v1/channels`).
 * Deserializes directly into `crate::channels::ChannelConfig`.
 */
export type ChannelAccountCreate =
  | {
      kind: "smtp";
      host: string;
      port: number;
      username?: string | null;
      password?: string | null;
      security: SmtpSecurity;
      from_address: string;
      sender_identity?: string | null;
    }
  | {
      kind: "telegram";
      bot_token: string;
      api_base_url?: string | null;
    }
  | {
      kind: "notion";
      integration_secret: string;
    }
  | {
      kind: "plugin";
      plugin_id: string;
      config: Record<string, unknown>;
    };

/**
 * Secret-preserving account-level patch payload (`PATCH /api/v1/channels/:id`).
 * Secret fields (`password`, `bot_token`, `integration_secret`) are optional:
 * - Omit (`undefined`) to preserve the stored encrypted secret.
 * - For SMTP, pass explicit `null` for `password` to clear the stored password.
 */
export type ChannelAccountPatch =
  | {
      kind: "smtp";
      host?: string;
      port?: number;
      username?: string | null;
      /** Omit to keep existing SMTP password; pass explicit `null` to clear it. */
      password?: string | null;
      security?: SmtpSecurity;
      from_address?: string;
      sender_identity?: string | null;
    }
  | {
      kind: "telegram";
      /** Omit or pass `null` to keep existing Bot token. */
      bot_token?: string | null;
      api_base_url?: string | null;
    }
  | {
      kind: "notion";
      /** Omit or pass `null` to keep existing Notion integration secret. */
      integration_secret?: string | null;
    }
  | {
      kind: "plugin";
      config?: Record<string, unknown>;
    };

/**
 * Destination target view returned inside `ChannelDto.destinations` and destination endpoints.
 * Matches `crate::channels::DestinationConfig::view()` 1-to-1.
 */
export type DestinationConfigView =
  | {
      kind: "smtp";
      to_addresses: string[];
      reply_to: string | null;
    }
  | {
      kind: "telegram";
      chat_id: string;
      message_thread_id: number | null;
    }
  | {
      kind: "notion";
      data_source_id: string;
      database_id: string | null;
      parent_page_id: string | null;
      column_mapping: NotionColumnMapping;
    }
  | {
      kind: "plugin";
      config: Record<string, unknown>;
    };

/**
 * Destination target creation payload (`POST /api/v1/channels/:id/destinations` or
 * `CreateChannelRequest.initial_destination`).
 * Deserializes directly into `crate::channels::DestinationConfig`.
 */
export type DestinationConfigCreate =
  | {
      kind: "smtp";
      to_addresses: string[];
      reply_to?: string | null;
    }
  | {
      kind: "telegram";
      chat_id: string;
      message_thread_id?: number | null;
    }
  | {
      kind: "notion";
      data_source_id: string;
      database_id?: string | null;
      parent_page_id?: string | null;
      column_mapping: NotionColumnMapping;
    }
  | {
      kind: "plugin";
      config: Record<string, unknown>;
    };

/** Partial destination patch (`PATCH /api/v1/destinations/:id`). */
export type DestinationPatch =
  | {
      kind: "smtp";
      to_addresses?: string[];
      reply_to?: string | null;
    }
  | {
      kind: "telegram";
      chat_id?: string;
      message_thread_id?: number | null;
    }
  | {
      kind: "notion";
      data_source_id?: string;
      database_id?: string | null;
      parent_page_id?: string | null;
      column_mapping?: NotionColumnMapping;
    }
  | {
      kind: "plugin";
      config?: Record<string, unknown>;
    };

export type SmtpRecipientStatus =
  | "unverified"
  | "pending"
  | "verified"
  | "unsubscribed"
  | "bounced";

export interface SmtpRecipientSummary {
  total: number;
  verified: number;
  pending: number;
  unverified: number;
  unsubscribed: number;
  bounced: number;
}

export interface SmtpRecipientDto {
  id: number;
  destination_id: number;
  email: string;
  status: SmtpRecipientStatus;
  code_expires_at: string | null;
  code_attempts: number;
  last_code_sent_at: string | null;
  consent_method: string | null;
  consented_at: string | null;
  revoked_method: string | null;
  revoked_at: string | null;
  bounce_diagnostic: string | null;
  created_at: string;
  updated_at: string;
}

export interface SendVerificationResponse {
  ok: boolean;
  message: string;
  recipient: SmtpRecipientDto;
}

export interface ChannelDestinationDto {
  id: number;
  channel_id: number;
  name: string;
  kind: ChannelKind;
  config: DestinationConfigView;
  enabled: boolean;
  auto_paused?: boolean;
  smtp_summary?: SmtpRecipientSummary;
  created_at: string;
  updated_at: string;
}

/** `POST /api/v1/channels/:id/destinations` & `CreateChannelRequest.initial_destination` */
export interface CreateDestinationRequest {
  /** Optional label; auto-derived from Telegram `getChat`, SMTP first recipient, or Notion database title when omitted or blank. */
  name?: string;
  config: DestinationConfigCreate;
  enabled?: boolean;
}

/** `PATCH /api/v1/destinations/:id` */
export interface UpdateDestinationRequest {
  name?: string;
  config?: DestinationPatch;
  enabled?: boolean;
}

/** Matches `crate::channels::TelegramCapabilities` stored in `channels.capabilities_json`. */
export interface ChannelCapabilities {
  supports_rich_message?: boolean;
  supports_local_large_files?: boolean | null;
  bot_api_version?: string | null;
  bot_username?: string | null;
  bot_first_name?: string | null;
  probed_at?: number | string | null;
  /** Populated when target Bot API lacks `sendRichMessage` and falls back to Compact Card. */
  fallback_reason?: string | null;
}

export interface ChannelDto {
  id: number;
  name: string;
  kind: ChannelKind;
  config: ChannelAccountView;
  capabilities: ChannelCapabilities;
  min_interval_secs: number;
  jitter_max_secs: number;
  hourly_quota: number | null;
  daily_quota: number | null;
  use_proxy: boolean;
  cooldown_until: string | null;
  enabled: boolean;
  destinations: ChannelDestinationDto[];
  created_at: string;
  updated_at: string;
}

/** `POST /api/v1/channels` */
export interface CreateChannelRequest {
  /** Optional account display name; auto-derived from Telegram `getMe`, SMTP `from_address`, or Notion `/v1/users/me` when omitted or blank. */
  name?: string;
  kind: ChannelKind;
  config: ChannelAccountCreate;
  /** Optional first destination created alongside the account. */
  initial_destination?: CreateDestinationRequest;
  min_interval_secs: number;
  jitter_max_secs: number;
  hourly_quota: number | null;
  daily_quota: number | null;
  use_proxy: boolean;
  enabled: boolean;
}

/** `PATCH /api/v1/channels/:id` */
export interface UpdateChannelRequest {
  name?: string;
  config?: ChannelAccountPatch;
  min_interval_secs?: number;
  jitter_max_secs?: number;
  hourly_quota?: number | null;
  daily_quota?: number | null;
  use_proxy?: boolean;
  enabled?: boolean;
}

/** `POST /api/v1/channels/:id/test` request body (optional). */
export interface TestChannelRequest {
  locale?: SystemLocale;
  destination_id?: number;
}

/** `POST /api/v1/destinations/:id/test` request body (optional). */
export interface TestDestinationRequest {
  locale?: SystemLocale;
}

/** `POST /api/v1/channels/:id/test` & `POST /api/v1/destinations/:id/test` */
export interface TestChannelResponse {
  ok: boolean;
  message: string;
  capabilities?: ChannelCapabilities;
}

/**
 * `POST /api/v1/channels/notion/init-db`
 * Auto-creates standard 7-column Notion database under `initial_data_source.properties`
 * (`Notion-Version: 2026-03-11`).
 * Accepts either `secret` or `channel_id` (to reuse an existing Notion account's secret & proxy).
 */
export interface NotionInitDbRequest {
  secret?: string;
  parent_page_id: string;
  title?: string;
  use_proxy: boolean;
  channel_id?: number;
}

export interface NotionInitDbResponse {
  database_id: string;
  data_source_id: string;
  database_url?: string | null;
  column_mapping: NotionColumnMapping;
}

export type NotionStandardFieldKey =
  | "title"
  | "fc_id"
  | "link"
  | "short_url"
  | "source"
  | "published"
  | "state"
  | "tag";

export type NotionColumnCheckStatus = "matched" | "mismatched" | "missing";

export interface NotionPropertySummary {
  name: string;
  property_type: string;
}

export interface NotionColumnCheckItem {
  field: NotionStandardFieldKey;
  /** Standard column name (`"Title"`, `"FC-ID"`, `"Link"`, `"Source"`, `"Published"`, `"State"`, `"Tag"`). */
  standard_name: string;
  /** Expected Notion property type (`"title"`, `"rich_text"`, `"url"`, `"select"`, `"date"`, `"multi_select"`). */
  expected_type: string;
  /** Actual Notion property type found on same-named column, or `null` if missing. */
  actual_type: string | null;
  /** True strictly for `"title"` and `"fc_id"`. */
  required: boolean;
  status: NotionColumnCheckStatus;
  /** Currently matched/mapped property name on the data source, or `null` if unmapped/missing. */
  mapped_property: string | null;
}

/**
 * `POST /api/v1/channels/notion/inspect-schema`
 * Inspects an existing Notion `data_source_id` (or database ID/URL), previews matched,
 * mismatched, and missing columns (`Title` & `FC-ID` required), and optionally patches
 * missing columns onto the Notion data source when `patch_missing: true`.
 */
export interface NotionInspectSchemaRequest {
  /** Integration secret (optional when `channel_id` is supplied to reuse stored secret). */
  secret?: string;
  data_source_or_db_id: string;
  patch_missing?: boolean;
  use_proxy: boolean;
  channel_id?: number;
}

export interface NotionInspectSchemaResponse {
  data_source_id: string;
  database_id: string | null;
  title: string | null;
  columns: NotionColumnCheckItem[];
  available_properties: NotionPropertySummary[];
  suggested_mapping: NotionColumnMapping;
  patched_columns: string[];
  /** True when required fields (`title` and `fc_id`) have valid mapped columns. */
  ready: boolean;
}

// ---------------------------------------------------------------------------
// 5. Routes (`/api/v1/routes*`)
// ---------------------------------------------------------------------------

/** Matches `crate::channels::TelegramDeliveryMode`. */
export type TelegramDeliveryMode =
  | "rich_message"
  | "compact_card"
  | "media_mode";

/** Matches `crate::channels::RouteOptions` (`routes.options_json`). */
export interface RouteOptions {
  /** Telegram presentation mode (default: `"rich_message"`). */
  telegram_mode?: TelegramDeliveryMode;
  /** Toggle `LinkPreviewOptions` when `telegram_mode === "compact_card"` (default: `true`). */
  link_preview?: boolean;
  /** Toggle Telegram "Read original" button (Rich/Compact) or trailing Link line (Media). Defaults to `true`. */
  show_read_original?: boolean;
  /** Delivery language of this route. Legacy routes inherit `settings.locale`. */
  locale?: SystemLocale;
  /** Optional per-route IANA timezone; `null`/omitted inherits the system timezone. */
  timezone?: string | null;
  /** Daily windows (route or system timezone). `end < start` wraps midnight; `start == end` = whole day; empty = always. */
  active_windows?: ActiveWindow[];
  /** 1=Mon..7=Sun; empty = every day. */
  active_weekdays?: number[];
  /** Per-plugin route options keyed by plugin ID (e.g. `{"link-rewrite": {"provider_id": 3}}`). */
  plugins?: Record<string, Record<string, unknown> | null>;
  /** Explicit execution order for `on_render` processor plugins on this route. */
  plugin_order?: string[];
}

export interface ActiveWindow {
  /** `HH:MM` */
  start: string;
  /** `HH:MM` */
  end: string;
}

export interface RouteDto {
  id: number;
  name: string;
  feed_ids: number[];
  match_tags: string[];
  channel_id: number;
  destination_id: number;
  include_keywords: string[];
  exclude_keywords: string[];
  include_regex: string | null;
  exclude_regex: string | null;
  options: RouteOptions;
  enabled: boolean;
  created_at: string;
  updated_at: string;
}

/** `POST /api/v1/routes` */
export interface CreateRouteRequest {
  name: string;
  feed_ids: number[];
  match_tags: string[];
  destination_id: number;
  channel_id?: number;
  include_keywords: string[];
  exclude_keywords: string[];
  include_regex: string | null;
  exclude_regex: string | null;
  options: RouteOptions;
  enabled: boolean;
}

/** `PATCH /api/v1/routes/:id` */
export interface UpdateRouteRequest {
  name?: string;
  feed_ids?: number[];
  match_tags?: string[];
  destination_id?: number;
  channel_id?: number;
  include_keywords?: string[];
  exclude_keywords?: string[];
  include_regex?: string | null;
  exclude_regex?: string | null;
  options?: RouteOptions;
  enabled?: boolean;
}

// ---------------------------------------------------------------------------
// 6. Outbox & Dead-Letter Tasks (`/api/v1/tasks*`)
// ---------------------------------------------------------------------------

/**
 * Matches `crate::channels::DeliveryCheckpoint` (`#[serde(tag = "kind", rename_all = "snake_case")]`)
 * persisted in `delivery_tasks.checkpoint_json`.
 */
export type DeliveryCheckpoint =
  | {
      kind: "smtp";
      message_id: string;
      sent_recipients?: string[];
    }
  | {
      kind: "telegram";
      next_batch_offset: number;
      sent_message_ids: number[];
      degraded_to_compact: boolean;
    }
  | {
      kind: "notion";
      create_initiated: boolean;
      async_task_id: string | null;
      page_id: string | null;
    }
  | {
      kind: "plugin";
      state: unknown;
    };

/** Enriched outbox task DTO (mirrors `crate::db::models::DeliveryTaskDetail`). */
export interface DeliveryTaskDto {
  id: number;
  route_id: number;
  route_name: string;
  channel_id: number;
  channel_name: string;
  channel_kind: ChannelKind;
  destination_id: number;
  destination_name: string;
  entry_id: number;
  /** May be `null` for untitled RSS items or after entry payload GC. */
  entry_title: string | null;
  /** Short collapsed text snippet (from `first_sentence` / `summary_text`) for untitled items. */
  entry_summary?: string | null;
  entry_url: string | null;
  /** `true` only when `entries.payload_purged_at IS NOT NULL`. */
  payload_purged?: boolean;
  feed_id?: number;
  feed_title?: string | null;
  status: TaskStatus;
  attempt_count: number;
  lease_until: string | null;
  checkpoint: DeliveryCheckpoint | null;
  next_attempt_at: string | null;
  last_status_code: number | null;
  diagnostic_log: string | null;
  has_warnings?: boolean;
  completed_at: string | null;
  created_at: string;
}

export interface ListTasksParams {
  status?: TaskStatus;
  limit?: number;
}

/** `POST /api/v1/tasks/retry` */
export interface RetryTasksRequest {
  task_ids?: number[];
  all_dead_letter?: boolean;
}

export interface RetryTasksResponse {
  requeued_count: number;
}

/** Media attachment extracted for an RSS/Atom/JSON Feed entry. */
export interface MediaAttachmentDto {
  url: string;
  mime_type: string | null;
  kind: "image" | "video" | "audio" | "document";
  length_bytes: number | null;
  caption: string | null;
  poster_url?: string | null;
}

/** `GET /api/v1/tasks/:id/entry` */
export interface TaskEntryInspectorDto {
  task_id: number;
  task_status: TaskStatus;
  entry_id: number;
  feed_id: number;
  feed_title: string;
  feed_url: string;
  feed_site_url: string | null;
  fingerprint_sha256: string;
  published_at: string | null;
  discovered_at: string;
  payload_purged: boolean;
  payload_purged_at: string | null;
  title: string | null;
  canonical_url: string | null;
  author: string | null;
  summary_text: string | null;
  first_sentence: string | null;
  content_html: string | null;
  media: MediaAttachmentDto[];
}

/** `POST /api/v1/tasks/ignore` */
export interface IgnoreTasksRequest {
  task_ids?: number[];
  all_dead_letter?: boolean;
}

export interface IgnoreTasksResponse {
  ignored_count: number;
}

/** `POST /api/v1/tasks/delete` */
export interface DeleteTasksRequest {
  task_ids?: number[];
  all_dead_letter?: boolean;
  include_ignored?: boolean;
}

export interface DeleteTasksResponse {
  deleted_count: number;
}

/** `GET/PUT /api/v1/tasks/queue` */
export interface QueueStateDto {
  paused: boolean;
  /** RFC 3339 auto-resume time, or `null` for an indefinite pause. */
  resume_at: string | null;
}

export type UpdateQueueRequest =
  | { action: "pause"; resume_in_secs?: number; resume_at?: string }
  | { action: "resume" };

// ---------------------------------------------------------------------------
// 7. System Settings & MCP Tokens (`/api/v1/settings`, `/api/v1/mcp-tokens*`)
// ---------------------------------------------------------------------------

export type SystemLocale = "en" | "zh-CN";

/** `GET /api/v1/settings` & `PUT /api/v1/settings` */
export interface SystemSettingsDto {
  /** Global HTTP / SOCKS5 proxy URL (e.g. `"socks5h://127.0.0.1:1080"`), or `null` when unset. */
  outbound_proxy_url: string | null;
  /** CIDR ranges (e.g. `"10.0.0.0/8"`) or internal hostnames (e.g. `"rsshub.internal"`) allowed past SSRF private-IP block. */
  ssrf_allowlist: string[];
  /** IANA timezone used as default for route active windows and delivery timestamps (e.g. `"Asia/Shanghai"`). */
  timezone: string;
  /** LEGACY fallback delivery language for routes without `options.locale`. Never written by the WebUI. */
  locale?: SystemLocale | null;
  /** Optional public base URL (`PUBLIC_URL`) for RFC 8058 unsubscribe and verification links. */
  public_url: string | null;
  /** True when `PUBLIC_URL` is set via environment variable and locked from WebUI edits. */
  public_url_env_managed: boolean;
}

/** Any subset; network fields are applied only when at least one is present. */
export interface UpdateSystemSettingsRequest {
  timezone?: string;
  outbound_proxy_url?: string | null;
  ssrf_allowlist?: string[];
  public_url?: string | null;
}

// ---------------------------------------------------------------------------
// 8. Plugins & Marketplace (`/api/v1/plugins*`)
// ---------------------------------------------------------------------------

export type HookKind = "on_render" | "on_ingest" | "on_delivered";

export type PluginPermission = "network";

export type PluginKind = "processor" | "channel";

export type PluginRuntime = "builtin" | "js";

export type PluginSource = "builtin" | "market" | "custom";

export interface PluginRouteOptionPropertySchema {
  type?: "select" | "boolean" | "string" | "number" | "integer" | "array" | string;
  title?: string;
  description?: string;
  source?: "plugin_instances" | string;
  nullable?: boolean;
  enum?: Array<string | number>;
  format?: string;
  default?: unknown;
  placeholder?: string;
  items?: { type?: string };
  "x-secret"?: boolean;
}

export interface PluginRouteOptionSchema {
  type?: string;
  required?: string[];
  properties?: Record<string, PluginRouteOptionPropertySchema>;
}

export interface PluginManifestDto {
  id: string;
  name: string;
  version: string;
  api_version: string;
  kind: PluginKind;
  runtime: PluginRuntime;
  min_core?: string | null;
  category: string;
  icon: string;
  description: string;
  description_i18n?: Record<string, string>;
  homepage: string;
  hooks: HookKind[];
  permissions: PluginPermission[];
  allowed_hosts?: string[];
  instance_schema: Record<string, unknown>;
  route_option_schema: PluginRouteOptionSchema;
  account_schema?: Record<string, unknown>;
  destination_schema?: Record<string, unknown>;
  capabilities?: Record<string, unknown>;
}

/** Alias retained for readability across WebUI modules. */
export type PluginManifest = PluginManifestDto;

export type YourlsAuthMode = "signature" | "timed_signature" | "password";

export interface YourlsProviderConfigView {
  api_url: string;
  auth_mode: YourlsAuthMode;
  has_signature: boolean;
  signature_hint?: string | null;
  username?: string | null;
  has_password: boolean;
  exclude_domains: string[];
  strict_mode: boolean;
  pass_title: boolean;
  use_proxy: boolean;
}

export interface PluginInstanceDto {
  id: number;
  plugin_id: string;
  name: string;
  config: Record<string, unknown>;
  enabled: boolean;
  cache_entries: number;
  created_at: string;
  updated_at: string;
}

export interface PluginDto {
  id: string;
  source: PluginSource;
  kind: PluginKind;
  runtime: PluginRuntime;
  script_sha256?: string | null;
  allowed_hosts: string[];
  compatible: boolean;
  compatibility_reason?: string | null;
  manifest: PluginManifestDto;
  enabled: boolean;
  disabled_reason?: string | null;
  installed_version: string;
  settings: Record<string, unknown>;
  instance_count: number;
  instances: PluginInstanceDto[];
  updated_at: string;
}

export interface InstallMarketPluginRequest {
  plugin_id: string;
  version?: string;
  enabled?: boolean;
  dry_run?: boolean;
  replace_custom?: boolean;
}

export interface UploadJsPluginRequest {
  script_js: string;
  enabled?: boolean;
  dry_run?: boolean;
  allow_overwrite?: boolean;
}

export interface JsPluginPreviewResponse {
  source: "market" | "custom";
  manifest: PluginManifestDto;
  script_sha256: string;
  allowed_hosts: string[];
  compatible: boolean;
  compatibility_reason?: string | null;
  already_installed: boolean;
  installed_version?: string | null;
  installed_source?: string | null;
  changelog?: string | null;
}

export interface PluginSourceResponse {
  id: string;
  source: PluginSource;
  version: string;
  script_sha256: string;
  script_js: string;
}

export interface UpdatePluginRequest {
  enabled?: boolean;
  settings?: Record<string, unknown>;
}

export interface CreatePluginInstanceRequest {
  name: string;
  config: Record<string, unknown>;
  enabled?: boolean;
}

export interface UpdatePluginInstanceRequest {
  name?: string;
  config?: Record<string, unknown>;
  enabled?: boolean;
}

export interface TestPluginInstanceResponse {
  ok: boolean;
  message: string;
}

export interface ClearPluginCacheResponse {
  cleared_entries: number;
}

export interface MarketPluginVersionDto {
  version: string;
  min_core?: string | null;
  path: string;
  sha256: string;
  changelog_path?: string | null;
  changelog?: string | null;
}

export interface MarketPluginItemDto {
  id: string;
  name: string;
  version: string;
  api_version: string;
  kind: "builtin" | "processor" | "channel" | "external" | "coming_soon" | string;
  runtime?: PluginRuntime | string | null;
  min_core: string | null;
  category: string;
  icon: string;
  description: string;
  description_i18n?: Record<string, string>;
  homepage: string | null;
  repository: string | null;
  hooks: string[];
  permissions: string[];
  allowed_hosts: string[];
  latest?: string | null;
  versions: MarketPluginVersionDto[];
  compatible: boolean;
  compatibility_reason?: string | null;
  installed: boolean;
  installed_version?: string | null;
  update_available: boolean;
  enabled: boolean;
}

export interface MarketResponse {
  source: "remote" | "snapshot" | string;
  index_url: string;
  generated_at: string | null;
  plugins: MarketPluginItemDto[];
}

export type McpTokenScope = "readonly" | "admin";

export interface McpTokenDto {
  id: number;
  name: string;
  token_prefix: string;
  scope: McpTokenScope;
  last_used_at: string | null;
  created_at: string;
}

/** `POST /api/v1/mcp-tokens` */
export interface CreateMcpTokenRequest {
  name: string;
  scope: McpTokenScope;
}

export interface CreateMcpTokenResponse {
  token: McpTokenDto;
  /** Full plaintext Bearer token — returned ONLY ONCE upon creation. */
  plaintext_token: string;
  /** Ready-to-copy MCP client JSON snippet pointing at Streamable HTTP `/mcp`. */
  client_config_json: string;
}
