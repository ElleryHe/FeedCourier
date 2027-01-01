//! Background feed polling loop, lease-based outbox delivery worker (pacing + jitter + quotas),
//! and periodic payload GC / `PRAGMA optimize` maintenance loop (`feedcourier.md` Sections 三.3 & 四.3).

use std::collections::HashMap;
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::FutureExt;
use futures_util::stream::{self, StreamExt};
use reqwest::header::{ACCEPT, HeaderValue, USER_AGENT};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use url::Url;

use crate::channels::media_spool::{IN_MEMORY_SPOOL_THRESHOLD, default_media_spool_dir};
use crate::channels::notion::NotionSender;
use crate::channels::smtp::SmtpSender;
use crate::channels::telegram::{
    FetchedMedia, FetchedMediaPayload, MediaStreamFetcher, TelegramSender,
};
use crate::channels::{
    ChannelConfig, ChannelKind, ChannelSender, CheckpointSink, DeliveryCheckpoint, DeliveryContext,
    DeliveryOutcome, DestinationConfig, RouteOptions, SmtpDeliveryPlan, SmtpDeliveryRecipient,
};
use crate::config::AppConfig;
use crate::crypto::{MasterKey, sha256_hex};
use crate::db::Database;
use crate::db::models::{
    AppLocale, Channel, ChannelDestination, DeliveryTask, DeliveryTaskStatus, Entry, Feed,
    FeedHealthStatus, NewPluginEvent, Route, SETTING_LOCALE, SETTING_OUTBOUND_PROXY_URL,
    SETTING_SSRF_ALLOWLIST, SmtpRecipientStatus, now_unix,
};
use crate::error::{AppError, AppResult};
use crate::ingest::IngestEngine;
use crate::net::{
    DEFAULT_MEDIA_IDLE_READ_TIMEOUT, DEFAULT_MEDIA_TOTAL_TIMEOUT, NetSettings, OutboundRequest,
    ProtectedHttpClient,
};
use crate::plugins::js_runtime::{JsChannelSender, extract_uri_origins_with_allowed_hosts};
use crate::plugins::{MarketIndexCache, PluginKind, PluginRegistry};
use crate::schedule::{has_schedule, next_allowed_at, resolve_route_timezone};

/// Default lease duration in seconds granted when a worker claims a `delivery_tasks` row.
pub const DEFAULT_TASK_LEASE_SECS: i64 = 120;

/// Default maximum delivery attempts before moving a task to `dead_letter`.
pub const DEFAULT_MAX_DELIVERY_ATTEMPTS: i64 = 6;

/// Default maximum concurrent feed polls per poller tick.
pub const DEFAULT_FEED_POLL_CONCURRENCY: usize = 4;

/// Default maximum concurrent in-flight outbox deliveries across distinct credential groups.
pub const DEFAULT_OUTBOX_CONCURRENCY: usize = 4;

/// Default maximum due feeds claimed per poller tick.
pub const DEFAULT_DUE_FEED_BATCH_LIMIT: i64 = 64;

/// Default maximum outbox tasks drained per worker wakeup cycle.
pub const DEFAULT_OUTBOX_DRAIN_LIMIT: usize = 64;

/// Maximum task age (`20 minutes`) during which Notion `202 Accepted` async import polls
/// are deferred without consuming the 6-attempt transient error retry budget.
pub const DEFAULT_MAX_ASYNC_POLL_AGE_SECS: i64 = 20 * 60;

/// Default cadence for checking due feeds when idle (`15s`).
pub const DEFAULT_POLLER_TICK: Duration = Duration::from_secs(15);

/// Default cadence for checking due/expired-lease outbox tasks when idle (`2s`).
pub const DEFAULT_OUTBOX_TICK: Duration = Duration::from_secs(2);

/// Default cadence for running `NOT EXISTS` payload GC, session cleanup, and `PRAGMA optimize` (`1h`).
pub const DEFAULT_MAINTENANCE_TICK: Duration = Duration::from_secs(3600);

/// Default cadence for dispatching persisted `on_delivered` plugin events (`5s`).
pub const DEFAULT_PLUGIN_EVENTS_TICK: Duration = Duration::from_secs(5);

/// Maximum delivery attempts for persisted `on_delivered` plugin events before dropping.
pub const MAX_PLUGIN_EVENT_ATTEMPTS: i64 = 5;

/// Hard per-feed timeout (`90s`) guarding against stalled upstream streams or Readability extractions.
pub const DEFAULT_SINGLE_FEED_POLL_TIMEOUT: Duration = Duration::from_secs(90);

const MEDIA_ACCEPT_HEADER: &str = "image/*,video/*,audio/*,*/*;q=0.8";
const MEDIA_USER_AGENT: &str = "Mozilla/5.0 (compatible; FeedCourier/0.2)";

/// SSRF-protected [`MediaStreamFetcher`] backed by the live runtime [`ProtectedHttpClient`].
///
/// Ensures Telegram `media_mode` anti-hotlink fallback uploads automatically honor hot-reloaded
/// `ssrf_allowlist` entries and `outbound_proxy_url` settings without recreating the fetcher.
#[derive(Debug, Clone)]
pub struct ProtectedMediaFetcher {
    http: ProtectedHttpClient,
    spool_dir: PathBuf,
    in_memory_threshold: usize,
}

impl ProtectedMediaFetcher {
    /// Wrap a shared [`ProtectedHttpClient`].
    pub fn new(http: ProtectedHttpClient) -> Self {
        Self {
            http,
            spool_dir: std::env::temp_dir().join("feedcourier_tmp_media"),
            in_memory_threshold: IN_MEMORY_SPOOL_THRESHOLD,
        }
    }

    /// Override the temporary disk spool directory (typically `{DATA_DIR}/tmp_media`).
    pub fn with_spool_dir(mut self, spool_dir: PathBuf) -> Self {
        self.spool_dir = spool_dir;
        self
    }

    /// Override the memory-to-disk spill threshold (primarily for tests).
    pub fn with_in_memory_threshold(mut self, threshold: usize) -> Self {
        self.in_memory_threshold = threshold;
        self
    }

    /// Underlying [`ProtectedHttpClient`].
    pub fn http(&self) -> &ProtectedHttpClient {
        &self.http
    }
}

#[async_trait]
impl MediaStreamFetcher for ProtectedMediaFetcher {
    async fn fetch_media(
        &self,
        url: &str,
        max_bytes: usize,
        use_proxy: bool,
    ) -> AppResult<FetchedMedia> {
        let trimmed = url.trim();
        let _ = Url::parse(trimmed)?;

        let req = OutboundRequest::new(trimmed)
            .max_bytes(max_bytes)
            .use_proxy(use_proxy)
            .timeout(DEFAULT_MEDIA_TOTAL_TIMEOUT)
            .idle_read_timeout(DEFAULT_MEDIA_IDLE_READ_TIMEOUT)
            .auto_origin_referer(true)
            .header(USER_AGENT, HeaderValue::from_static(MEDIA_USER_AGENT))
            .header(ACCEPT, HeaderValue::from_static(MEDIA_ACCEPT_HEADER));

        let resp = self.http.get_bytes(req).await?;
        if !resp.status.is_success() {
            let retry_hint = resp
                .retry_after_secs
                .map(|s| format!(" (retry_after={s}s)"))
                .unwrap_or_default();
            return Err(AppError::Upstream(format!(
                "media origin '{}' returned HTTP {}{retry_hint}",
                resp.final_url, resp.status
            )));
        }
        if resp.bytes.is_empty() {
            return Err(AppError::Upstream(format!(
                "media origin '{}' returned an empty body",
                resp.final_url
            )));
        }

        let normalized_ct = resp
            .content_type
            .as_deref()
            .and_then(|ct| ct.split(';').next())
            .map(|ct| ct.trim().to_ascii_lowercase())
            .filter(|ct| !ct.is_empty());

        let filename = derive_media_filename(&resp.final_url, normalized_ct.as_deref());

        Ok(FetchedMedia {
            bytes: resp.bytes,
            content_type: normalized_ct,
            filename,
        })
    }

    async fn fetch_media_spooled(
        &self,
        url: &str,
        max_bytes: u64,
        use_proxy: bool,
        timeout: Duration,
        checkpoint_sink: Option<&dyn CheckpointSink>,
    ) -> AppResult<FetchedMediaPayload> {
        let trimmed = url.trim();
        let _ = Url::parse(trimmed)?;

        let req = OutboundRequest::new(trimmed)
            .use_proxy(use_proxy)
            .timeout(timeout)
            .idle_read_timeout(DEFAULT_MEDIA_IDLE_READ_TIMEOUT)
            .auto_origin_referer(true)
            .header(USER_AGENT, HeaderValue::from_static(MEDIA_USER_AGENT))
            .header(ACCEPT, HeaderValue::from_static(MEDIA_ACCEPT_HEADER));

        let resp = self
            .http
            .get_spooled(
                req,
                max_bytes,
                &self.spool_dir,
                self.in_memory_threshold,
                checkpoint_sink,
            )
            .await?;

        if !resp.status.is_success() {
            let retry_hint = resp
                .retry_after_secs
                .map(|s| format!(" (retry_after={s}s)"))
                .unwrap_or_default();
            return Err(AppError::Upstream(format!(
                "media origin '{}' returned HTTP {}{retry_hint}",
                resp.final_url, resp.status
            )));
        }
        if resp.payload.is_empty() {
            return Err(AppError::Upstream(format!(
                "media origin '{}' returned an empty body",
                resp.final_url
            )));
        }

        let normalized_ct = resp
            .content_type
            .as_deref()
            .and_then(|ct| ct.split(';').next())
            .map(|ct| ct.trim().to_ascii_lowercase())
            .filter(|ct| !ct.is_empty());

        let filename = derive_media_filename(&resp.final_url, normalized_ct.as_deref());

        Ok(FetchedMediaPayload {
            payload: resp.payload,
            content_type: normalized_ct,
            filename,
        })
    }
}

/// Resolve persisted network settings from SQLite `system_settings`, falling back to `AppConfig`
/// defaults when a setting key has not yet been written via `PUT /api/v1/settings`.
pub async fn load_persisted_net_settings(
    config: &AppConfig,
    db: &Database,
) -> AppResult<NetSettings> {
    let outbound_proxy_url = match db
        .get_setting_typed::<Option<String>>(SETTING_OUTBOUND_PROXY_URL)
        .await?
    {
        Some(stored) => stored
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        None => config
            .outbound_proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    };

    let raw_allowlist = match db
        .get_setting_typed::<Vec<String>>(SETTING_SSRF_ALLOWLIST)
        .await?
    {
        Some(stored) => stored,
        None => config.ssrf_allowlist.clone(),
    };
    let ssrf_allowlist = normalize_allowlist(raw_allowlist);

    Ok(NetSettings {
        outbound_proxy_url,
        ssrf_allowlist,
    })
}

/// Resolve persisted system locale from SQLite `system_settings`, falling back to `AppConfig::locale`
/// when `SETTING_LOCALE` has not yet been set via `PUT /api/v1/settings`.
pub async fn load_persisted_locale(
    config: &AppConfig,
    db: &Database,
) -> AppResult<Option<AppLocale>> {
    match db.get_setting_typed::<Option<String>>(SETTING_LOCALE).await {
        Ok(Some(Some(raw))) => Ok(AppLocale::parse_lossy(&raw).or(config.locale)),
        Ok(Some(None)) | Ok(None) => Ok(config.locale),
        Err(_) => Ok(config.locale),
    }
}

/// Normalize a `NetSettings` payload (trimming whitespace and deduplicating allowlist entries).
pub fn normalize_net_settings(settings: NetSettings) -> NetSettings {
    let outbound_proxy_url = settings
        .outbound_proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let ssrf_allowlist = normalize_allowlist(settings.ssrf_allowlist);
    NetSettings {
        outbound_proxy_url,
        ssrf_allowlist,
    }
}

fn normalize_allowlist(entries: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(entries.len());
    for item in entries {
        let trimmed = item.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

struct DispatcherInner {
    config: AppConfig,
    db: Database,
    master_key: MasterKey,
    http: ProtectedHttpClient,
    ingest: IngestEngine,
    smtp_sender: SmtpSender,
    telegram_sender: RwLock<TelegramSender>,
    notion_sender: Arc<NotionSender>,
    plugin_sender: JsChannelSender,
    media_fetcher: Arc<ProtectedMediaFetcher>,
    plugins: PluginRegistry,
    market_cache: MarketIndexCache,
    log_store: crate::logging::LogStoreHandle,
    started_at: i64,
    poller_panics: Arc<std::sync::atomic::AtomicU64>,
    outbox_panics: Arc<std::sync::atomic::AtomicU64>,
    maintenance_panics: Arc<std::sync::atomic::AtomicU64>,
    plugin_events_panics: Arc<std::sync::atomic::AtomicU64>,
    smtp_per_recipient_delay: Duration,
    /// In-memory per-`credential_group_key` next allowed send timestamp (`min_interval_secs + jitter`).
    pacing_next_allowed_at: Mutex<HashMap<String, i64>>,
    poller_wakeup: Arc<Notify>,
    outbox_wakeup: Arc<Notify>,
    maintenance_wakeup: Arc<Notify>,
    plugin_events_wakeup: Arc<Notify>,
    task_lease_secs: i64,
    max_delivery_attempts: i64,
    poll_concurrency: usize,
    outbox_concurrency: usize,
    poller_tick: Duration,
    outbox_tick: Duration,
    maintenance_tick: Duration,
    plugin_events_tick: Duration,
}

impl Clone for DispatcherInner {
    fn clone(&self) -> Self {
        let tg = self
            .telegram_sender
            .read()
            .expect("TelegramSender RwLock poisoned")
            .clone();
        let pacing = self
            .pacing_next_allowed_at
            .lock()
            .expect("pacing_next_allowed_at mutex poisoned")
            .clone();

        Self {
            config: self.config.clone(),
            db: self.db.clone(),
            master_key: self.master_key.clone(),
            http: self.http.clone(),
            ingest: self.ingest.clone(),
            smtp_sender: self.smtp_sender.clone(),
            telegram_sender: RwLock::new(tg),
            notion_sender: Arc::clone(&self.notion_sender),
            plugin_sender: self.plugin_sender.clone(),
            media_fetcher: Arc::clone(&self.media_fetcher),
            plugins: self.plugins.clone(),
            market_cache: self.market_cache.clone(),
            log_store: self.log_store.clone(),
            started_at: self.started_at,
            poller_panics: Arc::clone(&self.poller_panics),
            outbox_panics: Arc::clone(&self.outbox_panics),
            maintenance_panics: Arc::clone(&self.maintenance_panics),
            plugin_events_panics: Arc::clone(&self.plugin_events_panics),
            smtp_per_recipient_delay: self.smtp_per_recipient_delay,
            pacing_next_allowed_at: Mutex::new(pacing),
            poller_wakeup: Arc::clone(&self.poller_wakeup),
            outbox_wakeup: Arc::clone(&self.outbox_wakeup),
            maintenance_wakeup: Arc::clone(&self.maintenance_wakeup),
            plugin_events_wakeup: Arc::clone(&self.plugin_events_wakeup),
            task_lease_secs: self.task_lease_secs,
            max_delivery_attempts: self.max_delivery_attempts,
            poll_concurrency: self.poll_concurrency,
            outbox_concurrency: self.outbox_concurrency,
            poller_tick: self.poller_tick,
            outbox_tick: self.outbox_tick,
            maintenance_tick: self.maintenance_tick,
            plugin_events_tick: self.plugin_events_tick,
        }
    }
}

/// Shared application runtime and background scheduler/dispatcher (`Clone` via `Arc`).
///
/// Coordinates:
/// - Bounded concurrent feed polling (`poll_due_feeds_once`)
/// - Lease-based effective-once outbox task dispatching (`process_next_outbox_task`)
/// - Per-channel hourly/daily quotas and shared `credential_group_key` pacing + random jitter
/// - Hot-reloading outbound proxy & SSRF allowlists across HTTP, Telegram, and Notion adapters
/// - Periodic `NOT EXISTS` payload GC, expired session cleanup, and `PRAGMA optimize`
#[derive(Clone)]
pub struct DeliveryDispatcher {
    inner: Arc<DispatcherInner>,
}

/// Alias for [`DeliveryDispatcher`] when referenced as the shared application runtime.
pub type AppRuntime = DeliveryDispatcher;

impl fmt::Debug for DeliveryDispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeliveryDispatcher")
            .field("data_dir", &self.inner.config.data_dir)
            .field("task_lease_secs", &self.inner.task_lease_secs)
            .field("max_delivery_attempts", &self.inner.max_delivery_attempts)
            .field("poll_concurrency", &self.inner.poll_concurrency)
            .field("outbox_concurrency", &self.inner.outbox_concurrency)
            .finish()
    }
}

impl DeliveryDispatcher {
    /// Construct a [`DeliveryDispatcher`] from pre-built components.
    pub fn new(
        config: AppConfig,
        db: Database,
        master_key: MasterKey,
        http: ProtectedHttpClient,
    ) -> AppResult<Self> {
        let net_settings = http.settings();
        let initial_locale = config.locale.unwrap_or_default();
        let media_fetcher = Arc::new(
            ProtectedMediaFetcher::new(http.clone())
                .with_spool_dir(default_media_spool_dir(&config.data_dir)),
        );
        let ingest = IngestEngine::new(db.clone(), http.clone());
        let smtp_sender = SmtpSender::new().with_locale(initial_locale);
        let telegram_sender = TelegramSender::with_ssrf(
            net_settings.outbound_proxy_url.clone(),
            Arc::clone(&media_fetcher) as Arc<dyn MediaStreamFetcher>,
            http.ssrf_policy(),
            http.ssrf_dns_resolver(),
        )
        .with_locale(initial_locale);
        let notion_sender = Arc::new(NotionSender::new(net_settings.outbound_proxy_url)?);
        let plugins = PluginRegistry::with_builtins();
        let plugin_sender = JsChannelSender::new(plugins.clone(), http.clone())
            .with_db(db.clone())
            .with_master_key(master_key.clone())
            .with_media_fetcher(Arc::clone(&media_fetcher) as Arc<dyn MediaStreamFetcher>);
        let market_cache = MarketIndexCache::new(config.plugin_index_url.clone());

        Ok(Self {
            inner: Arc::new(DispatcherInner {
                config,
                db,
                master_key,
                http,
                ingest,
                smtp_sender,
                telegram_sender: RwLock::new(telegram_sender),
                notion_sender,
                plugin_sender,
                media_fetcher,
                plugins,
                market_cache,
                log_store: crate::logging::LogStoreHandle::disabled(),
                started_at: now_unix(),
                poller_panics: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                outbox_panics: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                maintenance_panics: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                plugin_events_panics: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                smtp_per_recipient_delay: Duration::from_secs(1),
                pacing_next_allowed_at: Mutex::new(HashMap::new()),
                poller_wakeup: Arc::new(Notify::new()),
                outbox_wakeup: Arc::new(Notify::new()),
                maintenance_wakeup: Arc::new(Notify::new()),
                plugin_events_wakeup: Arc::new(Notify::new()),
                task_lease_secs: DEFAULT_TASK_LEASE_SECS,
                max_delivery_attempts: DEFAULT_MAX_DELIVERY_ATTEMPTS,
                poll_concurrency: DEFAULT_FEED_POLL_CONCURRENCY,
                outbox_concurrency: DEFAULT_OUTBOX_CONCURRENCY,
                poller_tick: DEFAULT_POLLER_TICK,
                outbox_tick: DEFAULT_OUTBOX_TICK,
                maintenance_tick: DEFAULT_MAINTENANCE_TICK,
                plugin_events_tick: DEFAULT_PLUGIN_EVENTS_TICK,
            }),
        })
    }

    /// Attach the initialized log store handle so maintenance prunes stored logs and
    /// runtime diagnostics can inspect log store health/size.
    pub fn with_log_store(self, log_store: crate::logging::LogStoreHandle) -> Self {
        let mut inner = (*self.inner).clone();
        inner.log_store = log_store;
        Self {
            inner: Arc::new(inner),
        }
    }

    pub fn log_store(&self) -> &crate::logging::LogStoreHandle {
        &self.inner.log_store
    }

    pub fn started_at(&self) -> i64 {
        self.inner.started_at
    }

    /// Return `(poller_panics, outbox_panics, maintenance_panics, plugin_events_panics)`.
    pub fn panic_counts(&self) -> (u64, u64, u64, u64) {
        use std::sync::atomic::Ordering;
        (
            self.inner.poller_panics.load(Ordering::Relaxed),
            self.inner.outbox_panics.load(Ordering::Relaxed),
            self.inner.maintenance_panics.load(Ordering::Relaxed),
            self.inner.plugin_events_panics.load(Ordering::Relaxed),
        )
    }

    /// Construct a [`DeliveryDispatcher`] resolving initial [`NetSettings`] and [`AppLocale`]
    /// from SQLite `system_settings` (with fallback to `AppConfig` environment defaults).
    pub async fn from_db_settings(
        config: AppConfig,
        db: Database,
        master_key: MasterKey,
    ) -> AppResult<Self> {
        db.migrate_channels_to_v2(&master_key).await?;
        db.backfill_legacy_smtp_recipients(&master_key).await?;
        let net_settings = load_persisted_net_settings(&config, &db).await?;
        let persisted_locale = load_persisted_locale(&config, &db).await?;
        let http = ProtectedHttpClient::new(net_settings)?;
        let dispatcher = Self::new(config, db, master_key, http)?;
        dispatcher
            .inner
            .plugins
            .sync_builtin_rows(&dispatcher.inner.db)
            .await?;
        dispatcher
            .inner
            .plugins
            .reload_from_db(&dispatcher.inner.db)
            .await?;
        if let Some(locale) = persisted_locale {
            dispatcher.set_locale(locale);
        }
        Ok(dispatcher)
    }

    /// Builder-style locale override for delivery templates.
    pub fn with_locale(self, locale: AppLocale) -> Self {
        self.set_locale(locale);
        self
    }

    /// Current active [`AppLocale`] for downstream channel templates.
    pub fn locale(&self) -> AppLocale {
        self.inner
            .telegram_sender
            .read()
            .expect("TelegramSender RwLock poisoned")
            .locale()
    }

    /// Hot-update the active [`AppLocale`] across [`SmtpSender`] and [`TelegramSender`].
    pub fn set_locale(&self, locale: AppLocale) {
        self.inner.smtp_sender.set_locale(locale);
        if let Ok(mut guard) = self.inner.telegram_sender.write() {
            guard.set_locale(locale);
        }
    }

    /// Replace the `NotionSender` instance (e.g. pointing at a `wiremock` base URL in tests).
    pub fn with_notion_sender(mut self, notion_sender: NotionSender) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.notion_sender = Arc::new(notion_sender);
        self
    }

    /// Replace the `SmtpSender` instance.
    pub fn with_smtp_sender(mut self, smtp_sender: SmtpSender) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.smtp_sender = smtp_sender;
        self
    }

    /// Replace the `TelegramSender` instance.
    pub fn with_telegram_sender(mut self, telegram_sender: TelegramSender) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.telegram_sender = RwLock::new(telegram_sender);
        self
    }

    /// Replace the `IngestEngine` instance.
    pub fn with_ingest_engine(mut self, ingest: IngestEngine) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.ingest = ingest;
        self
    }

    /// Override lease duration granted on `claim_next_delivery_task`.
    pub fn with_task_lease_secs(mut self, lease_secs: i64) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.task_lease_secs = lease_secs.max(1);
        self
    }

    /// Override maximum transient delivery attempts before `dead_letter`.
    pub fn with_max_delivery_attempts(mut self, max_attempts: i64) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.max_delivery_attempts = max_attempts.max(1);
        self
    }

    /// Override maximum concurrent feed polls per poller tick.
    pub fn with_poll_concurrency(mut self, concurrency: usize) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.poll_concurrency = concurrency.max(1);
        self
    }

    /// Override maximum concurrent in-flight outbox deliveries across distinct credential groups.
    pub fn with_outbox_concurrency(mut self, concurrency: usize) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.outbox_concurrency = concurrency.max(1);
        self
    }

    /// Override background loop idle tick intervals.
    pub fn with_loop_intervals(
        mut self,
        poller_tick: Duration,
        outbox_tick: Duration,
        maintenance_tick: Duration,
    ) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.poller_tick = poller_tick;
        inner.outbox_tick = outbox_tick;
        inner.maintenance_tick = maintenance_tick;
        self
    }

    /// Override inter-recipient delay for multi-recipient SMTP deliveries (default `1s`).
    pub fn with_smtp_per_recipient_delay(mut self, delay: Duration) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.smtp_per_recipient_delay = delay;
        self
    }

    pub fn config(&self) -> &AppConfig {
        &self.inner.config
    }

    pub fn plugins(&self) -> &PluginRegistry {
        &self.inner.plugins
    }

    pub fn market_cache(&self) -> &MarketIndexCache {
        &self.inner.market_cache
    }

    pub fn db(&self) -> &Database {
        &self.inner.db
    }

    pub fn master_key(&self) -> &MasterKey {
        &self.inner.master_key
    }

    pub fn http(&self) -> &ProtectedHttpClient {
        &self.inner.http
    }

    pub fn ingest(&self) -> &IngestEngine {
        &self.inner.ingest
    }

    pub fn smtp_sender(&self) -> &SmtpSender {
        &self.inner.smtp_sender
    }

    /// Snapshot the current proxy-aware [`TelegramSender`].
    pub fn telegram_sender(&self) -> TelegramSender {
        self.inner
            .telegram_sender
            .read()
            .expect("TelegramSender RwLock poisoned")
            .clone()
    }

    pub fn notion_sender(&self) -> &NotionSender {
        &self.inner.notion_sender
    }

    pub fn plugin_sender(&self) -> &JsChannelSender {
        &self.inner.plugin_sender
    }

    pub fn media_fetcher(&self) -> Arc<ProtectedMediaFetcher> {
        Arc::clone(&self.inner.media_fetcher)
    }

    /// Shared `Notify` handle waking the feed poller loop (for cross-subsystem wiring).
    pub fn poller_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.poller_wakeup)
    }

    /// Shared `Notify` handle waking the outbox dispatcher loop (e.g. for `McpState::with_outbox_notify`).
    pub fn outbox_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.outbox_wakeup)
    }

    /// Shared `Notify` handle waking the persisted `on_delivered` plugin events loop.
    pub fn plugin_events_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.plugin_events_wakeup)
    }

    /// Wake the background feed poller loop immediately.
    pub fn notify_poller(&self) {
        self.inner.poller_wakeup.notify_one();
    }

    /// Wake the background outbox dispatcher loop immediately.
    pub fn notify_outbox(&self) {
        self.inner.outbox_wakeup.notify_one();
    }

    /// Wake the background maintenance/GC loop immediately.
    pub fn notify_maintenance(&self) {
        self.inner.maintenance_wakeup.notify_one();
    }

    /// Wake the persisted `on_delivered` plugin events dispatcher loop immediately.
    pub fn notify_plugin_events(&self) {
        self.inner.plugin_events_wakeup.notify_one();
    }

    /// Hot-reload `outbound_proxy_url` and `ssrf_allowlist` atomically across
    /// [`ProtectedHttpClient`], [`NotionSender`], and [`TelegramSender`] (plus its shared
    /// [`ProtectedMediaFetcher`]).
    pub fn reload_network_settings(&self, settings: NetSettings) -> AppResult<()> {
        let normalized = normalize_net_settings(settings);

        // Validate & apply on ProtectedHttpClient first (rejects bad CIDRs or proxy schemes).
        self.inner.http.update_settings(normalized.clone())?;

        // Update NotionSender's outbound proxy client.
        self.inner
            .notion_sender
            .set_outbound_proxy(normalized.outbound_proxy_url.clone())?;

        // Swap a fresh proxy-configured TelegramSender sharing `ProtectedMediaFetcher`, live SSRF
        // policy/resolver, and active locale.
        let current_locale = self.locale();
        let next_telegram = TelegramSender::with_ssrf(
            normalized.outbound_proxy_url,
            Arc::clone(&self.inner.media_fetcher) as Arc<dyn MediaStreamFetcher>,
            self.inner.http.ssrf_policy(),
            self.inner.http.ssrf_dns_resolver(),
        )
        .with_locale(current_locale);
        {
            let mut guard = self
                .inner
                .telegram_sender
                .write()
                .expect("TelegramSender RwLock poisoned");
            *guard = next_telegram;
        }

        Ok(())
    }

    /// Poll up to `limit` feeds whose `next_poll_at <= now` with bounded concurrency,
    /// waking the outbox worker if any new delivery tasks are enqueued.
    ///
    /// Returns the number of due feeds processed in this tick.
    pub async fn poll_due_feeds_once(&self, limit: i64) -> AppResult<usize> {
        if limit <= 0 {
            return Ok(0);
        }

        let due_feeds = self.inner.db.list_due_feeds(now_unix(), limit).await?;
        if due_feeds.is_empty() {
            return Ok(0);
        }

        let total_due = due_feeds.len();
        let concurrency = self.inner.poll_concurrency.max(1);
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let ingest = self.inner.ingest.clone();

        let results: Vec<usize> = stream::iter(due_feeds)
            .map(|feed| {
                let sem = Arc::clone(&semaphore);
                let ingest = ingest.clone();
                async move {
                    let _permit = sem
                        .acquire_owned()
                        .await
                        .expect("feed poll semaphore is never closed");
                    let ingest_for_task = ingest.clone();
                    let feed_id = feed.id;
                    let poll_task = tokio::spawn(async move {
                        ingest_for_task.poll_feed(feed_id, false, false).await
                    });

                    match tokio::time::timeout(DEFAULT_SINGLE_FEED_POLL_TIMEOUT, poll_task).await {
                        Ok(Ok(Ok(outcome))) => outcome.enqueued_tasks,
                        Ok(Ok(Err(err))) => {
                            warn!(
                                feed_id = feed.id,
                                url = %feed.url,
                                error = %err,
                                "scheduled feed poll failed"
                            );
                            0
                        }
                        Ok(Err(join_err)) => {
                            let diag = format!("feed poll task panicked: {join_err}");
                            error!(
                                feed_id = feed.id,
                                url = %feed.url,
                                error = %diag,
                                "isolated panic during scheduled feed poll; recording backoff"
                            );
                            let _ = ingest.record_poll_failure(&feed, None, &diag).await;
                            0
                        }
                        Err(_) => {
                            let diag = format!(
                                "feed poll timed out after {}s",
                                DEFAULT_SINGLE_FEED_POLL_TIMEOUT.as_secs()
                            );
                            warn!(
                                feed_id = feed.id,
                                url = %feed.url,
                                error = %diag,
                                "scheduled feed poll exceeded hard timeout; recording backoff"
                            );
                            let _ = ingest.record_poll_failure(&feed, None, &diag).await;
                            0
                        }
                    }
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;

        let total_enqueued: usize = results.into_iter().sum();
        if total_enqueued > 0 {
            self.notify_outbox();
        }

        Ok(total_due)
    }

    /// Claim and process at most one due (or expired-lease `delivering`) outbox task.
    ///
    /// Returns `Ok(true)` if a task was claimed and transitioned (`delivered`, `deferred`,
    /// `retrying`, or `dead_letter`), or `Ok(false)` when no eligible task is currently due.
    pub async fn process_next_outbox_task(&self) -> AppResult<bool> {
        let Some((task, now)) = self.claim_next_eligible_outbox_task().await? else {
            return Ok(false);
        };
        self.run_claimed_outbox_task(task, now).await
    }

    async fn claim_next_eligible_outbox_task(&self) -> AppResult<Option<(DeliveryTask, i64)>> {
        let now = now_unix();
        let queue_state = self.inner.db.effective_outbox_queue_state(now).await?;
        if queue_state.is_blocking(now) {
            return Ok(None);
        }
        let task = self
            .inner
            .db
            .claim_next_delivery_task(now, self.inner.task_lease_secs)
            .await?;
        Ok(task.map(|t| (t, now)))
    }

    async fn run_claimed_outbox_task(&self, task: DeliveryTask, now: i64) -> AppResult<bool> {
        let existing_checkpoint = match task.checkpoint() {
            Ok(cp) => cp,
            Err(err) => {
                warn!(
                    task_id = task.id,
                    error = %err,
                    "ignoring malformed checkpoint_json on claimed delivery task"
                );
                None
            }
        };

        // Claim-time poison-task circuit breaker: normal retries transition to `dead_letter` once
        // `attempt_count == max_delivery_attempts`. Seeing `attempt_count > max_delivery_attempts`
        // right after claim means previous attempts repeatedly aborted abnormally (e.g., process
        // crash / OOM abort + lease reclaim). Move straight to `dead_letter` without invoking any
        // sender to break potential restart crash loops.
        if task.attempt_count > self.inner.max_delivery_attempts {
            error!(
                task_id = task.id,
                route_id = task.route_id,
                channel_id = task.channel_id,
                attempt_count = task.attempt_count,
                max_attempts = self.inner.max_delivery_attempts,
                "poison task exceeded max delivery attempts across abnormal aborts; moving directly to dead_letter"
            );
            self.inner
                .db
                .mark_task_dead_letter(
                    task.id,
                    now,
                    None,
                    existing_checkpoint.as_ref(),
                    "delivery aborted repeatedly (possible crash loop); moved to dead letter",
                )
                .await?;
            return Ok(true);
        }

        let task_for_panic = task.clone();
        let panic_checkpoint = existing_checkpoint.clone();
        match AssertUnwindSafe(self.execute_claimed_outbox_task(task, existing_checkpoint, now))
            .catch_unwind()
            .await
        {
            Ok(res) => res,
            Err(_) => {
                self.inner
                    .outbox_panics
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let completed_now = now_unix();
                error!(
                    task_id = task_for_panic.id,
                    route_id = task_for_panic.route_id,
                    channel_id = task_for_panic.channel_id,
                    attempt_count = task_for_panic.attempt_count,
                    "internal panic caught while delivering outbox task; transitioning out of delivering"
                );
                if task_for_panic.attempt_count >= self.inner.max_delivery_attempts {
                    self.inner
                        .db
                        .mark_task_dead_letter(
                            task_for_panic.id,
                            completed_now,
                            None,
                            panic_checkpoint.as_ref(),
                            "internal panic during delivery",
                        )
                        .await?;
                } else {
                    let delay =
                        compute_delivery_retry_delay_secs(task_for_panic.attempt_count, None);
                    self.inner
                        .db
                        .mark_task_retrying(
                            task_for_panic.id,
                            completed_now.saturating_add(delay),
                            None,
                            panic_checkpoint.as_ref(),
                            "internal panic during delivery",
                        )
                        .await?;
                }
                Ok(true)
            }
        }
    }

    async fn execute_claimed_outbox_task(
        &self,
        task: DeliveryTask,
        existing_checkpoint: Option<DeliveryCheckpoint>,
        now: i64,
    ) -> AppResult<bool> {
        // 1. Load entry, feed, route, and channel; guard against purged payloads or disabled targets.
        let Some(entry) = self.inner.db.get_entry(task.entry_id).await? else {
            self.inner
                .db
                .mark_task_dead_letter(
                    task.id,
                    now,
                    None,
                    existing_checkpoint.as_ref(),
                    "Entry payload already garbage-collected before delivery",
                )
                .await?;
            return Ok(true);
        };

        if entry.is_purged() {
            self.inner
                .db
                .mark_task_dead_letter(
                    task.id,
                    now,
                    None,
                    existing_checkpoint.as_ref(),
                    "Entry payload already garbage-collected before delivery",
                )
                .await?;
            return Ok(true);
        }

        let Some(feed) = self.inner.db.get_feed(entry.feed_id).await? else {
            self.inner
                .db
                .mark_task_dead_letter(
                    task.id,
                    now,
                    None,
                    existing_checkpoint.as_ref(),
                    "Parent feed no longer exists",
                )
                .await?;
            return Ok(true);
        };

        let Some(route) = self.inner.db.get_route(task.route_id).await? else {
            self.inner
                .db
                .mark_task_dead_letter(
                    task.id,
                    now,
                    None,
                    existing_checkpoint.as_ref(),
                    "Target route no longer exists",
                )
                .await?;
            return Ok(true);
        };

        let Some(channel) = self.inner.db.get_channel(task.channel_id).await? else {
            self.inner
                .db
                .mark_task_dead_letter(
                    task.id,
                    now,
                    None,
                    existing_checkpoint.as_ref(),
                    "Target channel no longer exists",
                )
                .await?;
            return Ok(true);
        };

        let Some(destination) = self.inner.db.get_destination(task.destination_id).await? else {
            self.inner
                .db
                .mark_task_dead_letter(
                    task.id,
                    now,
                    None,
                    existing_checkpoint.as_ref(),
                    "Target destination no longer exists",
                )
                .await?;
            return Ok(true);
        };

        if !route.enabled || !channel.enabled || !destination.enabled {
            let diag = format_deferral_diagnostic(
                "Route, channel, or destination currently disabled",
                task.attempt_count,
                task.last_status_code,
                task.diagnostic_log.as_deref(),
            );
            self.inner
                .db
                .mark_task_deferred(
                    task.id,
                    now.saturating_add(300),
                    None,
                    existing_checkpoint.as_ref(),
                    &diag,
                )
                .await?;
            return Ok(true);
        }

        // 1b. Route delivery windows (route timezone, inheriting system timezone):
        // defer to the next allowed window start when outside the schedule.
        let route_options = route.options();
        let system_tz = self.inner.db.get_timezone().await;
        let route_tz = resolve_route_timezone(&route_options, system_tz);
        if has_schedule(&route_options) {
            let next_window = next_allowed_at(&route_options, now, route_tz);
            if next_window > now {
                let diag = format_deferral_diagnostic(
                    "Route delivery window closed; deferred to the next allowed window",
                    task.attempt_count,
                    task.last_status_code,
                    task.diagnostic_log.as_deref(),
                );
                self.inner
                    .db
                    .mark_task_deferred(
                        task.id,
                        next_window,
                        None,
                        existing_checkpoint.as_ref(),
                        &diag,
                    )
                    .await?;
                return Ok(true);
            }
        }

        // 2. Shared channel & credential-group quota + anti-spam pacing pre-check
        // (`mark_task_deferred` restores `attempt_count`).
        // All destinations under a channel account (and any enabled channels sharing identical
        // credentials) share the strictest effective hourly/daily quota budget and pacing window.
        let usage = self
            .inner
            .db
            .get_channel_quota_usage(channel.id, &channel.credential_group_key, now)
            .await?;
        let group_limits = self
            .inner
            .db
            .get_credential_group_effective_limits(&channel.credential_group_key)
            .await?;
        let effective_hourly_quota = match (
            channel.hourly_quota,
            group_limits.and_then(|l| l.hourly_quota),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let effective_daily_quota = match (
            channel.daily_quota,
            group_limits.and_then(|l| l.daily_quota),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let effective_min_interval = channel
            .min_interval_secs
            .max(group_limits.map(|l| l.min_interval_secs).unwrap_or(0));
        let effective_jitter_max = channel
            .jitter_max_secs
            .max(group_limits.map(|l| l.jitter_max_secs).unwrap_or(0));

        let used_last_hour = usage
            .channel_last_hour
            .max(usage.credential_group_last_hour);
        let used_last_day = usage.channel_last_day.max(usage.credential_group_last_day);

        if let Some(hourly_quota) = effective_hourly_quota
            && (hourly_quota <= 0 || used_last_hour >= hourly_quota)
        {
            let diag = format_deferral_diagnostic(
                &format!(
                    "Channel hourly quota reached ({used_last_hour}/{hourly_quota}); deferred to next window"
                ),
                task.attempt_count,
                task.last_status_code,
                task.diagnostic_log.as_deref(),
            );
            self.inner
                .db
                .mark_task_deferred(
                    task.id,
                    now.saturating_add(300),
                    None,
                    existing_checkpoint.as_ref(),
                    &diag,
                )
                .await?;
            return Ok(true);
        }

        if let Some(daily_quota) = effective_daily_quota
            && (daily_quota <= 0 || used_last_day >= daily_quota)
        {
            let diag = format_deferral_diagnostic(
                &format!(
                    "Channel daily quota reached ({used_last_day}/{daily_quota}); deferred to next window"
                ),
                task.attempt_count,
                task.last_status_code,
                task.diagnostic_log.as_deref(),
            );
            self.inner
                .db
                .mark_task_deferred(
                    task.id,
                    now.saturating_add(900),
                    None,
                    existing_checkpoint.as_ref(),
                    &diag,
                )
                .await?;
            return Ok(true);
        }

        if let Some(earliest_allowed) = self.earliest_pacing_allowed_at_limits(
            &channel.credential_group_key,
            effective_min_interval,
            effective_jitter_max,
            usage.last_completed_at,
        ) && now < earliest_allowed
        {
            let diag = format_deferral_diagnostic(
                "Channel anti-spam pacing window active",
                task.attempt_count,
                task.last_status_code,
                task.diagnostic_log.as_deref(),
            );
            self.inner
                .db
                .mark_task_deferred(
                    task.id,
                    earliest_allowed,
                    None,
                    existing_checkpoint.as_ref(),
                    &diag,
                )
                .await?;
            return Ok(true);
        }

        // 3. Decrypt channel account credentials & destination target config, then execute delivery.
        let channel_config: ChannelConfig = match self
            .inner
            .master_key
            .decrypt_json(&channel.encrypted_config)
        {
            Ok(cfg) => cfg,
            Err(err) => {
                self.inner
                    .db
                    .mark_task_dead_letter(
                        task.id,
                        now,
                        None,
                        existing_checkpoint.as_ref(),
                        &format!("Failed to decrypt channel credentials: {err}"),
                    )
                    .await?;
                return Ok(true);
            }
        };
        let destination_config: DestinationConfig = match self
            .inner
            .master_key
            .decrypt_json(&destination.encrypted_config)
        {
            Ok(cfg) => cfg,
            Err(err) => {
                self.inner
                    .db
                    .mark_task_dead_letter(
                        task.id,
                        now,
                        None,
                        existing_checkpoint.as_ref(),
                        &format!("Failed to decrypt destination config: {err}"),
                    )
                    .await?;
                return Ok(true);
            }
        };

        // 3b. SMTP per-recipient compliance gate: only deliver to `verified` addresses, defer
        //     while awaiting recipient verification, or auto-pause when all recipients revoked/bounced.
        let smtp_delivery = if let DestinationConfig::Smtp(ref smtp_dest) = destination_config {
            let (verified_recipients, awaiting_verification) = self
                .build_smtp_verified_recipients(destination.id, smtp_dest)
                .await?;

            if verified_recipients.is_empty() {
                if awaiting_verification {
                    let diag = format_deferral_diagnostic(
                        "Awaiting SMTP recipient verification",
                        task.attempt_count,
                        task.last_status_code,
                        task.diagnostic_log.as_deref(),
                    );
                    self.inner
                        .db
                        .mark_task_deferred(
                            task.id,
                            now.saturating_add(3600),
                            None,
                            existing_checkpoint.as_ref(),
                            &diag,
                        )
                        .await?;
                    return Ok(true);
                } else {
                    let _ = self
                        .inner
                        .db
                        .auto_pause_destination(destination.id, now)
                        .await;
                    let diag = format_deferral_diagnostic(
                        "All SMTP recipients are unsubscribed or bounced; destination paused",
                        task.attempt_count,
                        task.last_status_code,
                        task.diagnostic_log.as_deref(),
                    );
                    self.inner
                        .db
                        .mark_task_deferred(
                            task.id,
                            now.saturating_add(3600),
                            None,
                            existing_checkpoint.as_ref(),
                            &diag,
                        )
                        .await?;
                    return Ok(true);
                }
            }

            Some(SmtpDeliveryPlan {
                recipients: verified_recipients,
                per_recipient_delay: self.inner.smtp_per_recipient_delay,
            })
        } else {
            None
        };

        // 3c. Run enabled `on_render` plugins (e.g. Link Rewrite) before channel rendering.
        let (overrides, plugin_retry) = match self
            .inner
            .plugins
            .run_on_render(
                &self.inner.db,
                &self.inner.master_key,
                &self.inner.http,
                &entry,
                &feed,
                &route,
                &route_options,
                &channel,
                &destination,
                true,
            )
            .await
        {
            Ok(res) => res,
            Err(err) => {
                self.apply_unexpected_send_error(&task, &channel, now_unix(), err)
                    .await?;
                return Ok(true);
            }
        };

        if let Some(retry) = plugin_retry {
            warn!(
                task_id = task.id,
                feed_id = feed.id,
                route_id = route.id,
                channel_id = channel.id,
                destination_id = destination.id,
                plugin_id = %retry.plugin_id,
                retry_after_secs = retry.retry_after_secs,
                diagnostic = %retry.diagnostic,
                "on_render plugin requested delivery retry"
            );
            self.handle_transient_retry(
                &task,
                &channel,
                now_unix(),
                retry.retry_after_secs,
                None,
                existing_checkpoint.as_ref(),
                &retry.diagnostic,
                false,
            )
            .await?;
            return Ok(true);
        }

        let on_delivered_plugins: Vec<(String, Option<i64>)> = self
            .inner
            .plugins
            .on_delivered_subscriber_ids(
                &route_options,
                match &channel_config {
                    ChannelConfig::Plugin(p) => Some(p.plugin_id.as_str()),
                    _ => None,
                },
            )
            .into_iter()
            .map(|pid| {
                let provider_id = route_options
                    .plugins
                    .get(&pid)
                    .and_then(|opt| opt.get("provider_id"))
                    .and_then(serde_json::Value::as_i64);
                (pid, provider_id)
            })
            .collect();

        let send_started = std::time::Instant::now();
        let checkpoint_sink = self
            .inner
            .db
            .rich_checkpoint_sink(
                task.id,
                destination.id,
                self.inner.master_key.clone(),
                self.inner.task_lease_secs,
            )
            .with_max_delivery_attempts(self.inner.max_delivery_attempts);
        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options,
            channel: &channel,
            channel_config: &channel_config,
            destination: &destination,
            destination_config: &destination_config,
            timezone: route_tz,
            checkpoint: existing_checkpoint.clone(),
            checkpoint_sink: Some(&checkpoint_sink),
            overrides,
            smtp_delivery,
        };

        let send_result = match channel.kind {
            ChannelKind::Smtp => self.inner.smtp_sender.send(&ctx).await,
            ChannelKind::Telegram => {
                let sender = self.telegram_sender();
                sender.send(&ctx).await
            }
            ChannelKind::Notion => self.inner.notion_sender.send(&ctx).await,
            ChannelKind::Plugin => self.inner.plugin_sender.send(&ctx).await,
        };
        let duration_ms = send_started.elapsed().as_millis() as u64;

        let completed_now = now_unix();
        match send_result {
            Ok(outcome) => {
                self.apply_delivery_outcome(
                    &task,
                    &entry,
                    &feed,
                    &route,
                    &channel,
                    &destination,
                    &on_delivered_plugins,
                    effective_min_interval,
                    effective_jitter_max,
                    completed_now,
                    duration_ms,
                    outcome,
                )
                .await?;
            }
            Err(err) => {
                warn!(
                    task_id = task.id,
                    feed_id = feed.id,
                    route_id = task.route_id,
                    channel_id = channel.id,
                    destination_id = task.destination_id,
                    duration_ms,
                    error = %err,
                    "delivery adapter returned unexpected error"
                );
                self.apply_unexpected_send_error(&task, &channel, completed_now, err)
                    .await?;
            }
        }

        Ok(true)
    }

    async fn build_smtp_verified_recipients(
        &self,
        destination_id: i64,
        smtp_dest: &crate::channels::SmtpDestinationConfig,
    ) -> AppResult<(Vec<SmtpDeliveryRecipient>, bool)> {
        let mut hmacs: Vec<String> = Vec::new();
        let mut hmac_to_email: HashMap<String, String> = HashMap::new();
        for raw in &smtp_dest.to_addresses {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let h = self.inner.master_key.smtp_recipient_hmac(trimmed);
            if hmac_to_email
                .entry(h.clone())
                .or_insert_with(|| trimmed.to_string())
                == trimmed
                && !hmacs.contains(&h)
            {
                hmacs.push(h);
            }
        }

        let rows = self
            .inner
            .db
            .sync_smtp_recipients_for_destination(
                destination_id,
                &hmacs,
                SmtpRecipientStatus::Unverified,
                None,
            )
            .await?;

        let (public_url, _) = self
            .inner
            .db
            .get_effective_public_url(&self.inner.config)
            .await?;

        let mut verified_recipients = Vec::new();
        let mut awaiting_verification = false;
        for row in rows {
            match row.status {
                SmtpRecipientStatus::Verified => {
                    if let Some(email) = hmac_to_email.get(&row.address_hmac) {
                        let unsubscribe_url = public_url.as_deref().map(|base| {
                            let tok = self
                                .inner
                                .master_key
                                .sign_unsubscribe_token(destination_id, row.id);
                            format!("{base}/u/{tok}")
                        });
                        verified_recipients.push(SmtpDeliveryRecipient {
                            recipient_id: row.id,
                            email: email.clone(),
                            address_hmac: row.address_hmac,
                            unsubscribe_url,
                        });
                    }
                }
                SmtpRecipientStatus::Unverified | SmtpRecipientStatus::Pending => {
                    awaiting_verification = true;
                }
                SmtpRecipientStatus::Unsubscribed | SmtpRecipientStatus::Bounced => {}
            }
        }

        Ok((verified_recipients, awaiting_verification))
    }

    /// Stateless debug push: fetch the live feed item, render it for the resolved destination with
    /// the requested route options, and send it immediately through the channel adapter. Nothing is
    /// persisted (no entries, fingerprints, tasks or quota usage); Notion pages carry a
    /// `test-` prefixed `FC-ID`, and SMTP debug pushes strictly deliver only to verified recipients
    /// via isolated single-`To` envelopes with compliance headers.
    pub async fn debug_push(&self, params: DebugPushParams) -> AppResult<DebugPushResult> {
        let (channel, destination) = self
            .inner
            .db
            .resolve_destination_target(params.destination_id, params.channel_id)
            .await?;
        let channel_config: ChannelConfig = self
            .inner
            .master_key
            .decrypt_json(&channel.encrypted_config)?;
        let destination_config: DestinationConfig = self
            .inner
            .master_key
            .decrypt_json(&destination.encrypted_config)?;

        let smtp_delivery = if let DestinationConfig::Smtp(ref smtp_dest) = destination_config {
            let (verified_recipients, _) = self
                .build_smtp_verified_recipients(destination.id, smtp_dest)
                .await?;
            if verified_recipients.is_empty() {
                return Err(AppError::Validation(
                    "No verified SMTP recipients on this destination; verify at least one recipient before debug pushing."
                        .to_string(),
                ));
            }
            Some(SmtpDeliveryPlan {
                recipients: verified_recipients,
                per_recipient_delay: Duration::ZERO,
            })
        } else {
            None
        };

        let system_tz = self.inner.db.get_timezone().await;
        let route_tz = resolve_route_timezone(&params.options, system_tz);

        let debug = self
            .inner
            .ingest
            .build_debug_entry(
                &params.url,
                params.fetch_full_content,
                params.use_proxy,
                params.fingerprint.as_deref(),
            )
            .await?;

        let now = now_unix();
        let feed = match params.feed_id {
            Some(fid) => self
                .inner
                .db
                .get_feed(fid)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("feed {fid} not found")))?,
            None => Feed {
                id: 0,
                url: params.url.clone(),
                title: debug.feed_title.clone().unwrap_or_default(),
                site_url: debug.site_url.clone(),
                favicon_url: debug.favicon_url.clone(),
                tags_json: "[]".to_string(),
                poll_interval_secs: 1800,
                fetch_full_content: params.fetch_full_content,
                use_proxy: params.use_proxy,
                etag: None,
                last_modified: None,
                health_status: FeedHealthStatus::Active,
                consecutive_failures: 0,
                next_poll_at: None,
                last_error: None,
                silent_init: false,
                created_at: now,
                updated_at: now,
            },
        };

        let mut entry = debug.entry;
        entry.feed_id = feed.id;

        let route = Route {
            id: 0,
            name: "Debug push".to_string(),
            feed_ids_json: "[]".to_string(),
            match_tags_json: "[]".to_string(),
            channel_id: channel.id,
            destination_id: destination.id,
            include_keywords_json: "[]".to_string(),
            exclude_keywords_json: "[]".to_string(),
            include_regex: None,
            exclude_regex: None,
            options_json: serde_json::to_string(&params.options)?,
            enabled: true,
            created_at: now,
            updated_at: now,
        };
        let task = DeliveryTask {
            id: 0,
            route_id: 0,
            channel_id: channel.id,
            destination_id: destination.id,
            entry_id: 0,
            status: DeliveryTaskStatus::Delivering,
            lease_until: None,
            checkpoint_json: None,
            attempt_count: 1,
            next_attempt_at: now,
            last_status_code: None,
            diagnostic_log: None,
            completed_at: None,
            created_at: now,
        };
        let (overrides, plugin_retry) = self
            .inner
            .plugins
            .run_on_render(
                &self.inner.db,
                &self.inner.master_key,
                &self.inner.http,
                &entry,
                &feed,
                &route,
                &params.options,
                &channel,
                &destination,
                false,
            )
            .await?;
        if let Some(retry) = plugin_retry {
            let entry_title = entry
                .title
                .clone()
                .or_else(|| entry.first_sentence.clone())
                .unwrap_or_else(|| "(Untitled)".to_string());
            return Ok(DebugPushResult {
                ok: false,
                message: retry.diagnostic,
                entry_title,
                entry_url: entry.canonical_url.clone(),
            });
        }

        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: params.options.clone(),
            channel: &channel,
            channel_config: &channel_config,
            destination: &destination,
            destination_config: &destination_config,
            timezone: route_tz,
            checkpoint: None,
            checkpoint_sink: None,
            overrides,
            smtp_delivery,
        };

        let send_result = match channel.kind {
            ChannelKind::Smtp => self.inner.smtp_sender.send(&ctx).await,
            ChannelKind::Telegram => self.telegram_sender().send(&ctx).await,
            ChannelKind::Notion => self.inner.notion_sender.send(&ctx).await,
            ChannelKind::Plugin => self.inner.plugin_sender.send(&ctx).await,
        };

        let entry_title = entry
            .title
            .clone()
            .or_else(|| entry.first_sentence.clone())
            .unwrap_or_else(|| "(Untitled)".to_string());
        let (ok, message) = match send_result {
            Ok(DeliveryOutcome::Delivered { diagnostic, .. }) => {
                (true, diagnostic.unwrap_or_else(|| "Delivered".to_string()))
            }
            Ok(DeliveryOutcome::Retry { diagnostic, .. })
            | Ok(DeliveryOutcome::Deferred { diagnostic, .. })
            | Ok(DeliveryOutcome::PermanentFailure { diagnostic, .. }) => (false, diagnostic),
            Err(err) => (false, err.to_string()),
        };

        Ok(DebugPushResult {
            ok,
            message,
            entry_title,
            entry_url: entry.canonical_url.clone(),
        })
    }

    /// Drain up to `max_tasks` currently due outbox tasks with bounded concurrency across
    /// distinct `credential_group_key` values.
    pub async fn drain_due_outbox_tasks(&self, max_tasks: usize) -> AppResult<usize> {
        self.drain_due_outbox_tasks_inner(max_tasks, None).await
    }

    /// Drain up to `max_tasks` currently due outbox tasks with bounded concurrency across
    /// distinct `credential_group_key` values, checking `cancel` before claiming each task so
    /// graceful shutdown lets in-flight deliveries finish without claiming new ones.
    pub async fn drain_due_outbox_tasks_cancellable(
        &self,
        max_tasks: usize,
        cancel: &CancellationToken,
    ) -> AppResult<usize> {
        self.drain_due_outbox_tasks_inner(max_tasks, Some(cancel))
            .await
    }

    async fn drain_due_outbox_tasks_inner(
        &self,
        max_tasks: usize,
        cancel: Option<&CancellationToken>,
    ) -> AppResult<usize> {
        if max_tasks == 0 {
            return Ok(0);
        }

        let concurrency = self.inner.outbox_concurrency.max(1).min(max_tasks);
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let mut join_set: tokio::task::JoinSet<AppResult<bool>> = tokio::task::JoinSet::new();
        let mut claimed = 0usize;
        let mut processed = 0usize;
        let mut first_err: Option<AppError> = None;

        loop {
            let cancelled = cancel.is_some_and(CancellationToken::is_cancelled);

            // Claim eligible tasks while worker slots and batch budget remain.
            while !cancelled && first_err.is_none() && claimed < max_tasks {
                let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                    break;
                };
                match self.claim_next_eligible_outbox_task().await {
                    Ok(Some((task, now))) => {
                        claimed += 1;
                        let dispatcher = self.clone();
                        join_set.spawn(async move {
                            let _permit = permit;
                            dispatcher.run_claimed_outbox_task(task, now).await
                        });
                    }
                    Ok(None) => {
                        drop(permit);
                        break;
                    }
                    Err(err) => {
                        drop(permit);
                        first_err = Some(err);
                        break;
                    }
                }
            }

            if join_set.is_empty() {
                break;
            }

            // Wait for any in-flight delivery to finish (releasing its credential group and
            // worker slot for immediate re-claim). If free slots remain, also wake immediately
            // when newly enqueued tasks or queue resume trigger `outbox_wakeup`.
            let can_claim_more = !cancelled
                && first_err.is_none()
                && claimed < max_tasks
                && semaphore.available_permits() > 0;

            let completed = if can_claim_more {
                tokio::select! {
                    biased;
                    res = join_set.join_next() => res,
                    _ = self.inner.outbox_wakeup.notified() => None,
                }
            } else {
                join_set.join_next().await
            };

            if let Some(join_res) = completed {
                match join_res {
                    Ok(Ok(true)) => {
                        processed += 1;
                    }
                    Ok(Ok(false)) => {}
                    Ok(Err(err)) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                    Err(join_err) => {
                        if join_err.is_panic() {
                            self.inner
                                .outbox_panics
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        error!(error = %join_err, "outbox worker task failed unexpectedly");
                    }
                }
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }

        if claimed >= max_tasks && !cancel.is_some_and(CancellationToken::is_cancelled) {
            self.notify_outbox();
        }

        Ok(processed)
    }

    /// Execute one maintenance cycle:
    /// 1. `NOT EXISTS` payload garbage collection for delivered/unrouted entries older than retention
    /// 2. Expired WebUI session cleanup
    /// 3. `PRAGMA optimize` on the writer connection
    ///
    /// Returns the number of entry payloads purged.
    pub async fn run_maintenance_once(&self) -> AppResult<u64> {
        let started = std::time::Instant::now();
        let now = now_unix();
        let purged_entries = self
            .inner
            .db
            .purge_expired_entry_payloads(now, self.inner.config.retention_secs())
            .await?;
        let purged_sessions = self.inner.db.purge_expired_sessions(now).await?;
        let purged_ledger = self.inner.db.purge_expired_quota_ledger(now).await?;
        let purged_link_cache = self.inner.db.purge_stale_plugin_link_cache(now).await?;
        let purged_logs = match self.inner.log_store.prune().await {
            Ok(n) => n,
            Err(err) => {
                warn!(error = %err, "failed to prune stored logs during maintenance");
                0
            }
        };
        self.inner.db.run_pragma_optimize().await?;

        {
            let mut guard = self
                .inner
                .pacing_next_allowed_at
                .lock()
                .expect("pacing_next_allowed_at mutex poisoned");
            guard.retain(|_, ts| *ts > now);
        }

        let duration_ms = started.elapsed().as_millis() as u64;
        info!(
            purged_entries,
            purged_sessions,
            purged_ledger,
            purged_link_cache,
            purged_logs,
            duration_ms,
            "completed scheduled database maintenance cycle"
        );
        Ok(purged_entries)
    }

    /// Dispatch up to `limit` due persisted `on_delivered` plugin events.
    ///
    /// At-least-once delivery with `X-FeedCourier-Idempotency-Key` and exponential backoff up to
    /// [`MAX_PLUGIN_EVENT_ATTEMPTS`] (`15s, 30s, 60s, 120s`); permanently dropped after max attempts
    /// without affecting the already-delivered task status or channel quotas.
    pub async fn process_due_plugin_events_once(&self, limit: i64) -> AppResult<usize> {
        self.process_due_plugin_events_cancellable(limit, &CancellationToken::new())
            .await
    }

    /// Shutdown-aware variant of [`Self::process_due_plugin_events_once`]: aborts immediately
    /// when `cancel` is triggered (including mid-HTTP request against an unreachable sidecar),
    /// leaving unacknowledged `plugin_events` rows intact in SQLite for the next startup.
    pub async fn process_due_plugin_events_cancellable(
        &self,
        limit: i64,
        cancel: &CancellationToken,
    ) -> AppResult<usize> {
        if cancel.is_cancelled() {
            return Ok(0);
        }
        let now = now_unix();
        let events = self.inner.db.list_due_plugin_events(now, limit).await?;
        if events.is_empty() {
            return Ok(0);
        }
        let mut processed = 0usize;
        for ev in events {
            if cancel.is_cancelled() {
                break;
            }
            let Some(js_plugin) = self.inner.plugins.get_js(&ev.plugin_id) else {
                processed += 1;
                warn!(
                    plugin_id = %ev.plugin_id,
                    event_id = ev.id,
                    "dropping on_delivered event for uninstalled JS plugin"
                );
                let _ = self.inner.db.delete_plugin_event(ev.id).await;
                continue;
            };
            if !js_plugin.enabled || !js_plugin.compatible || js_plugin.runtime.is_none() {
                processed += 1;
                let next_attempts = ev.attempts + 1;
                if next_attempts >= MAX_PLUGIN_EVENT_ATTEMPTS {
                    warn!(
                        plugin_id = %ev.plugin_id,
                        event_id = ev.id,
                        "dropping on_delivered event after max deferrals while plugin disabled or incompatible"
                    );
                    let _ = self.inner.db.delete_plugin_event(ev.id).await;
                } else {
                    let _ = self
                        .inner
                        .db
                        .reschedule_plugin_event(ev.id, next_attempts, now.saturating_add(300))
                        .await;
                }
                continue;
            }
            let runtime = js_plugin
                .runtime
                .as_ref()
                .expect("enabled compatible plugin has runtime");
            let payload: serde_json::Value =
                serde_json::from_str(&ev.payload_json).unwrap_or_else(|_| serde_json::json!({}));
            let mut admin_origins = Vec::new();
            let mut use_proxy = false;

            // Fail-closed proxy/origin guard for processor events bound to a specific `provider_id`:
            // if the bound instance was deleted, mismatched, or undecryptable, drop the event;
            // if disabled or transiently unreadable, defer up to `MAX_PLUGIN_EVENT_ATTEMPTS` —
            // NEVER fall through with `use_proxy = false`.
            if let Some(pid_val) = payload.get("provider_id").filter(|v| !v.is_null()) {
                let Some(pid) = pid_val.as_i64() else {
                    processed += 1;
                    warn!(
                        plugin_id = %ev.plugin_id,
                        event_id = ev.id,
                        "dropping on_delivered event with malformed provider_id"
                    );
                    let _ = self.inner.db.delete_plugin_event(ev.id).await;
                    continue;
                };
                match self.inner.db.get_plugin_instance(pid).await {
                    Ok(Some(inst)) if inst.plugin_id == ev.plugin_id => {
                        if !inst.enabled {
                            processed += 1;
                            let next_attempts = ev.attempts + 1;
                            if next_attempts >= MAX_PLUGIN_EVENT_ATTEMPTS {
                                warn!(
                                    plugin_id = %ev.plugin_id,
                                    event_id = ev.id,
                                    provider_id = pid,
                                    "dropping on_delivered event after max deferrals while bound instance is disabled"
                                );
                                let _ = self.inner.db.delete_plugin_event(ev.id).await;
                            } else {
                                let _ = self
                                    .inner
                                    .db
                                    .reschedule_plugin_event(
                                        ev.id,
                                        next_attempts,
                                        now.saturating_add(300),
                                    )
                                    .await;
                            }
                            continue;
                        }
                        match self
                            .inner
                            .master_key
                            .decrypt_json::<serde_json::Value>(&inst.encrypted_config)
                        {
                            Ok(cfg) => {
                                if cfg.get("use_proxy").and_then(serde_json::Value::as_bool)
                                    == Some(true)
                                {
                                    use_proxy = true;
                                }
                                for o in extract_uri_origins_with_allowed_hosts(
                                    &runtime.manifest.instance_schema,
                                    &cfg,
                                    &runtime.manifest.allowed_hosts,
                                ) {
                                    if !admin_origins.contains(&o) {
                                        admin_origins.push(o);
                                    }
                                }
                            }
                            Err(err) => {
                                processed += 1;
                                warn!(
                                    plugin_id = %ev.plugin_id,
                                    event_id = ev.id,
                                    provider_id = pid,
                                    error = %err,
                                    "dropping on_delivered event after bound instance config decrypt failure"
                                );
                                let _ = self.inner.db.delete_plugin_event(ev.id).await;
                                continue;
                            }
                        }
                    }
                    Ok(_) => {
                        processed += 1;
                        warn!(
                            plugin_id = %ev.plugin_id,
                            event_id = ev.id,
                            provider_id = pid,
                            "dropping on_delivered event for deleted or mismatched plugin instance"
                        );
                        let _ = self.inner.db.delete_plugin_event(ev.id).await;
                        continue;
                    }
                    Err(err) => {
                        processed += 1;
                        let next_attempts = ev.attempts + 1;
                        if next_attempts >= MAX_PLUGIN_EVENT_ATTEMPTS {
                            warn!(
                                plugin_id = %ev.plugin_id,
                                event_id = ev.id,
                                provider_id = pid,
                                error = %err,
                                "dropping on_delivered event after repeated DB read failures"
                            );
                            let _ = self.inner.db.delete_plugin_event(ev.id).await;
                        } else {
                            let _ = self
                                .inner
                                .db
                                .reschedule_plugin_event(
                                    ev.id,
                                    next_attempts,
                                    now.saturating_add(300),
                                )
                                .await;
                        }
                        continue;
                    }
                }
            }
            if let Some(route_id) = payload
                .get("route")
                .and_then(|r| r.get("id"))
                .and_then(serde_json::Value::as_i64)
                && let Ok(Some(route)) = self.inner.db.get_route(route_id).await
                && let Some(opt) = route.options().plugins.get(&ev.plugin_id)
            {
                for o in extract_uri_origins_with_allowed_hosts(
                    &runtime.manifest.route_option_schema,
                    opt,
                    &runtime.manifest.allowed_hosts,
                ) {
                    if !admin_origins.contains(&o) {
                        admin_origins.push(o);
                    }
                }
            }
            // Fail-closed proxy/origin guard for channel plugin events (`kind = "channel"`):
            // deleted/mismatched/undecryptable channels or destinations drop the event; disabled
            // channels or destinations defer up to `MAX_PLUGIN_EVENT_ATTEMPTS`.
            if js_plugin.manifest.kind == PluginKind::Channel {
                let Some(ch_id) = payload
                    .get("channel")
                    .and_then(|c| c.get("id"))
                    .and_then(serde_json::Value::as_i64)
                else {
                    processed += 1;
                    warn!(
                        plugin_id = %ev.plugin_id,
                        event_id = ev.id,
                        "dropping channel on_delivered event missing channel id"
                    );
                    let _ = self.inner.db.delete_plugin_event(ev.id).await;
                    continue;
                };
                match self.inner.db.get_channel(ch_id).await {
                    Ok(Some(ch)) if ch.kind == ChannelKind::Plugin => {
                        let plugin_acct = match self
                            .inner
                            .master_key
                            .decrypt_json::<ChannelConfig>(&ch.encrypted_config)
                        {
                            Ok(ChannelConfig::Plugin(p)) if p.plugin_id == ev.plugin_id => p,
                            Ok(_) => {
                                processed += 1;
                                warn!(
                                    plugin_id = %ev.plugin_id,
                                    event_id = ev.id,
                                    channel_id = ch_id,
                                    "dropping channel on_delivered event with mismatched channel plugin_id"
                                );
                                let _ = self.inner.db.delete_plugin_event(ev.id).await;
                                continue;
                            }
                            Err(err) => {
                                processed += 1;
                                warn!(
                                    plugin_id = %ev.plugin_id,
                                    event_id = ev.id,
                                    channel_id = ch_id,
                                    error = %err,
                                    "dropping channel on_delivered event after channel config decrypt failure"
                                );
                                let _ = self.inner.db.delete_plugin_event(ev.id).await;
                                continue;
                            }
                        };
                        if !ch.enabled {
                            processed += 1;
                            let next_attempts = ev.attempts + 1;
                            if next_attempts >= MAX_PLUGIN_EVENT_ATTEMPTS {
                                warn!(
                                    plugin_id = %ev.plugin_id,
                                    event_id = ev.id,
                                    channel_id = ch_id,
                                    "dropping channel on_delivered event after max deferrals while channel is disabled"
                                );
                                let _ = self.inner.db.delete_plugin_event(ev.id).await;
                            } else {
                                let _ = self
                                    .inner
                                    .db
                                    .reschedule_plugin_event(
                                        ev.id,
                                        next_attempts,
                                        now.saturating_add(300),
                                    )
                                    .await;
                            }
                            continue;
                        }
                        use_proxy = ch.use_proxy;
                        for o in extract_uri_origins_with_allowed_hosts(
                            &runtime.manifest.account_schema,
                            &plugin_acct.config,
                            &runtime.manifest.allowed_hosts,
                        ) {
                            if !admin_origins.contains(&o) {
                                admin_origins.push(o);
                            }
                        }
                        if let Some(dest_id) = payload
                            .get("destination")
                            .and_then(|d| d.get("id"))
                            .and_then(serde_json::Value::as_i64)
                        {
                            match self.inner.db.get_destination(dest_id).await {
                                Ok(Some(dest)) if dest.channel_id == ch.id => {
                                    if !dest.enabled {
                                        processed += 1;
                                        let next_attempts = ev.attempts + 1;
                                        if next_attempts >= MAX_PLUGIN_EVENT_ATTEMPTS {
                                            warn!(
                                                plugin_id = %ev.plugin_id,
                                                event_id = ev.id,
                                                destination_id = dest_id,
                                                "dropping channel on_delivered event after max deferrals while destination is disabled"
                                            );
                                            let _ = self.inner.db.delete_plugin_event(ev.id).await;
                                        } else {
                                            let _ = self
                                                .inner
                                                .db
                                                .reschedule_plugin_event(
                                                    ev.id,
                                                    next_attempts,
                                                    now.saturating_add(300),
                                                )
                                                .await;
                                        }
                                        continue;
                                    }
                                    match self
                                        .inner
                                        .master_key
                                        .decrypt_json::<DestinationConfig>(&dest.encrypted_config)
                                    {
                                        Ok(DestinationConfig::Plugin(dp)) => {
                                            for o in extract_uri_origins_with_allowed_hosts(
                                                &runtime.manifest.destination_schema,
                                                &dp.config,
                                                &runtime.manifest.allowed_hosts,
                                            ) {
                                                if !admin_origins.contains(&o) {
                                                    admin_origins.push(o);
                                                }
                                            }
                                        }
                                        Ok(_) | Err(_) => {
                                            processed += 1;
                                            warn!(
                                                plugin_id = %ev.plugin_id,
                                                event_id = ev.id,
                                                destination_id = dest_id,
                                                "dropping channel on_delivered event after destination config decrypt failure"
                                            );
                                            let _ = self.inner.db.delete_plugin_event(ev.id).await;
                                            continue;
                                        }
                                    }
                                }
                                Ok(_) => {
                                    processed += 1;
                                    warn!(
                                        plugin_id = %ev.plugin_id,
                                        event_id = ev.id,
                                        destination_id = dest_id,
                                        "dropping channel on_delivered event for deleted or mismatched destination"
                                    );
                                    let _ = self.inner.db.delete_plugin_event(ev.id).await;
                                    continue;
                                }
                                Err(err) => {
                                    processed += 1;
                                    let next_attempts = ev.attempts + 1;
                                    if next_attempts >= MAX_PLUGIN_EVENT_ATTEMPTS {
                                        warn!(
                                            plugin_id = %ev.plugin_id,
                                            event_id = ev.id,
                                            destination_id = dest_id,
                                            error = %err,
                                            "dropping channel on_delivered event after repeated destination DB errors"
                                        );
                                        let _ = self.inner.db.delete_plugin_event(ev.id).await;
                                    } else {
                                        let _ = self
                                            .inner
                                            .db
                                            .reschedule_plugin_event(
                                                ev.id,
                                                next_attempts,
                                                now.saturating_add(300),
                                            )
                                            .await;
                                    }
                                    continue;
                                }
                            }
                        }
                    }
                    Ok(_) => {
                        processed += 1;
                        warn!(
                            plugin_id = %ev.plugin_id,
                            event_id = ev.id,
                            channel_id = ch_id,
                            "dropping channel on_delivered event for deleted or non-plugin channel"
                        );
                        let _ = self.inner.db.delete_plugin_event(ev.id).await;
                        continue;
                    }
                    Err(err) => {
                        processed += 1;
                        let next_attempts = ev.attempts + 1;
                        if next_attempts >= MAX_PLUGIN_EVENT_ATTEMPTS {
                            warn!(
                                plugin_id = %ev.plugin_id,
                                event_id = ev.id,
                                channel_id = ch_id,
                                error = %err,
                                "dropping channel on_delivered event after repeated channel DB errors"
                            );
                            let _ = self.inner.db.delete_plugin_event(ev.id).await;
                        } else {
                            let _ = self
                                .inner
                                .db
                                .reschedule_plugin_event(
                                    ev.id,
                                    next_attempts,
                                    now.saturating_add(300),
                                )
                                .await;
                        }
                        continue;
                    }
                }
            }
            let event_timeout = self
                .inner
                .plugins
                .effective_hook_timeout(crate::plugins::js_runtime::JS_HOOK_DEFAULT_TIMEOUT);
            let send_outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = runtime.dispatch_on_delivered_with_timeout(
                    &self.inner.http,
                    &ev.idempotency_key,
                    &payload,
                    admin_origins,
                    use_proxy,
                    event_timeout,
                ) => res,
            };
            processed += 1;
            match send_outcome {
                Ok(()) => {
                    self.inner.plugins.reset_js_timeout(&ev.plugin_id);
                    debug!(
                        plugin_id = %ev.plugin_id,
                        event_id = ev.id,
                        "dispatched on_delivered plugin event"
                    );
                    self.inner.db.delete_plugin_event(ev.id).await?;
                }
                Err(err) => {
                    if crate::plugins::js_runtime::is_js_timeout_error(&err) {
                        let _ = self
                            .inner
                            .plugins
                            .record_js_timeout(&self.inner.db, &ev.plugin_id, "onDelivered")
                            .await;
                    }
                    let next_attempts = ev.attempts + 1;
                    if next_attempts >= MAX_PLUGIN_EVENT_ATTEMPTS {
                        error!(
                            plugin_id = %ev.plugin_id,
                            event_id = ev.id,
                            attempts = next_attempts,
                            error = %err,
                            "dropping on_delivered plugin event after max retries"
                        );
                        self.inner.db.delete_plugin_event(ev.id).await?;
                    } else {
                        let shift = u32::try_from((next_attempts - 1).clamp(0, 6)).unwrap_or(0);
                        let delay_secs = 15_i64 << shift;
                        warn!(
                            plugin_id = %ev.plugin_id,
                            event_id = ev.id,
                            attempts = next_attempts,
                            retry_in_secs = delay_secs,
                            error = %err,
                            "on_delivered plugin event failed; scheduling retry"
                        );
                        self.inner
                            .db
                            .reschedule_plugin_event(
                                ev.id,
                                next_attempts,
                                now.saturating_add(delay_secs),
                            )
                            .await?;
                    }
                }
            }
        }
        Ok(processed)
    }

    /// Spawn the 4 background loops (`poller`, `outbox`, `maintenance`, `plugin_events`) controlled
    /// by a shared [`CancellationToken`] and immediate wakeup [`Notify`] handles.
    pub fn spawn(&self) -> SchedulerHandle {
        let cancel = CancellationToken::new();

        let poller_handle = {
            let dispatcher = self.clone();
            let token = cancel.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(dispatcher.inner.poller_tick);
                interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
                // Consume initial immediate tick so startup behaves deterministically.
                interval.tick().await;

                loop {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => break,
                        _ = dispatcher.inner.poller_wakeup.notified() => {}
                        _ = interval.tick() => {}
                    }
                    if token.is_cancelled() {
                        break;
                    }
                    let tick_fut = AssertUnwindSafe(
                        dispatcher.poll_due_feeds_once(DEFAULT_DUE_FEED_BATCH_LIMIT),
                    )
                    .catch_unwind();
                    match tick_fut.await {
                        Ok(Ok(_)) => {}
                        Ok(Err(err)) => {
                            warn!(error = %err, "poller loop tick failed");
                        }
                        Err(_) => {
                            dispatcher
                                .inner
                                .poller_panics
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            error!("poller loop caught unexpected panic; continuing next tick");
                        }
                    }
                }
            })
        };

        let outbox_handle = {
            let dispatcher = self.clone();
            let token = cancel.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(dispatcher.inner.outbox_tick);
                interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
                interval.tick().await;

                loop {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => break,
                        _ = dispatcher.inner.outbox_wakeup.notified() => {}
                        _ = interval.tick() => {}
                    }
                    if token.is_cancelled() {
                        break;
                    }
                    while !token.is_cancelled() {
                        let drain_fut =
                            AssertUnwindSafe(dispatcher.drain_due_outbox_tasks_cancellable(
                                DEFAULT_OUTBOX_DRAIN_LIMIT,
                                &token,
                            ))
                            .catch_unwind();
                        match drain_fut.await {
                            Ok(Ok(n)) if n == DEFAULT_OUTBOX_DRAIN_LIMIT => {
                                tokio::task::yield_now().await;
                            }
                            Ok(Ok(_)) => break,
                            Ok(Err(err)) => {
                                warn!(error = %err, "outbox dispatcher loop tick failed");
                                break;
                            }
                            Err(_) => {
                                dispatcher
                                    .inner
                                    .outbox_panics
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                error!(
                                    "outbox dispatcher loop caught unexpected panic; continuing next tick"
                                );
                                break;
                            }
                        }
                    }
                }
            })
        };

        let maintenance_handle = {
            let dispatcher = self.clone();
            let token = cancel.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(dispatcher.inner.maintenance_tick);
                interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
                interval.tick().await;

                loop {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => break,
                        _ = dispatcher.inner.maintenance_wakeup.notified() => {}
                        _ = interval.tick() => {}
                    }
                    if token.is_cancelled() {
                        break;
                    }
                    let maint_fut =
                        AssertUnwindSafe(dispatcher.run_maintenance_once()).catch_unwind();
                    match maint_fut.await {
                        Ok(Ok(_)) => {}
                        Ok(Err(err)) => {
                            warn!(error = %err, "maintenance loop tick failed");
                        }
                        Err(_) => {
                            dispatcher
                                .inner
                                .maintenance_panics
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            error!(
                                "maintenance loop caught unexpected panic; continuing next tick"
                            );
                        }
                    }
                }
            })
        };

        let plugin_events_handle = {
            let dispatcher = self.clone();
            let token = cancel.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(dispatcher.inner.plugin_events_tick);
                interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
                interval.tick().await;

                loop {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => break,
                        _ = dispatcher.inner.plugin_events_wakeup.notified() => {}
                        _ = interval.tick() => {}
                    }
                    if token.is_cancelled() {
                        break;
                    }
                    let ev_fut = AssertUnwindSafe(
                        dispatcher.process_due_plugin_events_cancellable(64, &token),
                    )
                    .catch_unwind();
                    match ev_fut.await {
                        Ok(Ok(_)) => {}
                        Ok(Err(err)) => {
                            warn!(error = %err, "plugin_events loop tick failed");
                        }
                        Err(_) => {
                            dispatcher
                                .inner
                                .plugin_events_panics
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            error!(
                                "plugin_events loop caught unexpected panic; continuing next tick"
                            );
                        }
                    }
                }
            })
        };

        info!("spawned background poller, outbox worker, maintenance, and plugin_events loops");
        SchedulerHandle {
            cancel,
            poller_handle,
            outbox_handle,
            maintenance_handle,
            plugin_events_handle,
        }
    }

    fn earliest_pacing_allowed_at_limits(
        &self,
        credential_group_key: &str,
        min_interval_secs: i64,
        jitter_max_secs: i64,
        last_completed_at: Option<i64>,
    ) -> Option<i64> {
        let min_iv = min_interval_secs.max(0);
        let jitter_max = jitter_max_secs.max(0);
        if min_iv == 0 && jitter_max == 0 {
            return None;
        }

        let db_earliest = if min_iv > 0 {
            last_completed_at.map(|ts| ts.saturating_add(min_iv))
        } else {
            None
        };

        let mem_earliest = {
            let guard = self
                .inner
                .pacing_next_allowed_at
                .lock()
                .expect("pacing_next_allowed_at mutex poisoned");
            guard.get(credential_group_key).copied()
        };

        match (db_earliest, mem_earliest) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn record_pacing_after_delivery_limits(
        &self,
        credential_group_key: &str,
        min_interval_secs: i64,
        jitter_max_secs: i64,
        completed_at: i64,
    ) {
        let min_iv = min_interval_secs.max(0);
        let jitter_max = jitter_max_secs.max(0);
        if min_iv == 0 && jitter_max == 0 {
            return;
        }

        let jitter = if jitter_max > 0 {
            rand::random_range(0..=jitter_max)
        } else {
            0
        };
        let next_allowed = completed_at.saturating_add(min_iv).saturating_add(jitter);

        let mut guard = self
            .inner
            .pacing_next_allowed_at
            .lock()
            .expect("pacing_next_allowed_at mutex poisoned");
        let slot = guard.entry(credential_group_key.to_owned()).or_insert(0);
        *slot = (*slot).max(next_allowed);
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_delivery_outcome(
        &self,
        task: &DeliveryTask,
        entry: &Entry,
        feed: &Feed,
        route: &Route,
        channel: &Channel,
        destination: &ChannelDestination,
        on_delivered_plugins: &[(String, Option<i64>)],
        effective_min_interval: i64,
        effective_jitter_max: i64,
        completed_now: i64,
        duration_ms: u64,
        outcome: DeliveryOutcome,
    ) -> AppResult<()> {
        let feed_id = feed.id;
        match outcome {
            DeliveryOutcome::Delivered {
                status_code,
                checkpoint,
                diagnostic,
                updated_capabilities,
            } => {
                if let Some(caps) = updated_capabilities {
                    self.inner
                        .db
                        .update_channel_capabilities(channel.id, &caps)
                        .await?;
                }
                let mut plugin_events = Vec::with_capacity(on_delivered_plugins.len());
                for (plugin_id, provider_id) in on_delivered_plugins {
                    let idempotency_key =
                        sha256_hex(format!("on_delivered:{plugin_id}:{}", task.id).as_bytes());
                    let payload_json = serde_json::to_string(&serde_json::json!({
                        "task_id": task.id,
                        "provider_id": provider_id,
                        "entry": {
                            "id": entry.id,
                            "title": entry.title,
                            "url": entry.canonical_url,
                        },
                        "feed": {
                            "id": feed.id,
                            "title": feed.title,
                        },
                        "route": {
                            "id": route.id,
                            "name": route.name,
                        },
                        "channel": {
                            "id": channel.id,
                            "kind": channel.kind.as_str(),
                        },
                        "destination": {
                            "id": destination.id,
                            "name": destination.name,
                        },
                        "status_code": status_code,
                        "delivered_at": completed_now,
                    }))?;
                    plugin_events.push(NewPluginEvent {
                        plugin_id: plugin_id.clone(),
                        event: "on_delivered".to_string(),
                        idempotency_key,
                        payload_json,
                    });
                }
                self.inner
                    .db
                    .mark_task_delivered_with_events(
                        task.id,
                        completed_now,
                        status_code,
                        checkpoint.as_ref(),
                        diagnostic.as_deref(),
                        &plugin_events,
                    )
                    .await?;
                if !plugin_events.is_empty() {
                    self.notify_plugin_events();
                }
                self.record_pacing_after_delivery_limits(
                    &channel.credential_group_key,
                    effective_min_interval,
                    effective_jitter_max,
                    completed_now,
                );
                info!(
                    task_id = task.id,
                    feed_id,
                    route_id = task.route_id,
                    channel_id = channel.id,
                    destination_id = task.destination_id,
                    channel_kind = %channel.kind,
                    attempt = task.attempt_count,
                    status_code,
                    duration_ms,
                    "outbox task delivered"
                );
            }
            DeliveryOutcome::Deferred {
                next_window_at,
                checkpoint,
                diagnostic,
            } => {
                let target_window = next_window_at.max(completed_now.saturating_add(1));
                let diag = format_deferral_diagnostic(
                    &diagnostic,
                    task.attempt_count,
                    task.last_status_code,
                    task.diagnostic_log.as_deref(),
                );
                self.inner
                    .db
                    .mark_task_deferred(task.id, target_window, None, checkpoint.as_ref(), &diag)
                    .await?;
                info!(
                    task_id = task.id,
                    feed_id,
                    route_id = task.route_id,
                    channel_id = channel.id,
                    destination_id = task.destination_id,
                    next_attempt_at = target_window,
                    duration_ms,
                    reason = %diagnostic,
                    "outbox task deferred"
                );
            }
            DeliveryOutcome::PermanentFailure {
                status_code,
                checkpoint,
                diagnostic,
            } => {
                self.inner
                    .db
                    .mark_task_dead_letter(
                        task.id,
                        completed_now,
                        status_code,
                        checkpoint.as_ref(),
                        &diagnostic,
                    )
                    .await?;
                error!(
                    task_id = task.id,
                    feed_id,
                    route_id = task.route_id,
                    channel_id = channel.id,
                    destination_id = task.destination_id,
                    channel_kind = %channel.kind,
                    attempt = task.attempt_count,
                    status_code,
                    duration_ms,
                    diagnostic = %diagnostic,
                    "outbox task permanently failed (dead_letter)"
                );
            }
            DeliveryOutcome::Retry {
                retry_after_secs,
                status_code,
                checkpoint,
                diagnostic,
                cooldown_credential_group,
            } => {
                // Non-penalizing deferral for Notion `202 Accepted` async import polling so
                // `GET /v1/async_tasks/{id}` checks do not consume the 6-error retry budget.
                if status_code == Some(202)
                    && !cooldown_credential_group
                    && completed_now.saturating_sub(task.created_at)
                        < DEFAULT_MAX_ASYNC_POLL_AGE_SECS
                {
                    let poll_delay = i64::try_from(retry_after_secs.unwrap_or(4))
                        .unwrap_or(4)
                        .clamp(1, 60);
                    self.inner
                        .db
                        .mark_task_deferred(
                            task.id,
                            completed_now.saturating_add(poll_delay),
                            Some(202),
                            checkpoint.as_ref(),
                            &diagnostic,
                        )
                        .await?;
                    debug!(
                        task_id = task.id,
                        feed_id,
                        route_id = task.route_id,
                        channel_id = channel.id,
                        destination_id = task.destination_id,
                        status_code = 202,
                        poll_delay_secs = poll_delay,
                        duration_ms,
                        "outbox task deferred for Notion async poll"
                    );
                    return Ok(());
                }

                warn!(
                    task_id = task.id,
                    feed_id,
                    route_id = task.route_id,
                    channel_id = channel.id,
                    destination_id = task.destination_id,
                    channel_kind = %channel.kind,
                    attempt = task.attempt_count,
                    status_code,
                    cooldown = cooldown_credential_group,
                    duration_ms,
                    diagnostic = %diagnostic,
                    "outbox task transient failure; scheduling retry"
                );
                self.handle_transient_retry(
                    task,
                    channel,
                    completed_now,
                    retry_after_secs,
                    status_code,
                    checkpoint.as_ref(),
                    &diagnostic,
                    cooldown_credential_group,
                )
                .await?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_transient_retry(
        &self,
        task: &DeliveryTask,
        channel: &Channel,
        completed_now: i64,
        retry_after_secs: Option<u64>,
        status_code: Option<i32>,
        checkpoint: Option<&DeliveryCheckpoint>,
        diagnostic: &str,
        cooldown_credential_group: bool,
    ) -> AppResult<()> {
        let delay = compute_delivery_retry_delay_secs(task.attempt_count, retry_after_secs);

        if cooldown_credential_group {
            let cooldown_until = completed_now.saturating_add(delay);
            self.inner
                .db
                .set_credential_group_cooldown(&channel.credential_group_key, cooldown_until)
                .await?;
        }

        if task.attempt_count >= self.inner.max_delivery_attempts {
            self.inner
                .db
                .mark_task_dead_letter(task.id, completed_now, status_code, checkpoint, diagnostic)
                .await?;
        } else {
            let next_attempt_at = completed_now.saturating_add(delay);
            self.inner
                .db
                .mark_task_retrying(
                    task.id,
                    next_attempt_at,
                    status_code,
                    checkpoint,
                    diagnostic,
                )
                .await?;
        }

        Ok(())
    }

    async fn apply_unexpected_send_error(
        &self,
        task: &DeliveryTask,
        channel: &Channel,
        completed_now: i64,
        err: AppError,
    ) -> AppResult<()> {
        let diagnostic = err.to_string();
        match err {
            AppError::Validation(_)
            | AppError::BadRequest(_)
            | AppError::Unauthorized(_)
            | AppError::Forbidden(_)
            | AppError::SsrfBlocked(_)
            | AppError::Crypto(_) => {
                self.inner
                    .db
                    .mark_task_dead_letter(task.id, completed_now, None, None, &diagnostic)
                    .await?;
            }
            AppError::RateLimited {
                retry_after_secs, ..
            } => {
                self.handle_transient_retry(
                    task,
                    channel,
                    completed_now,
                    retry_after_secs,
                    Some(429),
                    None,
                    &diagnostic,
                    true,
                )
                .await?;
            }
            _ => {
                self.handle_transient_retry(
                    task,
                    channel,
                    completed_now,
                    None,
                    None,
                    None,
                    &diagnostic,
                    false,
                )
                .await?;
            }
        }
        Ok(())
    }
}

/// Input of [`DeliveryDispatcher::debug_push`].
#[derive(Debug, Clone)]
pub struct DebugPushParams {
    pub destination_id: Option<i64>,
    pub channel_id: Option<i64>,
    pub url: String,
    pub feed_id: Option<i64>,
    pub fingerprint: Option<String>,
    pub fetch_full_content: bool,
    pub use_proxy: bool,
    pub options: RouteOptions,
}

/// Outcome of [`DeliveryDispatcher::debug_push`].
#[derive(Debug, Clone)]
pub struct DebugPushResult {
    pub ok: bool,
    pub message: String,
    pub entry_title: String,
    pub entry_url: Option<String>,
}

/// Handle owning the spawned background scheduler tasks (`poller`, `outbox`, `maintenance`, `plugin_events`).
pub struct SchedulerHandle {
    cancel: CancellationToken,
    poller_handle: JoinHandle<()>,
    outbox_handle: JoinHandle<()>,
    maintenance_handle: JoinHandle<()>,
    plugin_events_handle: JoinHandle<()>,
}

impl fmt::Debug for SchedulerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchedulerHandle")
            .field("is_cancelled", &self.cancel.is_cancelled())
            .finish()
    }
}

impl SchedulerHandle {
    /// Underlying [`CancellationToken`].
    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Signal cancellation without awaiting task completion.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Signal graceful cancellation and await all background loops to exit cleanly.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        let _ = tokio::join!(
            self.poller_handle,
            self.outbox_handle,
            self.maintenance_handle,
            self.plugin_events_handle
        );
    }
}

/// Compute jittered retry delay in seconds for transient outbox delivery failures:
/// - Honors explicit downstream `retry_after_secs` when supplied.
/// - Otherwise applies `min(15 * 2^(attempt - 1), 3600) + jitter`.
pub fn compute_delivery_retry_delay_secs(attempt_count: i64, retry_after_secs: Option<u64>) -> i64 {
    if let Some(ra) = retry_after_secs {
        let base = i64::try_from(ra).unwrap_or(3600).clamp(1, 86_400);
        let jitter = if base >= 10 {
            rand::random_range(0..=(base / 10).min(15))
        } else {
            0
        };
        return base.saturating_add(jitter);
    }

    let shift = u32::try_from(attempt_count.saturating_sub(1).max(0))
        .unwrap_or(16)
        .min(16);
    let exp = (15_i64 << shift).min(3600);
    let jitter_cap = (exp / 5).max(1);
    let jitter = rand::random_range(0..=jitter_cap);
    exp.saturating_add(jitter)
}

fn is_benign_deferral_diagnostic(msg: &str) -> bool {
    msg.starts_with("Route, channel, or destination currently disabled")
        || msg.starts_with("Route delivery window closed")
        || msg.starts_with("Channel hourly quota reached")
        || msg.starts_with("Channel daily quota reached")
        || msg.starts_with("Channel anti-spam pacing window active")
        || msg.starts_with("Awaiting SMTP recipient verification")
        || msg.starts_with("All SMTP recipients are unsubscribed or bounced")
}

fn format_deferral_diagnostic(
    reason: &str,
    prior_attempts: i64,
    prior_status: Option<i32>,
    prior_log: Option<&str>,
) -> String {
    let Some(prior) = prior_log.map(str::trim).filter(|s| !s.is_empty()) else {
        return reason.to_owned();
    };
    let (preserved, had_wrapped_previous) = match prior.rsplit_once(" (previous: ") {
        Some((_, tail)) => (tail.strip_suffix(')').unwrap_or(tail).trim(), true),
        None => (prior, false),
    };
    if preserved.is_empty() {
        return reason.to_owned();
    }
    let has_prior_failure = had_wrapped_previous
        || prior_status.is_some_and(|c| c >= 400)
        || (prior_status.is_none()
            && prior_attempts > 1
            && !is_benign_deferral_diagnostic(preserved));
    if !has_prior_failure {
        return reason.to_owned();
    }
    let snippet: String = preserved.chars().take(240).collect();
    format!("{reason} (previous: {snippet})")
}

fn derive_media_filename(url: &Url, content_type: Option<&str>) -> String {
    let default_ext = match content_type {
        Some("image/jpeg" | "image/jpg") => "jpg",
        Some("image/png") => "png",
        Some("image/gif") => "gif",
        Some("image/webp") => "webp",
        Some("video/mp4") => "mp4",
        Some("video/webm") => "webm",
        Some("audio/mpeg" | "audio/mp3") => "mp3",
        Some("audio/ogg") => "ogg",
        Some("audio/mp4" | "audio/x-m4a") => "m4a",
        Some("application/pdf") => "pdf",
        _ => "bin",
    };

    if let Some(seg) = url
        .path_segments()
        .and_then(|mut s| s.rfind(|part| !part.is_empty()))
    {
        let sanitized: String = seg
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            .take(80)
            .collect();
        let trimmed = sanitized.trim_matches('.');
        if !trimmed.is_empty() {
            if trimmed.contains('.') {
                return trimmed.to_string();
            }
            return format!("{trimmed}.{default_ext}");
        }
    }

    format!("media.{default_ext}")
}
