//! Telegram Bot API 10.4 delivery adapter (`feedcourier.md` Section 五.2).
//!
//! Supports private chats, supergroup forum topics (`message_thread_id`), channels, and
//! custom Local Bot API Server endpoints across three per-route presentation modes:
//! 1. `RichMessage` (`sendRichMessage` via `telegram-rich`, with capability probing and
//!    automatic runtime fallback to `CompactCard` on older `<10.2` servers).
//! 2. `CompactCard` (`sendMessage` HTML summary card bounded to `<= 4096` UTF-16 units).
//! 3. `MediaMode` (strict 3-line minimalist caption, 10-item batching with mid-flight
//!    `CheckpointSink` persistence, URL-first -> zero-disk streaming `multipart/form-data`
//!    anti-hotlink fallback, global concurrency semaphore, and 10 MiB / 50 MiB byte caps).

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use chrono_tz::Tz;
use futures_util::{StreamExt, stream};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue, REFERER, USER_AGENT};
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use telegram_rich::html::{ParseOptions, normalize, parse as parse_rich_html};
use telegram_rich::types::{InputMedia, InputMediaVideo, InputRichMessage, InputRichMessageMedia};
use telegram_rich::{Block, Document, FitOptions, Inline, MediaKind};
use tokio::sync::Semaphore;
use unicode_segmentation::UnicodeSegmentation;
use url::Url;

use crate::channels::hls::{fetch_and_remux_hls_to_mp4, looks_like_m3u8_bytes};
use crate::channels::image_transcode::{
    ImagePayloadDisposition, prepare_telegram_image_payload_for_upload,
};
use crate::channels::media_spool::{
    IN_MEMORY_SPOOL_THRESHOLD, MediaPayload, MediaPayloadBuilder, read_mp4_moov_payload_from_file,
};
use crate::channels::{
    ChannelConfig, ChannelKind, ChannelSender, DeliveryCheckpoint, DeliveryContext,
    DeliveryOutcome, DestinationConfig, TelegramCapabilities, TelegramChannelConfig,
    TelegramDeliveryMode, TelegramDestinationConfig, validate_telegram_api_base_url,
};
use crate::db::models::{AppLocale, Entry, Feed, MediaAttachment, MediaAttachmentKind, now_unix};
use crate::error::{AppError, AppResult};
use crate::ingest::html::{extract_video_posters_from_html, html_to_digest_text, is_hls_media};
use crate::net::ssrf::{SsrfDnsResolver, SsrfPolicy, find_ssrf_blocked_in_error};
use crate::schedule::format_local_timestamp_compact;

/// Default official Telegram Bot API base URL.
pub const DEFAULT_TELEGRAM_API_BASE_URL: &str = "https://api.telegram.org";

/// Global cap on concurrent in-memory media fallback streams/uploads (`feedcourier.md` §五.2).
pub const MAX_CONCURRENT_MEDIA_UPLOADS: usize = 4;

/// Maximum per-batch concurrent media downloads inside a single `MediaMode` delivery.
const BATCH_MEDIA_FETCH_CONCURRENCY: usize = 3;

/// Maximum photo upload size (`10 MiB`) enforced by Telegram Bot API for multipart `Photo`.
pub const MAX_PHOTO_BYTES: usize = 10 * 1024 * 1024;

/// Maximum photo size (`5 MiB`) Telegram Bot API accepts when fetching an image by HTTP URL.
const MAX_URL_PHOTO_BYTES: usize = 5 * 1024 * 1024;

/// Maximum video/audio/document upload size (`50 MiB`) enforced by standard Bot API.
pub const MAX_MEDIA_BYTES: usize = 50 * 1024 * 1024;

/// Maximum video/audio/document upload size (`2000 MiB`, matching TDLib's `4000 × 512 KiB` part
/// limit) unlocked when connected to a self-hosted `telegram-bot-api --local` server.
pub const MAX_LOCAL_MEDIA_BYTES: u64 = 2000 * 1024 * 1024;

/// Maximum static image download size (`200 MiB`) decoded for inline `<= 10 MiB` JPEG `Photo`
/// downscaling on `--local` servers; larger images stream directly as lossless `Document`s up to
/// [`MAX_LOCAL_MEDIA_BYTES`].
pub const MAX_LOCAL_IMAGE_TRANSCODE_SOURCE_BYTES: u64 = 200 * 1024 * 1024;

/// Maximum in-memory `.m3u8` HLS remux output size (`200 MiB`) on `--local` servers so Faststart
/// MP4 box assembly remains RAM-bounded.
pub const MAX_LOCAL_HLS_REMUX_BYTES: usize = 200 * 1024 * 1024;

/// Cumulative multipart payload cap (`45 MiB`) per `sendMediaGroup` HTTP POST so multi-image
/// uploads stay safely below standard `api.telegram.org`'s `50 MiB` request body limit.
pub const MAX_MULTIPART_BATCH_BYTES: usize = 45 * 1024 * 1024;

/// Cumulative multipart payload cap (`1950 MiB`) per `sendMediaGroup` HTTP POST on `--local`
/// Bot API servers so 10-item photo/video albums avoid unnecessary splits.
pub const MAX_LOCAL_MULTIPART_BATCH_BYTES: u64 = 1950 * 1024 * 1024;

/// Maximum adaptive transfer/upload timeout (`3600s` = `1h`) for multi-hundred-MiB / `2000 MiB`
/// `--local` uploads (while keeping the `30s` per-chunk idle stall cutoff active).
const MAX_ADAPTIVE_TRANSFER_TIMEOUT: Duration = Duration::from_secs(3600);

/// Effective upload/download byte caps resolved for a Telegram channel (`50 MiB` standard vs.
/// `2000 MiB` self-hosted `telegram-bot-api --local`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelegramTransferLimits {
    pub local_large_files: bool,
    pub max_media_bytes: u64,
    pub max_image_transcode_source_bytes: u64,
    pub max_multipart_batch_bytes: u64,
    pub max_hls_remux_bytes: usize,
}

impl TelegramTransferLimits {
    /// Standard official `https://api.telegram.org` (and non-`--local` proxy) limits (`50 MiB`).
    pub const fn standard() -> Self {
        Self {
            local_large_files: false,
            max_media_bytes: MAX_MEDIA_BYTES as u64,
            max_image_transcode_source_bytes: MAX_MEDIA_BYTES as u64,
            max_multipart_batch_bytes: MAX_MULTIPART_BATCH_BYTES as u64,
            max_hls_remux_bytes: MAX_MEDIA_BYTES,
        }
    }

    /// Self-hosted `telegram-bot-api --local` limits (`2000 MiB`).
    pub const fn local_bot_api() -> Self {
        Self {
            local_large_files: true,
            max_media_bytes: MAX_LOCAL_MEDIA_BYTES,
            max_image_transcode_source_bytes: MAX_LOCAL_IMAGE_TRANSCODE_SOURCE_BYTES,
            max_multipart_batch_bytes: MAX_LOCAL_MULTIPART_BATCH_BYTES,
            max_hls_remux_bytes: MAX_LOCAL_HLS_REMUX_BYTES,
        }
    }

    /// Select limits based on detected `supports_local_large_files` flag.
    pub const fn for_local_mode(enabled: bool) -> Self {
        if enabled {
            Self::local_bot_api()
        } else {
            Self::standard()
        }
    }
}

/// Maximum Telegram text message length in UTF-16 code units.
pub const MAX_MESSAGE_UTF16_UNITS: usize = 4096;

/// Maximum Telegram media caption length in UTF-16 code units.
pub const MAX_CAPTION_UTF16_UNITS: usize = 1024;

/// Maximum items allowed in a single Telegram `sendMediaGroup` call.
pub const MEDIA_GROUP_BATCH_SIZE: usize = 10;

/// Maximum redirect hops followed when streaming fallback media.
const MAX_MEDIA_REDIRECT_HOPS: usize = 5;

/// Default HTTP timeout for JSON Bot API requests (`45s`).
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(45);

/// Generous HTTP timeout for large multipart file/album uploads (`180s`).
const MULTIPART_UPLOAD_TIMEOUT: Duration = Duration::from_secs(180);

/// Overall transfer ceiling (`180s`) for `DefaultMediaStreamFetcher`.
const MEDIA_STREAM_TOTAL_TIMEOUT: Duration = Duration::from_secs(180);

/// Per-chunk idle stall timeout (`30s`) for `DefaultMediaStreamFetcher`.
const MEDIA_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// TTL for caching hosts whose media URLs failed Telegram's remote URL fetch (`6 hours`).
const URL_BYPASS_HOST_TTL: Duration = Duration::from_secs(6 * 3600);

/// Maximum distinct hostnames retained in the URL-fetch negative bypass cache.
const MAX_URL_BYPASS_HOSTS: usize = 1024;

/// Short in-place backoff before retrying a transiently failed media download once.
const DEFAULT_MEDIA_ITEM_RETRY_BACKOFF: Duration = Duration::from_millis(1500);

/// Process-wide semaphore capping concurrent media fallback streams at `4`.
static GLOBAL_MEDIA_UPLOAD_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_MEDIA_UPLOADS)));

/// In-memory streamed media buffer returned by [`MediaStreamFetcher::fetch_media`].
#[derive(Debug, Clone)]
pub struct FetchedMedia {
    pub bytes: Bytes,
    pub content_type: Option<String>,
    pub filename: String,
}

/// Hybrid memory/disk streamed media payload returned by [`MediaStreamFetcher::fetch_media_spooled`].
#[derive(Debug, Clone)]
pub struct FetchedMediaPayload {
    pub payload: MediaPayload,
    pub content_type: Option<String>,
    pub filename: String,
}

/// Extracted video dimensions and duration for Telegram `sendVideo` / `InputMediaVideo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoMetadata {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_secs: Option<u32>,
}

/// Injectable streaming media downloader used when Telegram fails to fetch an anti-hotlinked URL.
///
/// Wave 3 injects `ProtectedHttpClient` via [`TelegramSender::with_media_fetcher`].
#[async_trait]
pub trait MediaStreamFetcher: Send + Sync {
    async fn fetch_media(
        &self,
        url: &str,
        max_bytes: usize,
        use_proxy: bool,
    ) -> AppResult<FetchedMedia>;

    /// Stream media up to `max_bytes` (`u64`, supporting up to `2000 MiB` on `--local` Bot API
    /// servers) into a hybrid memory/disk [`MediaPayload`] while periodically renewing
    /// `checkpoint_sink`. Defaults to delegating to [`Self::fetch_media`] for test doubles.
    async fn fetch_media_spooled(
        &self,
        url: &str,
        max_bytes: u64,
        use_proxy: bool,
        _timeout: Duration,
        _checkpoint_sink: Option<&dyn crate::channels::CheckpointSink>,
    ) -> AppResult<FetchedMediaPayload> {
        let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        let fetched = self.fetch_media(url, cap, use_proxy).await?;
        Ok(FetchedMediaPayload {
            payload: MediaPayload::Memory(fetched.bytes),
            content_type: fetched.content_type,
            filename: fetched.filename,
        })
    }
}

/// Default `reqwest`-backed [`MediaStreamFetcher`] with scheme/DNS SSRF checks,
/// hop-by-hop redirect validation, origin `Referer` injection, and streaming byte caps.
#[derive(Debug, Clone)]
pub struct DefaultMediaStreamFetcher {
    direct_client: reqwest::Client,
    proxy_url: Option<String>,
    proxied_client: Arc<RwLock<Option<(String, Duration, reqwest::Client)>>>,
    allow_private_for_tests: bool,
    spool_dir: PathBuf,
    in_memory_threshold: usize,
}

impl Default for DefaultMediaStreamFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultMediaStreamFetcher {
    /// Construct a default SSRF-guarded media stream fetcher.
    pub fn new() -> Self {
        Self::build(None, false)
    }

    /// Construct a fetcher with an optional outbound HTTP/SOCKS5 proxy URL.
    pub fn with_proxy(proxy_url: Option<String>) -> Self {
        Self::build(proxy_url, false)
    }

    /// Override private/loopback IP blocking for local integration tests (metadata `169.254.169.254`
    /// remains unconditionally blocked).
    pub fn with_allow_private_for_tests(mut self, allow: bool) -> Self {
        self.allow_private_for_tests = allow;
        self
    }

    /// Override temporary spool directory (primarily for integration tests).
    pub fn with_spool_dir(mut self, spool_dir: PathBuf) -> Self {
        self.spool_dir = spool_dir;
        self
    }

    /// Override in-memory spill threshold (primarily for integration tests).
    pub fn with_in_memory_threshold(mut self, threshold: usize) -> Self {
        self.in_memory_threshold = threshold;
        self
    }

    fn build(proxy_url: Option<String>, allow_private_for_tests: bool) -> Self {
        let direct_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(MEDIA_STREAM_TOTAL_TIMEOUT)
            .connect_timeout(Duration::from_secs(15))
            .build()
            .expect("reqwest client builder must succeed");
        Self {
            direct_client,
            proxy_url,
            proxied_client: Arc::new(RwLock::new(None)),
            allow_private_for_tests,
            spool_dir: std::env::temp_dir().join("feedcourier_tmp_media"),
            in_memory_threshold: IN_MEMORY_SPOOL_THRESHOLD,
        }
    }

    fn client_for(&self, use_proxy: bool) -> AppResult<reqwest::Client> {
        if use_proxy {
            let raw_proxy = self
                .proxy_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::Validation(
                        "use_proxy is enabled, but no global OUTBOUND_PROXY is configured"
                            .to_owned(),
                    )
                })?;
            if let Ok(guard) = self.proxied_client.read()
                && let Some((cached_proxy, cached_timeout, client)) = guard.as_ref()
                && cached_proxy == raw_proxy
                && *cached_timeout == MEDIA_STREAM_TOTAL_TIMEOUT
            {
                return Ok(client.clone());
            }
            let proxy = reqwest::Proxy::all(raw_proxy)
                .map_err(|err| AppError::Config(format!("invalid outbound proxy URL: {err}")))?;
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(MEDIA_STREAM_TOTAL_TIMEOUT)
                .connect_timeout(Duration::from_secs(15))
                .proxy(proxy)
                .build()
                .map_err(|err| AppError::Upstream(format!("proxy client build error: {err}")))?;
            if let Ok(mut guard) = self.proxied_client.write() {
                if let Some((cached_proxy, cached_timeout, existing)) = guard.as_ref()
                    && cached_proxy == raw_proxy
                    && *cached_timeout == MEDIA_STREAM_TOTAL_TIMEOUT
                {
                    return Ok(existing.clone());
                }
                *guard = Some((
                    raw_proxy.to_owned(),
                    MEDIA_STREAM_TOTAL_TIMEOUT,
                    client.clone(),
                ));
            }
            return Ok(client);
        }
        Ok(self.direct_client.clone())
    }

    async fn validate_media_url(&self, parsed: &Url) -> AppResult<()> {
        match parsed.scheme() {
            "http" | "https" => {}
            other => {
                return Err(AppError::SsrfBlocked(format!(
                    "unsupported media URL scheme '{other}'"
                )));
            }
        }

        let Some(host) = parsed.host_str() else {
            return Err(AppError::Validation("media URL missing host".to_owned()));
        };
        let normalized_host = host.trim_start_matches('[').trim_end_matches(']');

        if let Ok(ip) = normalized_host.parse::<IpAddr>() {
            check_ip_allowed(ip, self.allow_private_for_tests)?;
            return Ok(());
        }

        let port = parsed.port_or_known_default().unwrap_or(80);
        let addrs = tokio::net::lookup_host((normalized_host, port))
            .await
            .map_err(|err| {
                AppError::Upstream(format!(
                    "DNS resolution failed for '{normalized_host}': {err}"
                ))
            })?;

        let mut resolved_any = false;
        for sock_addr in addrs {
            resolved_any = true;
            check_ip_allowed(sock_addr.ip(), self.allow_private_for_tests)?;
        }
        if !resolved_any {
            return Err(AppError::Upstream(format!(
                "DNS resolution returned no addresses for '{normalized_host}'"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl MediaStreamFetcher for DefaultMediaStreamFetcher {
    async fn fetch_media(
        &self,
        url: &str,
        max_bytes: usize,
        use_proxy: bool,
    ) -> AppResult<FetchedMedia> {
        let mut current = Url::parse(url.trim())?;
        let client = self.client_for(use_proxy)?;

        for hop in 0..=MAX_MEDIA_REDIRECT_HOPS {
            self.validate_media_url(&current).await?;

            let mut headers = HeaderMap::new();
            headers.insert(
                USER_AGENT,
                HeaderValue::from_static("Mozilla/5.0 (compatible; FeedCourier/0.2)"),
            );
            headers.insert(
                ACCEPT,
                HeaderValue::from_static("image/*,video/*,audio/*,*/*;q=0.8"),
            );
            if let Some(host) = current.host_str() {
                let origin = match current.port() {
                    Some(port) => format!("{}://{host}:{port}/", current.scheme()),
                    None => format!("{}://{host}/", current.scheme()),
                };
                if let Ok(referer) = HeaderValue::from_str(&origin) {
                    headers.insert(REFERER, referer);
                }
            }

            let resp = client
                .get(current.clone())
                .headers(headers)
                .send()
                .await
                .map_err(|err| AppError::Upstream(format!("media fetch failed: {err}")))?;

            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_MEDIA_REDIRECT_HOPS {
                    return Err(AppError::Upstream(format!(
                        "media fetch exceeded {MAX_MEDIA_REDIRECT_HOPS} redirect hops"
                    )));
                }
                let loc = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        AppError::Upstream("redirect response missing Location header".to_owned())
                    })?;
                current = current.join(loc)?;
                continue;
            }

            if !status.is_success() {
                return Err(AppError::Upstream(format!(
                    "media origin returned HTTP {}",
                    status.as_u16()
                )));
            }

            if let Some(declared_len) = resp.content_length()
                && declared_len > max_bytes as u64
            {
                return Err(AppError::Validation(format!(
                    "media Content-Length ({declared_len} bytes) exceeds cap ({max_bytes} bytes)"
                )));
            }

            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|ct| {
                    ct.split(';')
                        .next()
                        .unwrap_or(ct)
                        .trim()
                        .to_ascii_lowercase()
                })
                .filter(|ct| !ct.is_empty());

            let filename = derive_filename(&current, content_type.as_deref());
            let initial_cap = resp
                .content_length()
                .and_then(|len| usize::try_from(len).ok())
                .map(|len| len.min(max_bytes))
                .unwrap_or(64 * 1024);

            let mut buf = BytesMut::with_capacity(initial_cap);
            let mut stream = resp.bytes_stream();
            loop {
                let next_chunk =
                    match tokio::time::timeout(MEDIA_STREAM_IDLE_TIMEOUT, stream.next()).await {
                        Ok(item) => item,
                        Err(_) => {
                            return Err(AppError::Upstream(format!(
                                "media stream idle read timeout after {}s",
                                MEDIA_STREAM_IDLE_TIMEOUT.as_secs()
                            )));
                        }
                    };
                let Some(chunk_res) = next_chunk else {
                    break;
                };
                let chunk = chunk_res
                    .map_err(|err| AppError::Upstream(format!("media stream read error: {err}")))?;
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(AppError::Validation(format!(
                        "streamed media exceeded cap of {max_bytes} bytes"
                    )));
                }
                buf.extend_from_slice(&chunk);
            }

            if buf.is_empty() {
                return Err(AppError::Upstream(
                    "streamed media body is empty".to_owned(),
                ));
            }

            return Ok(FetchedMedia {
                bytes: buf.freeze(),
                content_type,
                filename,
            });
        }

        Err(AppError::Upstream("media redirect loop".to_owned()))
    }

    async fn fetch_media_spooled(
        &self,
        url: &str,
        max_bytes: u64,
        use_proxy: bool,
        timeout: Duration,
        checkpoint_sink: Option<&dyn crate::channels::CheckpointSink>,
    ) -> AppResult<FetchedMediaPayload> {
        let mut current = Url::parse(url.trim())?;
        let client = self.client_for(use_proxy)?;

        for hop in 0..=MAX_MEDIA_REDIRECT_HOPS {
            self.validate_media_url(&current).await?;

            let mut headers = HeaderMap::new();
            headers.insert(
                USER_AGENT,
                HeaderValue::from_static("Mozilla/5.0 (compatible; FeedCourier/0.2)"),
            );
            headers.insert(
                ACCEPT,
                HeaderValue::from_static("image/*,video/*,audio/*,*/*;q=0.8"),
            );
            if let Some(host) = current.host_str() {
                let origin = match current.port() {
                    Some(port) => format!("{}://{host}:{port}/", current.scheme()),
                    None => format!("{}://{host}/", current.scheme()),
                };
                if let Ok(referer) = HeaderValue::from_str(&origin) {
                    headers.insert(REFERER, referer);
                }
            }

            let resp = client
                .get(current.clone())
                .timeout(timeout)
                .headers(headers)
                .send()
                .await
                .map_err(|err| AppError::Upstream(format!("media fetch failed: {err}")))?;

            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_MEDIA_REDIRECT_HOPS {
                    return Err(AppError::Upstream(format!(
                        "media fetch exceeded {MAX_MEDIA_REDIRECT_HOPS} redirect hops"
                    )));
                }
                let loc = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        AppError::Upstream("redirect response missing Location header".to_owned())
                    })?;
                current = current.join(loc)?;
                continue;
            }

            if !status.is_success() {
                return Err(AppError::Upstream(format!(
                    "media origin returned HTTP {}",
                    status.as_u16()
                )));
            }

            if let Some(declared_len) = resp.content_length()
                && declared_len > max_bytes
            {
                return Err(AppError::Validation(format!(
                    "media Content-Length ({declared_len} bytes) exceeds cap ({max_bytes} bytes)"
                )));
            }

            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|ct| {
                    ct.split(';')
                        .next()
                        .unwrap_or(ct)
                        .trim()
                        .to_ascii_lowercase()
                })
                .filter(|ct| !ct.is_empty());

            let filename = derive_filename(&current, content_type.as_deref());
            let mut builder = MediaPayloadBuilder::new(self.spool_dir.clone(), max_bytes)
                .with_in_memory_threshold(self.in_memory_threshold);
            let mut stream = resp.bytes_stream();
            let mut last_lease_renewal = Instant::now();
            const LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

            loop {
                let next_chunk =
                    match tokio::time::timeout(MEDIA_STREAM_IDLE_TIMEOUT, stream.next()).await {
                        Ok(item) => item,
                        Err(_) => {
                            return Err(AppError::Upstream(format!(
                                "media stream idle read timeout after {}s",
                                MEDIA_STREAM_IDLE_TIMEOUT.as_secs()
                            )));
                        }
                    };
                let Some(chunk_res) = next_chunk else {
                    break;
                };
                let chunk = chunk_res
                    .map_err(|err| AppError::Upstream(format!("media stream read error: {err}")))?;
                builder.push_chunk(&chunk).await?;
                if let Some(sink) = checkpoint_sink
                    && last_lease_renewal.elapsed() >= LEASE_HEARTBEAT_INTERVAL
                {
                    let _ = sink.renew_lease().await;
                    last_lease_renewal = Instant::now();
                }
            }

            let payload = builder.finish().await?;
            if payload.is_empty() {
                return Err(AppError::Upstream(
                    "streamed media body is empty".to_owned(),
                ));
            }

            return Ok(FetchedMediaPayload {
                payload,
                content_type,
                filename,
            });
        }

        Err(AppError::Upstream("media redirect loop".to_owned()))
    }
}

/// Telegram Bot API 10.4 channel adapter.
#[derive(Clone)]
pub struct TelegramSender {
    api_client: reqwest::Client,
    proxy_url: Option<String>,
    proxied_client: Arc<RwLock<Option<(String, Duration, reqwest::Client)>>>,
    media_fetcher: Arc<dyn MediaStreamFetcher>,
    upload_semaphore: Arc<Semaphore>,
    per_host_fetch_semaphores: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
    url_bypass_hosts: Arc<Mutex<HashMap<String, Instant>>>,
    max_delivery_attempts: i64,
    media_retry_backoff: Duration,
    locale: AppLocale,
    ssrf_policy: Arc<RwLock<SsrfPolicy>>,
    ssrf_resolver: SsrfDnsResolver,
}

impl std::fmt::Debug for TelegramSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramSender")
            .field("has_proxy", &self.proxy_url.is_some())
            .field("locale", &self.locale)
            .field(
                "available_upload_permits",
                &self.upload_semaphore.available_permits(),
            )
            .finish()
    }
}

impl Default for TelegramSender {
    fn default() -> Self {
        Self::new()
    }
}

impl TelegramSender {
    /// Create a `TelegramSender` using [`DefaultMediaStreamFetcher`] and the global 2-permit semaphore.
    pub fn new() -> Self {
        Self::with_media_fetcher(Arc::new(DefaultMediaStreamFetcher::new()))
    }

    /// Create a `TelegramSender` injecting a custom [`MediaStreamFetcher`] (e.g. `ProtectedHttpClient`
    /// in Wave 3 or deterministic mocks in tests).
    pub fn with_media_fetcher(media_fetcher: Arc<dyn MediaStreamFetcher>) -> Self {
        Self::with_proxy_and_fetcher(None, media_fetcher)
    }

    /// Create a `TelegramSender` with an optional outbound proxy URL, custom [`MediaStreamFetcher`],
    /// and a strict default [`SsrfPolicy`] blocking private/loopback/metadata endpoints.
    pub fn with_proxy_and_fetcher(
        proxy_url: Option<String>,
        media_fetcher: Arc<dyn MediaStreamFetcher>,
    ) -> Self {
        let ssrf_policy = Arc::new(RwLock::new(SsrfPolicy::default()));
        let ssrf_resolver = SsrfDnsResolver::new(Arc::clone(&ssrf_policy));
        Self::with_ssrf(proxy_url, media_fetcher, ssrf_policy, ssrf_resolver)
    }

    /// Create a `TelegramSender` sharing a live hot-reloaded [`SsrfPolicy`] and connect-time
    /// [`SsrfDnsResolver`] (e.g. from [`crate::net::ProtectedHttpClient`]).
    pub fn with_ssrf(
        proxy_url: Option<String>,
        media_fetcher: Arc<dyn MediaStreamFetcher>,
        ssrf_policy: Arc<RwLock<SsrfPolicy>>,
        ssrf_resolver: SsrfDnsResolver,
    ) -> Self {
        let api_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(ssrf_resolver.clone()))
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .connect_timeout(Duration::from_secs(15))
            .build()
            .expect("Telegram reqwest client must build");
        Self {
            api_client,
            proxy_url,
            proxied_client: Arc::new(RwLock::new(None)),
            media_fetcher,
            upload_semaphore: Arc::clone(&GLOBAL_MEDIA_UPLOAD_SEMAPHORE),
            per_host_fetch_semaphores: Arc::new(Mutex::new(HashMap::new())),
            url_bypass_hosts: Arc::new(Mutex::new(HashMap::new())),
            max_delivery_attempts: 6,
            media_retry_backoff: DEFAULT_MEDIA_ITEM_RETRY_BACKOFF,
            locale: AppLocale::En,
            ssrf_policy,
            ssrf_resolver,
        }
    }

    /// Replace this sender's SSRF policy with a custom allowlist (e.g. `&["127.0.0.1/32"]` in tests).
    pub fn with_ssrf_allowlist(self, entries: &[&str]) -> AppResult<Self> {
        let owned: Vec<String> = entries.iter().map(|s| (*s).to_owned()).collect();
        let policy = Arc::new(RwLock::new(SsrfPolicy::from_allowlist(&owned)?));
        let resolver = SsrfDnsResolver::new(Arc::clone(&policy));
        let mut rebuilt = Self::with_ssrf(self.proxy_url, self.media_fetcher, policy, resolver)
            .with_locale(self.locale);
        rebuilt.per_host_fetch_semaphores = self.per_host_fetch_semaphores;
        rebuilt.url_bypass_hosts = self.url_bypass_hosts;
        rebuilt.max_delivery_attempts = self.max_delivery_attempts;
        rebuilt.media_retry_backoff = self.media_retry_backoff;
        Ok(rebuilt)
    }

    /// Obtain a 1-permit semaphore scoped to `raw_url`'s lowercase hostname so concurrent media
    /// downloads serialize cleanly per origin host (preventing per-IP multi-connection throttling
    /// on reverse proxies such as `i.pixiv.re`) while still downloading distinct hosts in parallel.
    fn host_fetch_semaphore(&self, raw_url: &str) -> Option<Arc<Semaphore>> {
        let host = normalized_url_host(raw_url)?;
        let Ok(mut guard) = self.per_host_fetch_semaphores.lock() else {
            return None;
        };
        if let Some(sem) = guard.get(&host) {
            return Some(Arc::clone(sem));
        }
        if guard.len() >= MAX_URL_BYPASS_HOSTS {
            guard.retain(|_, sem| Arc::strong_count(sem) > 1 || sem.available_permits() == 0);
        }
        let sem = Arc::new(Semaphore::new(1));
        guard.insert(host, Arc::clone(&sem));
        Some(sem)
    }

    /// Override fallback `max_delivery_attempts` when no `CheckpointSink` is attached.
    pub fn with_max_delivery_attempts(mut self, max_attempts: i64) -> Self {
        self.max_delivery_attempts = max_attempts.max(1);
        self
    }

    /// Override the short in-place retry backoff before retrying a transiently failed media fetch.
    pub fn with_media_retry_backoff(mut self, backoff: Duration) -> Self {
        self.media_retry_backoff = backoff;
        self
    }

    fn effective_max_attempts(&self, ctx: &DeliveryContext<'_>) -> i64 {
        ctx.checkpoint_sink
            .map(|sink| sink.max_delivery_attempts())
            .unwrap_or(self.max_delivery_attempts)
            .max(1)
    }

    fn is_host_url_bypassed(&self, raw_url: &str) -> bool {
        let Some(host) = normalized_url_host(raw_url) else {
            return false;
        };
        let Ok(mut guard) = self.url_bypass_hosts.lock() else {
            return false;
        };
        let now = Instant::now();
        if let Some(&expires_at) = guard.get(&host) {
            if expires_at > now {
                return true;
            }
            guard.remove(&host);
        }
        false
    }

    fn record_url_bypass_hosts(&self, items: &[&MediaAttachment]) {
        let Ok(mut guard) = self.url_bypass_hosts.lock() else {
            return;
        };
        let now = Instant::now();
        let expires_at = now + URL_BYPASS_HOST_TTL;
        guard.retain(|_, exp| *exp > now);
        for item in items {
            if let Some(host) = normalized_url_host(item.url.trim()) {
                if guard.len() >= MAX_URL_BYPASS_HOSTS
                    && !guard.contains_key(&host)
                    && let Some(oldest) = guard
                        .iter()
                        .min_by_key(|(_, exp)| *exp)
                        .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                }
                guard.insert(host, expires_at);
            }
        }
    }

    /// Set the delivery template locale on this `TelegramSender` (builder style).
    pub fn with_locale(mut self, locale: AppLocale) -> Self {
        self.locale = locale;
        self
    }

    /// Update the active delivery template locale.
    pub fn set_locale(&mut self, locale: AppLocale) {
        self.locale = locale;
    }

    /// Current delivery template locale.
    pub const fn locale(&self) -> AppLocale {
        self.locale
    }

    async fn validated_bot_client(
        &self,
        cfg: &TelegramChannelConfig,
        method_url: &str,
        use_proxy: bool,
    ) -> AppResult<reqwest::Client> {
        if let Some(raw_base) = cfg
            .api_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_telegram_api_base_url(raw_base)?;
        }

        let parsed = Url::parse(method_url)?;
        let active_proxy = if use_proxy {
            let raw = self
                .proxy_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::Validation(
                        "use_proxy is enabled, but no global OUTBOUND_PROXY is configured"
                            .to_owned(),
                    )
                })?;
            Some(raw)
        } else {
            None
        };

        let remote_proxy_dns = match active_proxy {
            Some(raw_proxy) => {
                let parsed_proxy = Url::parse(raw_proxy).map_err(|err| {
                    AppError::Config(format!("invalid Telegram proxy URL '{raw_proxy}': {err}"))
                })?;
                match parsed_proxy.scheme() {
                    "http" | "https" | "socks5h" | "socks4a" => true,
                    "socks5" | "socks4" => false,
                    other => {
                        return Err(AppError::Config(format!(
                            "unsupported Telegram proxy scheme '{other}'"
                        )));
                    }
                }
            }
            None => false,
        };

        {
            let policy = self
                .ssrf_policy
                .read()
                .expect("Telegram SSRF policy RwLock poisoned");
            policy.validate_url_hop(&parsed, remote_proxy_dns)?;
        }

        if let Some(raw_proxy) = active_proxy {
            if !remote_proxy_dns && let Some(host) = parsed.host_str() {
                self.ssrf_resolver.resolve_and_validate(host).await?;
            }
            if let Ok(guard) = self.proxied_client.read()
                && let Some((cached_proxy, cached_timeout, client)) = guard.as_ref()
                && cached_proxy == raw_proxy
                && *cached_timeout == DEFAULT_HTTP_TIMEOUT
            {
                return Ok(client.clone());
            }
            let proxy = reqwest::Proxy::all(raw_proxy)
                .map_err(|err| AppError::Config(format!("invalid Telegram proxy URL: {err}")))?;
            // Do NOT attach `self.ssrf_resolver` here: when a proxy is configured, `reqwest`
            // runs its custom DNS resolver against the *proxy hostname* itself (e.g. local
            // sidecar `http://clash:7890`, `http://localhost:7890`, or `http://host.docker.internal:7890`),
            // which would falsely trip SSRF on the trusted operator-configured proxy. The target
            // Bot API URL was already validated above via `policy.validate_url_hop` and (for
            // local-DNS proxies) `self.ssrf_resolver.resolve_and_validate`, matching
            // `ProtectedHttpClient::ssrf_proxied`.
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(DEFAULT_HTTP_TIMEOUT)
                .connect_timeout(Duration::from_secs(15))
                .proxy(proxy)
                .build()
                .map_err(|err| {
                    AppError::Upstream(format!("Telegram proxy client failed: {err}"))
                })?;
            if let Ok(mut guard) = self.proxied_client.write() {
                if let Some((cached_proxy, cached_timeout, existing)) = guard.as_ref()
                    && cached_proxy == raw_proxy
                    && *cached_timeout == DEFAULT_HTTP_TIMEOUT
                {
                    return Ok(existing.clone());
                }
                *guard = Some((raw_proxy.to_owned(), DEFAULT_HTTP_TIMEOUT, client.clone()));
            }
            return Ok(client);
        }

        Ok(self.api_client.clone())
    }

    /// Probe a Bot API endpoint (`getMe` + dry-run `sendRichMessage` `{}` check) without sending a chat message.
    pub async fn probe_capabilities(
        &self,
        cfg: &TelegramChannelConfig,
        use_proxy: bool,
    ) -> AppResult<TelegramCapabilities> {
        let get_me_url = api_method_url(cfg, "getMe");
        let client = self
            .validated_bot_client(cfg, &get_me_url, use_proxy)
            .await?;

        let me_resp = client
            .get(&get_me_url)
            .send()
            .await
            .map_err(|err| map_tg_reqwest_error("Telegram getMe request failed", err))?;

        if me_resp.status().is_redirection() {
            return Err(AppError::SsrfBlocked(format!(
                "Telegram Bot API redirect (HTTP {}) is disallowed",
                me_resp.status().as_u16()
            )));
        }

        let me_status = me_resp.status().as_u16();
        let me_body: TgApiResponse<TgUser> = me_resp.json().await.map_err(|err| {
            AppError::Upstream(format!(
                "invalid Telegram getMe JSON (HTTP {me_status}): {err}"
            ))
        })?;

        if !me_body.ok {
            let code = me_body.error_code.unwrap_or(i32::from(me_status));
            let desc = me_body
                .description
                .unwrap_or_else(|| format!("HTTP {me_status}"));
            return match code {
                401 => Err(AppError::Unauthorized(format!(
                    "Telegram bot token unauthorized: {desc}"
                ))),
                404 => Err(AppError::NotFound(format!(
                    "Telegram bot token or endpoint not found: {desc}"
                ))),
                429 => Err(AppError::RateLimited {
                    message: format!("Telegram getMe rate limited: {desc}"),
                    retry_after_secs: me_body.parameters.and_then(|p| p.retry_after),
                }),
                _ => Err(AppError::Upstream(format!(
                    "Telegram getMe failed ({code}): {desc}"
                ))),
            };
        }

        let (bot_username, bot_first_name) = match me_body.result {
            Some(u) => (u.username, u.first_name),
            None => (None, None),
        };

        // Probe `sendRichMessage` with empty JSON `{}`:
        // - Bot API 10.2+ / 10.4 validates parameters and replies `400 Bad Request: chat_id is empty`
        // - Older Local Bot API Server `<10.2` replies `404 Not Found` / unknown method
        let rich_url = api_method_url(cfg, "sendRichMessage");
        let probe_resp = client
            .post(&rich_url)
            .json(&json!({}))
            .send()
            .await
            .map_err(|err| map_tg_reqwest_error("Telegram sendRichMessage probe failed", err))?;

        if probe_resp.status().is_redirection() {
            return Err(AppError::SsrfBlocked(format!(
                "Telegram Bot API redirect (HTTP {}) is disallowed",
                probe_resp.status().as_u16()
            )));
        }

        let probe_status = probe_resp.status().as_u16();
        let probe_json: Option<TgApiResponse<Value>> = probe_resp.json().await.ok();
        let err_code = probe_json
            .as_ref()
            .and_then(|b| b.error_code)
            .unwrap_or(i32::from(probe_status));
        let desc = probe_json
            .as_ref()
            .and_then(|b| b.description.clone())
            .unwrap_or_else(|| format!("HTTP {probe_status}"));

        if err_code == 429 {
            return Err(AppError::RateLimited {
                message: format!("Telegram probe rate limited: {desc}"),
                retry_after_secs: probe_json
                    .and_then(|b| b.parameters)
                    .and_then(|p| p.retry_after),
            });
        }
        if err_code == 401 {
            return Err(AppError::Unauthorized(format!(
                "Telegram bot token rejected: {desc}"
            )));
        }

        let (supports_rich_message, bot_api_version, fallback_reason) =
            if is_rich_method_unsupported(err_code, &desc) {
                (
                    false,
                    Some("<10.2".to_owned()),
                    Some(format!(
                        "Target Bot API server does not support sendRichMessage ({desc}); rich_message routes will degrade to compact_card."
                    )),
                )
            } else {
                (true, Some("10.4".to_owned()), None)
            };

        let supports_local_large_files = match self.probe_local_file_mode(&client, cfg).await {
            Ok(supported) => supported,
            Err(err @ AppError::Unauthorized(_)) | Err(err @ AppError::SsrfBlocked(_)) => {
                return Err(err);
            }
            Err(err) => {
                tracing::debug!(
                    error = %err,
                    "Telegram local-mode capability probe inconclusive; defaulting to standard 50 MiB limit"
                );
                false
            }
        };

        Ok(TelegramCapabilities {
            supports_rich_message,
            supports_local_large_files: Some(supports_local_large_files),
            bot_api_version,
            bot_username,
            bot_first_name,
            probed_at: Some(now_unix()),
            fallback_reason,
        })
    }

    /// Non-destructively probe whether `cfg.api_base_url` is a self-hosted
    /// `tdlib/telegram-bot-api` started with `--local` (`2000 MiB` upload cap):
    ///
    /// - Default `https://api.telegram.org` immediately returns `Ok(false)` (zero extra request).
    /// - Custom endpoints receive `POST /bot<TOKEN>/setChatPhoto` with `chat_id = 0` and
    ///   `photo = "file:///__feedcourier_local_probe__"`:
    ///   - In `tdlib/telegram-bot-api` (`Client.cpp`), `get_input_file(..., force_file = true)`
    ///     parses `file:/` **only** when `local_mode_ == true` and then proceeds to `check_chat(0)`,
    ///     returning `400 Bad Request: chat not found` (`Ok(true)`).
    ///   - Cloud `api.telegram.org`, reverse proxies to `api.telegram.org`, and non-`--local`
    ///     servers reject `file:/` upfront with `400 Bad Request: Photo must be uploaded as an InputFile`
    ///     (`Ok(false)`).
    async fn probe_local_file_mode(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
    ) -> AppResult<bool> {
        if !is_custom_api_base_url(cfg) {
            return Ok(false);
        }

        let probe_url = api_method_url(cfg, "setChatPhoto");
        let resp = client
            .post(&probe_url)
            .json(&json!({
                "chat_id": 0,
                "photo": "file:///__feedcourier_local_probe__",
            }))
            .send()
            .await
            .map_err(|err| map_tg_reqwest_error("Telegram local-mode probe failed", err))?;

        if resp.status().is_redirection() {
            return Err(AppError::SsrfBlocked(format!(
                "Telegram Bot API redirect (HTTP {}) is disallowed",
                resp.status().as_u16()
            )));
        }

        let status = resp.status().as_u16();
        let body: Option<TgApiResponse<Value>> = resp.json().await.ok();
        let err_code = body
            .as_ref()
            .and_then(|b| b.error_code)
            .unwrap_or(i32::from(status));
        let desc = body
            .as_ref()
            .and_then(|b| b.description.clone())
            .unwrap_or_else(|| format!("HTTP {status}"));

        if err_code == 429 {
            return Err(AppError::RateLimited {
                message: format!("Telegram local-mode probe rate limited: {desc}"),
                retry_after_secs: body.and_then(|b| b.parameters).and_then(|p| p.retry_after),
            });
        }
        if err_code == 401 {
            return Err(AppError::Unauthorized(format!(
                "Telegram bot token rejected: {desc}"
            )));
        }

        Ok(classify_local_mode_probe_response(err_code, &desc))
    }

    /// Resolve effective transfer size limits for a delivery.
    ///
    /// - Official `https://api.telegram.org` always uses `TelegramTransferLimits::standard()`.
    /// - Channels with cached `supports_local_large_files` honor it immediately with zero extra
    ///   network calls.
    /// - Legacy custom `api_base_url` channels upgraded from `<= v0.3.4` (`None`) only run the
    ///   one-shot lazy `--local` probe when `trigger_lazy_probe` is `true` (e.g. an attachment
    ///   exceeds standard `50 MiB` / `45 MiB` caps), avoiding extra HTTP round-trips on normal
    ///   small deliveries while automatically unlocking `2000 MiB` on demand.
    async fn resolve_effective_transfer_limits(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        ctx: &DeliveryContext<'_>,
        trigger_lazy_probe: bool,
    ) -> (TelegramTransferLimits, Option<Value>) {
        if !is_custom_api_base_url(cfg) {
            return (TelegramTransferLimits::standard(), None);
        }

        let caps_val = ctx.channel.capabilities_value();
        if let Some(local_mode) = caps_val
            .get("supports_local_large_files")
            .and_then(Value::as_bool)
        {
            return (TelegramTransferLimits::for_local_mode(local_mode), None);
        }

        if !trigger_lazy_probe {
            return (TelegramTransferLimits::standard(), None);
        }

        match self.probe_local_file_mode(client, cfg).await {
            Ok(local_mode) => {
                let mut updated = caps_val;
                if let Some(obj) = updated.as_object_mut() {
                    obj.insert("supports_local_large_files".to_owned(), json!(local_mode));
                } else {
                    updated = json!({ "supports_local_large_files": local_mode });
                }
                tracing::info!(
                    channel_id = ctx.channel.id,
                    supports_local_large_files = local_mode,
                    "lazily probed custom Telegram Bot API server local-file capability"
                );
                (
                    TelegramTransferLimits::for_local_mode(local_mode),
                    Some(updated),
                )
            }
            Err(err) => {
                tracing::warn!(
                    channel_id = ctx.channel.id,
                    error = %err,
                    "lazy Telegram local-mode probe failed; defaulting to 50 MiB standard limits for this delivery"
                );
                (TelegramTransferLimits::standard(), None)
            }
        }
    }

    /// Fetch the display name of a target Telegram chat/group/channel via `getChat`
    /// (`title`, else `@username`, else `first_name [last_name]`).
    pub async fn get_chat_name(
        &self,
        cfg: &TelegramChannelConfig,
        chat_id: &str,
        use_proxy: bool,
    ) -> AppResult<Option<String>> {
        let url = api_method_url(cfg, "getChat");
        let client = self.validated_bot_client(cfg, &url, use_proxy).await?;
        let resp = client
            .post(&url)
            .json(&json!({ "chat_id": chat_id.trim() }))
            .send()
            .await
            .map_err(|err| map_tg_reqwest_error("Telegram getChat request failed", err))?;

        if resp.status().is_redirection() {
            return Err(AppError::SsrfBlocked(format!(
                "Telegram Bot API redirect (HTTP {}) is disallowed",
                resp.status().as_u16()
            )));
        }

        let status = resp.status().as_u16();
        let body: TgApiResponse<TgChat> = resp.json().await.map_err(|err| {
            AppError::Upstream(format!(
                "invalid Telegram getChat JSON (HTTP {status}): {err}"
            ))
        })?;
        if !body.ok {
            let code = body.error_code.unwrap_or(i32::from(status));
            let desc = body.description.unwrap_or_else(|| format!("HTTP {status}"));
            return Err(AppError::Upstream(format!(
                "Telegram getChat failed ({code}): {desc}"
            )));
        }

        let name = body.result.and_then(|chat| {
            chat.title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    chat.username
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|u| format!("@{}", u.trim_start_matches('@')))
                })
                .or_else(|| {
                    let first = chat.first_name.as_deref().map(str::trim).unwrap_or("");
                    let last = chat.last_name.as_deref().map(str::trim).unwrap_or("");
                    let full = format!("{first} {last}").trim().to_string();
                    (!full.is_empty()).then_some(full)
                })
        });
        Ok(name)
    }

    async fn send_rich_mode(
        &self,
        ctx: &DeliveryContext<'_>,
        cfg: &TelegramChannelConfig,
        dest: &TelegramDestinationConfig,
    ) -> AppResult<DeliveryOutcome> {
        let existing = extract_telegram_checkpoint(&ctx.checkpoint);
        if !existing.sent_message_ids.is_empty() {
            return Ok(DeliveryOutcome::Delivered {
                status_code: Some(200),
                checkpoint: Some(existing.into_checkpoint()),
                diagnostic: Some("Telegram message already recorded in checkpoint".to_owned()),
                updated_capabilities: None,
            });
        }

        let caps_val = ctx.channel.capabilities_value();
        let cached_unsupported = caps_val.get("supports_rich_message") == Some(&Value::Bool(false));

        if cached_unsupported || existing.degraded_to_compact {
            return self.send_compact_mode(ctx, cfg, dest, true, None).await;
        }

        let client = self
            .validated_bot_client(
                cfg,
                &api_method_url(cfg, "sendRichMessage"),
                ctx.channel.use_proxy,
            )
            .await?;

        let (limits, lazy_caps_update) = self
            .resolve_effective_transfer_limits(&client, cfg, ctx, false)
            .await;

        let mut doc = build_rich_message_document_with_display_options(
            ctx.feed,
            ctx.entry,
            self.locale,
            ctx.timezone,
            &ctx.overrides,
            ctx.route_options.show_read_original,
        );

        let (rich_message, multipart_parts) =
            self.resolve_rich_hls_videos(ctx, &mut doc, limits).await;

        let call_result = if multipart_parts.is_empty() {
            let mut payload = json!({
                "chat_id": dest.chat_id.trim(),
                "rich_message": rich_message,
            });
            if let Some(thread_id) = dest.message_thread_id {
                payload["message_thread_id"] = json!(thread_id);
            }
            self.call_json_single_message(&client, cfg, "sendRichMessage", &payload)
                .await
        } else {
            let total_upload_bytes: u64 =
                multipart_parts.iter().map(|p| p.bytes.len() as u64).sum();
            let upload_timeout = adaptive_transfer_timeout(total_upload_bytes);
            let rich_json = serde_json::to_string(&rich_message)?;
            let mut form = Form::new()
                .text("chat_id", dest.chat_id.trim().to_owned())
                .text("rich_message", rich_json);
            if let Some(thread_id) = dest.message_thread_id {
                form = form.text("message_thread_id", thread_id.to_string());
            }
            let mut build_err: Option<TgCallError> = None;
            for attach in &multipart_parts {
                match build_raw_multipart_part(&attach.bytes, &attach.filename, &attach.mime_type) {
                    Ok(part) => form = form.part(attach.field_name.clone(), part),
                    Err(err) => {
                        build_err = Some(err);
                        break;
                    }
                }
            }
            match build_err {
                Some(err) => Err(err),
                None => {
                    self.call_multipart_single_message(
                        &client,
                        cfg,
                        "sendRichMessage",
                        form,
                        upload_timeout,
                        ctx.checkpoint_sink,
                    )
                    .await
                }
            }
        };

        match call_result {
            Ok(msg_id) => {
                let cp = DeliveryCheckpoint::Telegram {
                    next_batch_offset: 1,
                    sent_message_ids: vec![msg_id],
                    degraded_to_compact: false,
                };
                if let Some(sink) = ctx.checkpoint_sink {
                    sink.save_checkpoint(&cp).await?;
                }
                let mut diag = format!("Telegram sendRichMessage delivered (id={msg_id})");
                if !ctx.overrides.warnings.is_empty() {
                    diag.push_str(" | ");
                    diag.push_str(&ctx.overrides.warnings.join(" | "));
                }
                Ok(DeliveryOutcome::Delivered {
                    status_code: Some(200),
                    checkpoint: Some(cp),
                    diagnostic: Some(diag),
                    updated_capabilities: lazy_caps_update,
                })
            }
            Err(api_err) if api_err.ssrf_blocked.is_some() => Err(api_err.into_app_error()),
            Err(api_err) if api_err.is_rich_method_unsupported() => {
                let bot_username = caps_val
                    .get("bot_username")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let bot_first_name = caps_val
                    .get("bot_first_name")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let supports_local_large_files = lazy_caps_update
                    .as_ref()
                    .and_then(|v| v.get("supports_local_large_files"))
                    .and_then(Value::as_bool)
                    .or_else(|| {
                        caps_val
                            .get("supports_local_large_files")
                            .and_then(Value::as_bool)
                    });
                let updated = TelegramCapabilities {
                    supports_rich_message: false,
                    supports_local_large_files,
                    bot_api_version: Some("<10.2".to_owned()),
                    bot_username,
                    bot_first_name,
                    probed_at: Some(now_unix()),
                    fallback_reason: Some(format!(
                        "Auto-degraded to compact_card because sendRichMessage returned {}: {}",
                        api_err.status_code.unwrap_or(404),
                        api_err.description
                    )),
                };
                tracing::warn!(
                    task_id = ctx.task.id,
                    channel_id = ctx.channel.id,
                    destination_id = ctx.destination.id,
                    status_code = api_err.status_code,
                    error = %api_err.description,
                    "Telegram sendRichMessage unsupported; auto-degrading channel to compact_card"
                );
                let updated_val = serde_json::to_value(updated)?;
                self.send_compact_mode(ctx, cfg, dest, true, Some(updated_val))
                    .await
            }
            Err(api_err) if api_err.is_rich_content_error() => {
                tracing::warn!(
                    task_id = ctx.task.id,
                    channel_id = ctx.channel.id,
                    destination_id = ctx.destination.id,
                    status_code = api_err.status_code,
                    error = %api_err.description,
                    "Telegram sendRichMessage returned 400 content error; falling back once to compact_card"
                );
                self.send_compact_mode(ctx, cfg, dest, true, None).await
            }
            Err(api_err) => Ok(classify_telegram_error(
                api_err,
                Some(existing.into_checkpoint()),
            )),
        }
    }

    async fn send_compact_mode(
        &self,
        ctx: &DeliveryContext<'_>,
        cfg: &TelegramChannelConfig,
        dest: &TelegramDestinationConfig,
        degraded_to_compact: bool,
        updated_capabilities: Option<Value>,
    ) -> AppResult<DeliveryOutcome> {
        let existing = extract_telegram_checkpoint(&ctx.checkpoint);
        if !existing.sent_message_ids.is_empty() {
            return Ok(DeliveryOutcome::Delivered {
                status_code: Some(200),
                checkpoint: Some(existing.into_checkpoint()),
                diagnostic: Some("Telegram compact card already delivered".to_owned()),
                updated_capabilities,
            });
        }

        let client = self
            .validated_bot_client(
                cfg,
                &api_method_url(cfg, "sendMessage"),
                ctx.channel.use_proxy,
            )
            .await?;
        let html_text = format_compact_card_html_with_options(
            ctx.feed,
            ctx.entry,
            self.locale,
            ctx.timezone,
            &ctx.overrides,
        );
        // Link preview intentionally targets the original canonical URL (v0.3.0 Q6) so Telegram
        // fetches the origin site's title/image card rather than a blank short-link redirector.
        let canonical_url = ctx
            .entry
            .canonical_url
            .as_deref()
            .map(str::trim)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"));

        let mut link_preview_options = json!({
            "is_disabled": !ctx.route_options.link_preview,
        });
        if let Some(url) = canonical_url {
            link_preview_options["url"] = json!(url);
        }

        let mut payload = json!({
            "chat_id": dest.chat_id.trim(),
            "text": html_text,
            "parse_mode": "HTML",
            "link_preview_options": link_preview_options,
        });
        if ctx.route_options.show_read_original
            && let Some(reply_markup) =
                build_compact_card_reply_markup(ctx.entry, self.locale, &ctx.overrides)
        {
            payload["reply_markup"] = reply_markup;
        }
        if let Some(thread_id) = dest.message_thread_id {
            payload["message_thread_id"] = json!(thread_id);
        }

        let prior_cp = DeliveryCheckpoint::Telegram {
            next_batch_offset: 0,
            sent_message_ids: Vec::new(),
            degraded_to_compact,
        };

        match self
            .call_json_single_message(&client, cfg, "sendMessage", &payload)
            .await
        {
            Ok(msg_id) => {
                let cp = DeliveryCheckpoint::Telegram {
                    next_batch_offset: 1,
                    sent_message_ids: vec![msg_id],
                    degraded_to_compact,
                };
                if let Some(sink) = ctx.checkpoint_sink {
                    sink.save_checkpoint(&cp).await?;
                }
                let mut diag = if degraded_to_compact {
                    format!("Telegram degraded to compact_card and delivered (id={msg_id})")
                } else {
                    format!("Telegram compact_card delivered (id={msg_id})")
                };
                if !ctx.overrides.warnings.is_empty() {
                    diag.push_str(" | ");
                    diag.push_str(&ctx.overrides.warnings.join(" | "));
                }
                Ok(DeliveryOutcome::Delivered {
                    status_code: Some(200),
                    checkpoint: Some(cp),
                    diagnostic: Some(diag),
                    updated_capabilities,
                })
            }
            Err(api_err) if api_err.ssrf_blocked.is_some() => Err(api_err.into_app_error()),
            Err(api_err) => Ok(classify_telegram_error(api_err, Some(prior_cp))),
        }
    }

    async fn send_media_mode(
        &self,
        ctx: &DeliveryContext<'_>,
        cfg: &TelegramChannelConfig,
        dest: &TelegramDestinationConfig,
    ) -> AppResult<DeliveryOutcome> {
        let mut state = extract_telegram_checkpoint(&ctx.checkpoint);
        let pure_media = !ctx.route_options.show_read_original;

        let media_items: Vec<MediaAttachment> = ctx
            .entry
            .media()
            .into_iter()
            .filter(|m| !m.url.trim().is_empty())
            .collect();

        // Pure-media mode (`show_read_original == false`): skip 0-media entries silently without
        // contacting Telegram so text-only posts never emit fallback text.
        if media_items.is_empty() && pure_media {
            return Ok(DeliveryOutcome::Delivered {
                status_code: None,
                checkpoint: None,
                diagnostic: Some(
                    "Skipped pure-media delivery: entry has no media attachments".to_owned(),
                ),
                updated_capabilities: None,
            });
        }

        let client = self
            .validated_bot_client(
                cfg,
                &api_method_url(cfg, "sendMediaGroup"),
                ctx.channel.use_proxy,
            )
            .await?;

        // 0 Media Fallback (non-pure-media): send clean 3-line text via `sendMessage`.
        if media_items.is_empty() {
            if !state.sent_message_ids.is_empty() {
                return Ok(DeliveryOutcome::Delivered {
                    status_code: Some(200),
                    checkpoint: Some(state.into_checkpoint()),
                    diagnostic: Some("Telegram media_mode fallback already delivered".to_owned()),
                    updated_capabilities: None,
                });
            }

            let text = format_media_mode_caption_with_display_options(
                ctx.feed,
                ctx.entry,
                MAX_MESSAGE_UTF16_UNITS,
                self.locale,
                &ctx.overrides,
                ctx.route_options.show_read_original,
            );
            let msg_id = match self
                .send_plain_text_fallback(&client, cfg, dest, ctx, &text)
                .await
            {
                Ok(id) => id,
                Err(api_err) if api_err.ssrf_blocked.is_some() => {
                    return Err(api_err.into_app_error());
                }
                Err(api_err) => {
                    return Ok(classify_telegram_error(
                        api_err,
                        Some(state.into_checkpoint()),
                    ));
                }
            };

            state.next_batch_offset = 1;
            state.sent_message_ids.push(msg_id);
            let cp = state.into_checkpoint();
            if let Some(sink) = ctx.checkpoint_sink {
                sink.save_checkpoint(&cp).await?;
            }
            return Ok(DeliveryOutcome::Delivered {
                status_code: Some(200),
                checkpoint: Some(cp),
                diagnostic: Some(format!(
                    "Telegram media_mode (0-media text fallback) delivered (id={msg_id})"
                )),
                updated_capabilities: None,
            });
        }

        let batches: Vec<&[MediaAttachment]> = media_items.chunks(MEDIA_GROUP_BATCH_SIZE).collect();
        if state.next_batch_offset >= batches.len() {
            return Ok(DeliveryOutcome::Delivered {
                status_code: Some(200),
                checkpoint: Some(state.into_checkpoint()),
                diagnostic: Some("All Telegram media batches already delivered".to_owned()),
                updated_capabilities: None,
            });
        }

        let needs_lazy_large_probe = media_items.iter().any(|m| {
            m.length_bytes
                .is_some_and(|len| len > MAX_MEDIA_BYTES as u64)
        }) || media_items
            .iter()
            .filter_map(|m| m.length_bytes)
            .sum::<u64>()
            > MAX_MULTIPART_BATCH_BYTES as u64;
        let (mut limits, mut lazy_caps_update) = self
            .resolve_effective_transfer_limits(&client, cfg, ctx, needs_lazy_large_probe)
            .await;

        let base_caption = if pure_media {
            None
        } else {
            Some(format_media_mode_caption_with_display_options(
                ctx.feed,
                ctx.entry,
                MAX_CAPTION_UTF16_UNITS,
                self.locale,
                &ctx.overrides,
                true,
            ))
        };

        let mut root_msg_id: Option<i64> = state.sent_message_ids.first().copied();
        let mut batch_warnings: Vec<String> = Vec::new();
        for (batch_idx, batch) in batches.iter().enumerate().skip(state.next_batch_offset) {
            let caption_for_batch = if batch_idx == 0 {
                base_caption.as_deref()
            } else {
                None
            };

            let (batch_ids, warnings) = match self
                .send_single_media_batch(
                    &client,
                    cfg,
                    dest,
                    ctx,
                    batch_idx,
                    batch,
                    caption_for_batch,
                    &mut limits,
                    &mut lazy_caps_update,
                    &mut root_msg_id,
                )
                .await
            {
                Ok(MediaBatchOutcome::Sent {
                    message_ids,
                    warnings,
                }) => (message_ids, warnings),
                Ok(MediaBatchOutcome::SkippedAllFailed { warnings }) => (Vec::new(), warnings),
                Ok(MediaBatchOutcome::RetryBatch {
                    retry_after_secs,
                    diagnostic,
                }) => {
                    return Ok(DeliveryOutcome::Retry {
                        retry_after_secs,
                        status_code: None,
                        checkpoint: Some(state.into_checkpoint()),
                        diagnostic,
                        cooldown_credential_group: false,
                    });
                }
                Err(api_err) if api_err.ssrf_blocked.is_some() => {
                    return Err(api_err.into_app_error());
                }
                Err(api_err) => {
                    return Ok(classify_telegram_error(
                        api_err,
                        Some(state.into_checkpoint()),
                    ));
                }
            };

            batch_warnings.extend(warnings);
            state.sent_message_ids.extend(batch_ids);
            if root_msg_id.is_none() {
                root_msg_id = state.sent_message_ids.first().copied();
            }
            state.next_batch_offset = batch_idx + 1;

            let cp = state.clone().into_checkpoint();
            if let Some(sink) = ctx.checkpoint_sink {
                sink.save_checkpoint(&cp).await?;
            }
        }

        let final_cp = state.clone().into_checkpoint();
        if pure_media && state.sent_message_ids.is_empty() {
            let mut diag = format!(
                "Telegram pure-media delivery failed: all {} media attachment(s) were unavailable or exceeded limits",
                media_items.len()
            );
            for warn in batch_warnings {
                diag.push_str(" | ");
                diag.push_str(crate::plugins::DELIVERY_WARNING_PREFIX);
                diag.push_str(&warn);
            }
            return Ok(DeliveryOutcome::PermanentFailure {
                status_code: None,
                checkpoint: Some(final_cp),
                diagnostic: diag,
            });
        }

        let mut diag = format!(
            "Telegram media_mode delivered {} message(s) across {} batch(es)",
            state.sent_message_ids.len(),
            batches.len()
        );
        if !ctx.overrides.warnings.is_empty() {
            diag.push_str(" | ");
            diag.push_str(&ctx.overrides.warnings.join(" | "));
        }
        for warn in batch_warnings {
            diag.push_str(" | ");
            diag.push_str(crate::plugins::DELIVERY_WARNING_PREFIX);
            diag.push_str(&warn);
        }
        Ok(DeliveryOutcome::Delivered {
            status_code: Some(200),
            checkpoint: Some(final_cp),
            diagnostic: Some(diag),
            updated_capabilities: lazy_caps_update,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_single_media_batch(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        dest: &TelegramDestinationConfig,
        ctx: &DeliveryContext<'_>,
        batch_idx: usize,
        batch: &[MediaAttachment],
        base_caption: Option<&str>,
        limits: &mut TelegramTransferLimits,
        lazy_caps_update: &mut Option<Value>,
        root_msg_id: &mut Option<i64>,
    ) -> Result<MediaBatchOutcome, TgCallError> {
        let mut eligible: Vec<&MediaAttachment> = Vec::with_capacity(batch.len());
        let mut degraded_urls: Vec<String> = Vec::new();
        let mut degrade_notes: Vec<String> = Vec::new();

        for item in batch {
            let trimmed_url = item.url.trim();
            let valid_scheme =
                trimmed_url.starts_with("http://") || trimmed_url.starts_with("https://");
            // Standard api.telegram.org caps uploads at 50 MiB; self-hosted `--local` servers
            // unlock up to 2000 MiB (static images up to 200 MiB are transcoded to <=10 MiB JPEG
            // photos to preserve inline 9-grid albums, while larger/animated/long-strip assets
            // stream directly as lossless Document attachments up to 2000 MiB).
            let max_bytes = max_bytes_for_kind(item.kind, *limits);
            let declared_over_cap = item.length_bytes.is_some_and(|len| len > max_bytes);

            if !valid_scheme {
                degraded_urls.push(trimmed_url.to_owned());
                degrade_notes.push("unsupported URL scheme".to_owned());
            } else if declared_over_cap {
                degraded_urls.push(trimmed_url.to_owned());
                degrade_notes.push(format!(
                    "declared size exceeds {} MiB",
                    max_bytes / (1024 * 1024)
                ));
            } else {
                eligible.push(item);
            }
        }

        let pure_media = !ctx.route_options.show_read_original;

        if eligible.is_empty() {
            let warnings = format_degraded_batch_warnings(&degraded_urls, &degrade_notes);
            if pure_media {
                return Ok(MediaBatchOutcome::SkippedAllFailed { warnings });
            }
            let text = compose_degraded_text_message(
                ctx.feed,
                ctx.entry,
                batch_idx,
                &degraded_urls,
                self.locale,
                &ctx.overrides,
                ctx.route_options.show_read_original,
            );
            let id = self
                .send_plain_text_fallback_with_reply(client, cfg, dest, ctx, &text, *root_msg_id)
                .await?;
            if root_msg_id.is_none() {
                *root_msg_id = Some(id);
            }
            return Ok(MediaBatchOutcome::Sent {
                message_ids: vec![id],
                warnings,
            });
        }

        // Smart URL-first pass: skip immediately when any item cannot use URL mode, any image
        // declares >5 MiB (Telegram's hard URL-photo limit), any non-image declares >20 MiB
        // (Telegram's remote URL download limit), or any host recently failed Telegram's remote
        // URL fetch (6h negative bypass cache).
        let can_use_url_pass = eligible.iter().all(|item| {
            can_try_direct_url_pass(item)
                && !(item.kind == MediaAttachmentKind::Image
                    && item
                        .length_bytes
                        .is_some_and(|len| len > MAX_URL_PHOTO_BYTES as u64))
                && !(item.kind != MediaAttachmentKind::Image
                    && item.length_bytes.is_some_and(|len| len > 20 * 1024 * 1024))
                && !self.is_host_url_bypassed(item.url.trim())
        });

        if can_use_url_pass {
            let (initial_caption, overflow_urls, next_media_idx) = if pure_media {
                (None, Vec::new(), 1usize)
            } else {
                append_degraded_links_to_caption(
                    base_caption,
                    &degraded_urls,
                    ctx.entry,
                    self.locale,
                )
            };

            match self
                .send_eligible_by_url(
                    client,
                    cfg,
                    dest,
                    &eligible,
                    initial_caption.as_deref(),
                    root_msg_id,
                )
                .await
            {
                Ok(mut ids) => {
                    if !pure_media && !overflow_urls.is_empty() {
                        let overflow_text =
                            format_overflow_links(&overflow_urls, next_media_idx, self.locale);
                        let extra_id = self
                            .send_plain_text_fallback_with_reply(
                                client,
                                cfg,
                                dest,
                                ctx,
                                &overflow_text,
                                *root_msg_id,
                            )
                            .await?;
                        if root_msg_id.is_none() {
                            *root_msg_id = Some(extra_id);
                        }
                        ids.push(extra_id);
                    }
                    let warnings = format_degraded_batch_warnings(&degraded_urls, &degrade_notes);
                    return Ok(MediaBatchOutcome::Sent {
                        message_ids: ids,
                        warnings,
                    });
                }
                Err(err) if err.is_url_media_fetch_error() => {
                    self.record_url_bypass_hosts(&eligible);
                    tracing::info!(
                        task_id = ctx.task.id,
                        batch_idx,
                        item_count = eligible.len(),
                        error = %err.description,
                        "Telegram URL media pass rejected; caching host bypass (6h) and switching to local concurrent stream upload"
                    );
                }
                Err(err) => return Err(err),
            }
        }

        if let Some(sink) = ctx.checkpoint_sink {
            let _ = sink.renew_lease().await;
        }

        let html_posters = Arc::new(collect_entry_video_posters(ctx.entry, &ctx.overrides));
        let use_proxy = ctx.channel.use_proxy;
        let task_id = ctx.task.id;
        let checkpoint_sink = ctx.checkpoint_sink;

        // Fetch and prepare batch items with per-host serialization (1 active stream per origin
        // host) and up to 3-way cross-host concurrency, strictly preserving original attachment
        // order and renewing the outbox lease during streaming and as each item completes.
        let owned_eligible: Vec<MediaAttachment> = eligible.into_iter().cloned().collect();
        let current_limits = *limits;
        let mut item_stream = stream::iter(owned_eligible.clone())
            .map(|item| {
                let posters = Arc::clone(&html_posters);
                async move {
                    self.fetch_and_prepare_media_item(
                        &item,
                        &posters,
                        use_proxy,
                        task_id,
                        current_limits,
                        checkpoint_sink,
                    )
                    .await
                }
            })
            .buffered(BATCH_MEDIA_FETCH_CONCURRENCY);

        let mut item_outcomes: Vec<ItemFetchOutcome> = Vec::with_capacity(batch.len());
        while let Some(outcome) = item_stream.next().await {
            item_outcomes.push(outcome);
            if let Some(sink) = ctx.checkpoint_sink {
                let _ = sink.renew_lease().await;
            }
        }

        // If a legacy custom `api_base_url` channel (`supports_local_large_files == None`) hit
        // the `50 MiB` download cap on an item without declared `length_bytes`, run a one-shot
        // lazy `--local` probe now and re-fetch ONLY the cap-blocked items at `2000 MiB`.
        let hit_standard_size_cap = !limits.local_large_files
            && lazy_caps_update.is_none()
            && is_custom_api_base_url(cfg)
            && ctx
                .channel
                .capabilities_value()
                .get("supports_local_large_files")
                .is_none()
            && item_outcomes.iter().any(|out| {
                matches!(
                    out,
                    ItemFetchOutcome::Failed {
                        kind: MediaFetchFailureKind::Permanent,
                        reason,
                        ..
                    } if is_size_cap_error_reason(reason)
                )
            });

        if hit_standard_size_cap {
            let (probed_limits, probed_caps) = self
                .resolve_effective_transfer_limits(client, cfg, ctx, true)
                .await;
            if probed_caps.is_some() {
                *lazy_caps_update = probed_caps;
            }
            if probed_limits.local_large_files {
                *limits = probed_limits;
                for (item, outcome) in owned_eligible.iter().zip(item_outcomes.iter_mut()) {
                    let should_refetch = matches!(
                        outcome,
                        ItemFetchOutcome::Failed {
                            kind: MediaFetchFailureKind::Permanent,
                            reason,
                            ..
                        } if is_size_cap_error_reason(reason)
                    );
                    if should_refetch {
                        *outcome = self
                            .fetch_and_prepare_media_item(
                                item,
                                html_posters.as_ref(),
                                use_proxy,
                                task_id,
                                *limits,
                                checkpoint_sink,
                            )
                            .await;
                        if let Some(sink) = ctx.checkpoint_sink {
                            let _ = sink.renew_lease().await;
                        }
                    }
                }
            }
        }

        let mut uploaded: Vec<PreparedUploadItem> = Vec::with_capacity(item_outcomes.len());
        let mut transient_failures: Vec<(String, String, Option<u64>)> = Vec::new();
        let mut permanent_failures: Vec<(String, String)> = Vec::new();

        for outcome in item_outcomes {
            match outcome {
                ItemFetchOutcome::Ready(prepared) => uploaded.push(prepared),
                ItemFetchOutcome::ReadyWithDegradedLink {
                    prepared,
                    degraded_url,
                    reason,
                } => {
                    uploaded.push(prepared);
                    permanent_failures.push((degraded_url, reason));
                }
                ItemFetchOutcome::Failed {
                    url,
                    kind: MediaFetchFailureKind::Transient,
                    retry_after_secs,
                    reason,
                } => {
                    transient_failures.push((url, reason, retry_after_secs));
                }
                ItemFetchOutcome::Failed {
                    url,
                    kind: MediaFetchFailureKind::Permanent,
                    reason,
                    ..
                } => {
                    permanent_failures.push((url, reason));
                }
            }
        }

        let max_attempts = self.effective_max_attempts(ctx);
        let is_final_attempt = ctx.task.attempt_count >= max_attempts;

        // If any item failed transiently (timeout / 5xx / 429 / network reset) and retries remain,
        // abort this attempt cleanly without sending a partial album so the outbox retries once
        // upstream / reverse-proxy caches warm up.
        if !transient_failures.is_empty() && !is_final_attempt {
            let retry_after_secs = transient_failures.iter().filter_map(|(_, _, ra)| *ra).max();
            let sample_reasons: Vec<String> = transient_failures
                .iter()
                .take(3)
                .map(|(_, reason, _)| reason.clone())
                .collect();
            let diagnostic = format!(
                "Transient media fetch failure for {}/{} item(s) in batch {} (attempt {}/{}): {}",
                transient_failures.len(),
                uploaded.len() + transient_failures.len() + permanent_failures.len(),
                batch_idx + 1,
                ctx.task.attempt_count,
                max_attempts,
                sample_reasons.join("; ")
            );
            tracing::warn!(
                task_id,
                batch_idx,
                transient_failed = transient_failures.len(),
                succeeded = uploaded.len(),
                attempt = ctx.task.attempt_count,
                max_attempts,
                error = %diagnostic,
                "deferring Telegram media batch to outbox retry instead of sending incomplete album"
            );
            return Ok(MediaBatchOutcome::RetryBatch {
                retry_after_secs,
                diagnostic,
            });
        }

        for (url, reason) in permanent_failures {
            tracing::warn!(
                task_id,
                url = %url,
                error = %reason,
                "media item permanently unavailable/unsupported; degrading to link"
            );
            degraded_urls.push(url);
            degrade_notes.push(reason);
        }
        for (url, reason, _) in transient_failures {
            tracing::warn!(
                task_id,
                url = %url,
                attempt = ctx.task.attempt_count,
                max_attempts,
                error = %reason,
                "media item still failed transiently on final attempt; degrading to link for best-effort delivery"
            );
            degraded_urls.push(url);
            degrade_notes.push(reason);
        }

        let warnings = format_degraded_batch_warnings(&degraded_urls, &degrade_notes);

        if uploaded.is_empty() {
            if pure_media {
                return Ok(MediaBatchOutcome::SkippedAllFailed { warnings });
            }
            let text = compose_degraded_text_message(
                ctx.feed,
                ctx.entry,
                batch_idx,
                &degraded_urls,
                self.locale,
                &ctx.overrides,
                ctx.route_options.show_read_original,
            );
            let id = self
                .send_plain_text_fallback_with_reply(client, cfg, dest, ctx, &text, *root_msg_id)
                .await?;
            if root_msg_id.is_none() {
                *root_msg_id = Some(id);
            }
            return Ok(MediaBatchOutcome::Sent {
                message_ids: vec![id],
                warnings,
            });
        }

        let (multipart_caption, multipart_overflow, next_media_idx) = if pure_media {
            (None, Vec::new(), 1usize)
        } else {
            append_degraded_links_to_caption(base_caption, &degraded_urls, ctx.entry, self.locale)
        };

        // If a legacy custom `api_base_url` channel has > 45 MiB combined uploaded items, check
        // lazily whether `--local` (`1950 MiB` batch cap) avoids unnecessary sub-batch splitting.
        let combined_upload_bytes: u64 = uploaded.iter().map(|i| i.total_upload_bytes()).sum();
        if !limits.local_large_files
            && combined_upload_bytes > limits.max_multipart_batch_bytes
            && lazy_caps_update.is_none()
            && is_custom_api_base_url(cfg)
            && ctx
                .channel
                .capabilities_value()
                .get("supports_local_large_files")
                .is_none()
        {
            let (probed_limits, probed_caps) = self
                .resolve_effective_transfer_limits(client, cfg, ctx, true)
                .await;
            if probed_caps.is_some() {
                *lazy_caps_update = probed_caps;
            }
            if probed_limits.local_large_files {
                *limits = probed_limits;
            }
        }

        let mut ids = self
            .send_uploaded_multipart(
                client,
                cfg,
                dest,
                ctx.checkpoint_sink,
                &uploaded,
                multipart_caption.as_deref(),
                *limits,
                root_msg_id,
            )
            .await?;

        if !pure_media && !multipart_overflow.is_empty() {
            let overflow_text =
                format_overflow_links(&multipart_overflow, next_media_idx, self.locale);
            let extra_id = self
                .send_plain_text_fallback_with_reply(
                    client,
                    cfg,
                    dest,
                    ctx,
                    &overflow_text,
                    *root_msg_id,
                )
                .await?;
            if root_msg_id.is_none() {
                *root_msg_id = Some(extra_id);
            }
            ids.push(extra_id);
        }

        Ok(MediaBatchOutcome::Sent {
            message_ids: ids,
            warnings,
        })
    }

    async fn fetch_and_prepare_media_item(
        &self,
        item: &MediaAttachment,
        html_posters: &HashMap<String, String>,
        use_proxy: bool,
        task_id: i64,
        limits: TelegramTransferLimits,
        checkpoint_sink: Option<&dyn crate::channels::CheckpointSink>,
    ) -> ItemFetchOutcome {
        let item_url = item.url.trim();
        let poster_url = item
            .poster_url
            .as_deref()
            .or_else(|| html_posters.get(item_url).map(String::as_str));

        // Acquire per-host permit first (max 1 active stream per origin host to avoid per-IP
        // anti-scraper bandwidth tarpits like `i.pixiv.re`) before taking a global stream slot.
        let host_sem = self.host_fetch_semaphore(item_url);
        let host_permit = match host_sem.as_ref() {
            Some(sem) => Some(
                sem.acquire()
                    .await
                    .expect("per-host media semaphore is never closed"),
            ),
            None => None,
        };
        let permit = self
            .upload_semaphore
            .acquire()
            .await
            .expect("media upload semaphore is never closed");

        if is_hls_media(item.mime_type.as_deref(), item_url) {
            let outcome = self
                .fetch_and_prepare_hls_item(item_url, poster_url, use_proxy, task_id, limits)
                .await;
            drop(permit);
            drop(host_permit);
            return outcome;
        }

        let fetch_cap = max_bytes_for_kind(item.kind, limits);
        let download_timeout = adaptive_transfer_timeout(
            item.length_bytes
                .filter(|&n| n > 0 && n <= fetch_cap)
                .unwrap_or(fetch_cap),
        );
        let fetched = match self
            .fetch_media_with_single_retry(
                item_url,
                fetch_cap,
                use_proxy,
                download_timeout,
                checkpoint_sink,
                task_id,
            )
            .await
        {
            Ok(f) => f,
            Err(err) => {
                drop(permit);
                drop(host_permit);
                let (kind, retry_after_secs) = classify_media_fetch_error(&err);
                return ItemFetchOutcome::Failed {
                    url: item_url.to_owned(),
                    kind,
                    retry_after_secs,
                    reason: err.to_string(),
                };
            }
        };

        if fetched.payload.is_empty() || fetched.payload.len() > fetch_cap {
            drop(permit);
            drop(host_permit);
            return ItemFetchOutcome::Failed {
                url: item_url.to_owned(),
                kind: MediaFetchFailureKind::Permanent,
                retry_after_secs: None,
                reason: format!(
                    "media payload size ({} bytes) out of bounds (1..={fetch_cap})",
                    fetched.payload.len()
                ),
            };
        }

        // Extensionless URL returning an `#EXTM3U` HLS playlist: remux instead of uploading
        // raw M3U8 text as a bogus `.mp4`.
        if looks_like_m3u8_bytes(fetched.payload.head_bytes()) {
            drop(fetched);
            let outcome = self
                .fetch_and_prepare_hls_item(item_url, poster_url, use_proxy, task_id, limits)
                .await;
            drop(permit);
            drop(host_permit);
            return outcome;
        }

        let mut prepared = normalize_and_inspect_media_payload(item, fetched).await;
        if prepared.kind == MediaAttachmentKind::Video && poster_url.is_some() {
            prepared.cover = self.fetch_optional_cover(poster_url, use_proxy).await;
        }
        // Release both network permits before entering CPU/RAM-bounded image transcoding so the
        // next image on this host can begin downloading while this one transcodes.
        drop(permit);
        drop(host_permit);

        if prepared.kind == MediaAttachmentKind::Image {
            match prepare_telegram_image_payload_for_upload(
                prepared.payload,
                prepared.mime_type,
                prepared.filename,
                limits.max_image_transcode_source_bytes,
            )
            .await
            {
                ImagePayloadDisposition::Photo {
                    payload,
                    mime_type,
                    filename,
                    transcoded,
                } => {
                    if transcoded {
                        tracing::info!(
                            task_id,
                            url = item_url,
                            out_bytes = payload.len(),
                            "transcoded oversized image to Telegram-compatible JPEG photo"
                        );
                    }
                    prepared.kind = MediaAttachmentKind::Image;
                    prepared.payload = payload;
                    prepared.mime_type = mime_type;
                    prepared.filename = filename;
                    return ItemFetchOutcome::Ready(prepared);
                }
                ImagePayloadDisposition::Document {
                    payload,
                    mime_type,
                    filename,
                    reason,
                } => {
                    tracing::info!(
                        task_id,
                        url = item_url,
                        bytes = payload.len(),
                        reason = %reason,
                        "promoting Telegram image attachment to lossless document"
                    );
                    prepared.kind = MediaAttachmentKind::Document;
                    prepared.payload = payload;
                    prepared.mime_type = mime_type;
                    prepared.filename = filename;
                    return ItemFetchOutcome::Ready(prepared);
                }
                ImagePayloadDisposition::DegradeToLink { reason } => {
                    return ItemFetchOutcome::Failed {
                        url: item_url.to_owned(),
                        kind: MediaFetchFailureKind::Permanent,
                        retry_after_secs: None,
                        reason,
                    };
                }
            }
        }

        let final_cap = max_bytes_for_kind(prepared.kind, limits);
        if prepared.payload.len() <= final_cap {
            ItemFetchOutcome::Ready(prepared)
        } else {
            ItemFetchOutcome::Failed {
                url: item_url.to_owned(),
                kind: MediaFetchFailureKind::Permanent,
                retry_after_secs: None,
                reason: format!(
                    "media payload ({} bytes) exceeded {} byte cap",
                    prepared.payload.len(),
                    final_cap
                ),
            }
        }
    }

    async fn fetch_media_with_single_retry(
        &self,
        url: &str,
        max_bytes: u64,
        use_proxy: bool,
        timeout: Duration,
        checkpoint_sink: Option<&dyn crate::channels::CheckpointSink>,
        task_id: i64,
    ) -> AppResult<FetchedMediaPayload> {
        match self
            .media_fetcher
            .fetch_media_spooled(url, max_bytes, use_proxy, timeout, checkpoint_sink)
            .await
        {
            Ok(media) => Ok(media),
            Err(first_err) => {
                let (kind, retry_after) = classify_media_fetch_error(&first_err);
                if kind != MediaFetchFailureKind::Transient {
                    return Err(first_err);
                }
                let wait = retry_after
                    .map(|secs| Duration::from_secs(secs.clamp(1, 5)))
                    .unwrap_or(self.media_retry_backoff);
                tracing::warn!(
                    task_id,
                    url,
                    wait_ms = wait.as_millis() as u64,
                    error = %first_err,
                    "transient media download error; retrying once in place"
                );
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                self.media_fetcher
                    .fetch_media_spooled(url, max_bytes, use_proxy, timeout, checkpoint_sink)
                    .await
            }
        }
    }

    async fn fetch_and_prepare_hls_item(
        &self,
        item_url: &str,
        poster_url: Option<&str>,
        use_proxy: bool,
        task_id: i64,
        limits: TelegramTransferLimits,
    ) -> ItemFetchOutcome {
        let hls_cap = limits.max_hls_remux_bytes;
        let first_attempt =
            fetch_and_remux_hls_to_mp4(self.media_fetcher.as_ref(), item_url, hls_cap, use_proxy)
                .await;

        let remux_res = match first_attempt {
            Ok(remuxed) => Ok(remuxed),
            Err(first_err) => {
                let (kind, retry_after) = classify_media_fetch_error(&first_err);
                if kind == MediaFetchFailureKind::Transient {
                    let wait = retry_after
                        .map(|secs| Duration::from_secs(secs.clamp(1, 5)))
                        .unwrap_or(self.media_retry_backoff);
                    tracing::warn!(
                        task_id,
                        url = item_url,
                        wait_ms = wait.as_millis() as u64,
                        error = %first_err,
                        "transient HLS fetch error; retrying once in place"
                    );
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    fetch_and_remux_hls_to_mp4(
                        self.media_fetcher.as_ref(),
                        item_url,
                        hls_cap,
                        use_proxy,
                    )
                    .await
                } else {
                    Err(first_err)
                }
            }
        };

        match remux_res {
            Ok(remuxed) if remuxed.mp4_bytes.len() <= hls_cap => {
                let cover = self.fetch_optional_cover(poster_url, use_proxy).await;
                let filename = Url::parse(item_url)
                    .ok()
                    .map(|u| {
                        ensure_filename_extension(&derive_filename(&u, Some("video/mp4")), "mp4")
                    })
                    .unwrap_or_else(|| "video.mp4".to_owned());
                ItemFetchOutcome::Ready(PreparedUploadItem {
                    kind: MediaAttachmentKind::Video,
                    payload: MediaPayload::Memory(remuxed.mp4_bytes),
                    mime_type: "video/mp4".to_owned(),
                    filename,
                    video_meta: remuxed.video_meta,
                    cover,
                })
            }
            Ok(remuxed) => {
                let reason = format!(
                    "remuxed MP4 ({} bytes) exceeded {} MiB cap",
                    remuxed.mp4_bytes.len(),
                    hls_cap / (1024 * 1024)
                );
                if let Some(cover) = self.fetch_optional_cover(poster_url, use_proxy).await {
                    ItemFetchOutcome::ReadyWithDegradedLink {
                        prepared: PreparedUploadItem {
                            kind: MediaAttachmentKind::Image,
                            payload: MediaPayload::Memory(cover.bytes),
                            mime_type: cover.mime_type,
                            filename: cover.filename,
                            video_meta: VideoMetadata::default(),
                            cover: None,
                        },
                        degraded_url: item_url.to_owned(),
                        reason,
                    }
                } else {
                    ItemFetchOutcome::Failed {
                        url: item_url.to_owned(),
                        kind: MediaFetchFailureKind::Permanent,
                        retry_after_secs: None,
                        reason,
                    }
                }
            }
            Err(err) => {
                let (kind, retry_after_secs) = classify_media_fetch_error(&err);
                let reason = err.to_string();
                if kind == MediaFetchFailureKind::Transient {
                    return ItemFetchOutcome::Failed {
                        url: item_url.to_owned(),
                        kind,
                        retry_after_secs,
                        reason,
                    };
                }
                tracing::warn!(
                    task_id,
                    url = item_url,
                    error = %reason,
                    "HLS video remux failed permanently in media_mode; falling back to poster/link"
                );
                if let Some(cover) = self.fetch_optional_cover(poster_url, use_proxy).await {
                    ItemFetchOutcome::ReadyWithDegradedLink {
                        prepared: PreparedUploadItem {
                            kind: MediaAttachmentKind::Image,
                            payload: MediaPayload::Memory(cover.bytes),
                            mime_type: cover.mime_type,
                            filename: cover.filename,
                            video_meta: VideoMetadata::default(),
                            cover: None,
                        },
                        degraded_url: item_url.to_owned(),
                        reason,
                    }
                } else {
                    ItemFetchOutcome::Failed {
                        url: item_url.to_owned(),
                        kind: MediaFetchFailureKind::Permanent,
                        retry_after_secs: None,
                        reason,
                    }
                }
            }
        }
    }

    async fn send_eligible_by_url(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        dest: &TelegramDestinationConfig,
        items: &[&MediaAttachment],
        caption: Option<&str>,
        root_msg_id: &mut Option<i64>,
    ) -> Result<Vec<i64>, TgCallError> {
        let mut all_ids = Vec::with_capacity(items.len());
        let sub_groups = partition_compatible_media(items);

        for (group_idx, group) in sub_groups.into_iter().enumerate() {
            let group_caption = if group_idx == 0 { caption } else { None };
            let reply_to = *root_msg_id;
            if group.len() == 1 {
                let item = group[0];
                let (method, field_name) = single_media_method_and_field(item.kind);
                let mut payload = json!({
                    "chat_id": dest.chat_id.trim(),
                    field_name: item.url.trim(),
                });
                if item.kind == MediaAttachmentKind::Video {
                    payload["supports_streaming"] = json!(true);
                }
                if let Some(thread_id) = dest.message_thread_id {
                    payload["message_thread_id"] = json!(thread_id);
                }
                if let Some(reply_id) = reply_to {
                    payload["reply_parameters"] = reply_parameters_json(reply_id);
                }
                if let Some(cap) = group_caption.filter(|s| !s.is_empty()) {
                    payload["caption"] = json!(cap);
                    payload["parse_mode"] = json!("HTML");
                }
                let id = self
                    .call_json_single_message(client, cfg, method, &payload)
                    .await?;
                if root_msg_id.is_none() {
                    *root_msg_id = Some(id);
                }
                all_ids.push(id);
            } else {
                let mut media_arr = Vec::with_capacity(group.len());
                for (idx, item) in group.iter().enumerate() {
                    let mut entry_obj = json!({
                        "type": media_group_type_str(item.kind),
                        "media": item.url.trim(),
                    });
                    if item.kind == MediaAttachmentKind::Video {
                        entry_obj["supports_streaming"] = json!(true);
                    }
                    if idx == 0
                        && let Some(cap) = group_caption.filter(|s| !s.is_empty())
                    {
                        entry_obj["caption"] = json!(cap);
                        entry_obj["parse_mode"] = json!("HTML");
                    }
                    media_arr.push(entry_obj);
                }

                let mut payload = json!({
                    "chat_id": dest.chat_id.trim(),
                    "media": media_arr,
                });
                if let Some(thread_id) = dest.message_thread_id {
                    payload["message_thread_id"] = json!(thread_id);
                }
                if let Some(reply_id) = reply_to {
                    payload["reply_parameters"] = reply_parameters_json(reply_id);
                }
                let ids = self.call_json_media_group(client, cfg, &payload).await?;
                if root_msg_id.is_none() {
                    *root_msg_id = ids.first().copied();
                }
                all_ids.extend(ids);
            }
        }

        Ok(all_ids)
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_uploaded_multipart(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        dest: &TelegramDestinationConfig,
        checkpoint_sink: Option<&dyn crate::channels::CheckpointSink>,
        uploaded: &[PreparedUploadItem],
        caption: Option<&str>,
        limits: TelegramTransferLimits,
        root_msg_id: &mut Option<i64>,
    ) -> Result<Vec<i64>, TgCallError> {
        let mut all_ids = Vec::with_capacity(uploaded.len());
        let sub_groups = partition_compatible_uploaded(uploaded, limits.max_multipart_batch_bytes);

        for (group_idx, group) in sub_groups.into_iter().enumerate() {
            if let Some(sink) = checkpoint_sink {
                let _ = sink.renew_lease().await;
            }
            let group_caption = if group_idx == 0 { caption } else { None };
            let reply_to = *root_msg_id;
            let group_bytes: u64 = group.iter().map(|i| i.total_upload_bytes()).sum();
            let upload_timeout = adaptive_transfer_timeout(group_bytes);

            if group.len() == 1 {
                let item = group[0];
                let (method, field_name) = single_media_method_and_field(item.kind);
                let mut form = Form::new().text("chat_id", dest.chat_id.trim().to_owned());
                if let Some(thread_id) = dest.message_thread_id {
                    form = form.text("message_thread_id", thread_id.to_string());
                }
                if let Some(reply_id) = reply_to {
                    form = form.text(
                        "reply_parameters",
                        reply_parameters_json(reply_id).to_string(),
                    );
                }
                if let Some(cap) = group_caption.filter(|s| !s.is_empty()) {
                    form = form
                        .text("caption", cap.to_owned())
                        .text("parse_mode", "HTML".to_owned());
                }
                if item.kind == MediaAttachmentKind::Video {
                    form = form.text("supports_streaming", "true".to_owned());
                    if let Some(w) = item.video_meta.width {
                        form = form.text("width", w.to_string());
                    }
                    if let Some(h) = item.video_meta.height {
                        form = form.text("height", h.to_string());
                    }
                    if let Some(d) = item.video_meta.duration_secs {
                        form = form.text("duration", d.to_string());
                    }
                    if let Some(ref cover) = item.cover {
                        let cover_part = build_raw_multipart_part(
                            &cover.bytes,
                            &cover.filename,
                            &cover.mime_type,
                        )?;
                        form = form
                            .text("cover", "attach://cover0".to_owned())
                            .part("cover0", cover_part);
                    }
                }
                let part = build_prepared_multipart_part(item).await?;
                form = form.part(field_name, part);

                let id = self
                    .call_multipart_single_message(
                        client,
                        cfg,
                        method,
                        form,
                        upload_timeout,
                        checkpoint_sink,
                    )
                    .await?;
                if root_msg_id.is_none() {
                    *root_msg_id = Some(id);
                }
                all_ids.push(id);
            } else {
                let mut form = Form::new().text("chat_id", dest.chat_id.trim().to_owned());
                if let Some(thread_id) = dest.message_thread_id {
                    form = form.text("message_thread_id", thread_id.to_string());
                }
                if let Some(reply_id) = reply_to {
                    form = form.text(
                        "reply_parameters",
                        reply_parameters_json(reply_id).to_string(),
                    );
                }

                let mut media_arr = Vec::with_capacity(group.len());
                for (idx, item) in group.iter().enumerate() {
                    let attach_name = format!("file{idx}");
                    let mut media_obj = json!({
                        "type": media_group_type_str(item.kind),
                        "media": format!("attach://{attach_name}"),
                    });
                    if item.kind == MediaAttachmentKind::Video {
                        media_obj["supports_streaming"] = json!(true);
                        if let Some(w) = item.video_meta.width {
                            media_obj["width"] = json!(w);
                        }
                        if let Some(h) = item.video_meta.height {
                            media_obj["height"] = json!(h);
                        }
                        if let Some(d) = item.video_meta.duration_secs {
                            media_obj["duration"] = json!(d);
                        }
                        if let Some(ref cover) = item.cover {
                            let cover_attach = format!("cover{idx}");
                            let cover_part = build_raw_multipart_part(
                                &cover.bytes,
                                &cover.filename,
                                &cover.mime_type,
                            )?;
                            media_obj["cover"] = json!(format!("attach://{cover_attach}"));
                            form = form.part(cover_attach, cover_part);
                        }
                    }
                    if idx == 0
                        && let Some(cap) = group_caption.filter(|s| !s.is_empty())
                    {
                        media_obj["caption"] = json!(cap);
                        media_obj["parse_mode"] = json!("HTML");
                    }
                    media_arr.push(media_obj);

                    let part = build_prepared_multipart_part(item).await?;
                    form = form.part(attach_name, part);
                }

                let media_json = serde_json::to_string(&media_arr).map_err(|err| TgCallError {
                    status_code: None,
                    description: format!("failed to serialize sendMediaGroup JSON: {err}"),
                    retry_after_secs: None,
                    network_error: false,
                    ssrf_blocked: None,
                })?;
                form = form.text("media", media_json);

                let ids = self
                    .call_multipart_media_group(client, cfg, form, upload_timeout, checkpoint_sink)
                    .await?;
                if root_msg_id.is_none() {
                    *root_msg_id = ids.first().copied();
                }
                all_ids.extend(ids);
            }
        }

        Ok(all_ids)
    }

    async fn send_plain_text_fallback(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        dest: &TelegramDestinationConfig,
        ctx: &DeliveryContext<'_>,
        text: &str,
    ) -> Result<i64, TgCallError> {
        self.send_plain_text_fallback_with_reply(client, cfg, dest, ctx, text, None)
            .await
    }

    async fn send_plain_text_fallback_with_reply(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        dest: &TelegramDestinationConfig,
        ctx: &DeliveryContext<'_>,
        text: &str,
        reply_to_message_id: Option<i64>,
    ) -> Result<i64, TgCallError> {
        let mut link_preview_options = json!({
            "is_disabled": !ctx.route_options.link_preview,
        });
        if let Some(url) = ctx
            .entry
            .canonical_url
            .as_deref()
            .map(str::trim)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        {
            link_preview_options["url"] = json!(url);
        }

        let mut payload = json!({
            "chat_id": dest.chat_id.trim(),
            "text": text,
            "parse_mode": "HTML",
            "link_preview_options": link_preview_options,
        });
        if let Some(thread_id) = dest.message_thread_id {
            payload["message_thread_id"] = json!(thread_id);
        }
        if let Some(reply_id) = reply_to_message_id {
            payload["reply_parameters"] = reply_parameters_json(reply_id);
        }

        self.call_json_single_message(client, cfg, "sendMessage", &payload)
            .await
    }

    async fn call_json_single_message(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        method: &str,
        payload: &Value,
    ) -> Result<i64, TgCallError> {
        let url = api_method_url(cfg, method);
        let resp = client
            .post(&url)
            .json(payload)
            .send()
            .await
            .map_err(TgCallError::from_reqwest)?;
        parse_single_message_response(method, resp).await
    }

    async fn call_json_media_group(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        payload: &Value,
    ) -> Result<Vec<i64>, TgCallError> {
        let url = api_method_url(cfg, "sendMediaGroup");
        let resp = client
            .post(&url)
            .json(payload)
            .send()
            .await
            .map_err(TgCallError::from_reqwest)?;
        parse_media_group_response(resp).await
    }

    async fn call_multipart_single_message(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        method: &str,
        form: Form,
        timeout: Duration,
        checkpoint_sink: Option<&dyn crate::channels::CheckpointSink>,
    ) -> Result<i64, TgCallError> {
        let url = api_method_url(cfg, method);
        let resp = run_with_lease_heartbeat(checkpoint_sink, async {
            client
                .post(&url)
                .timeout(timeout)
                .multipart(form)
                .send()
                .await
                .map_err(TgCallError::from_reqwest)
        })
        .await?;
        parse_single_message_response(method, resp).await
    }

    async fn call_multipart_media_group(
        &self,
        client: &reqwest::Client,
        cfg: &TelegramChannelConfig,
        form: Form,
        timeout: Duration,
        checkpoint_sink: Option<&dyn crate::channels::CheckpointSink>,
    ) -> Result<Vec<i64>, TgCallError> {
        let url = api_method_url(cfg, "sendMediaGroup");
        let resp = run_with_lease_heartbeat(checkpoint_sink, async {
            client
                .post(&url)
                .timeout(timeout)
                .multipart(form)
                .send()
                .await
                .map_err(TgCallError::from_reqwest)
        })
        .await?;
        parse_media_group_response(resp).await
    }

    async fn fetch_optional_cover(
        &self,
        poster_url: Option<&str>,
        use_proxy: bool,
    ) -> Option<PreparedCover> {
        let url = poster_url?.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return None;
        }
        let fetched = self
            .media_fetcher
            .fetch_media(url, MAX_PHOTO_BYTES, use_proxy)
            .await
            .ok()?;
        if fetched.bytes.is_empty() || fetched.bytes.len() > MAX_PHOTO_BYTES {
            return None;
        }
        let (mime_type, ext) = match sniff_media_bytes(&fetched.bytes) {
            Some((MediaAttachmentKind::Image, m, e)) => (m.to_owned(), e),
            _ => match fetched.content_type.as_deref() {
                Some("image/png") => ("image/png".to_owned(), "png"),
                Some("image/webp") => ("image/webp".to_owned(), "webp"),
                Some("image/jpeg" | "image/jpg") => ("image/jpeg".to_owned(), "jpg"),
                _ => return None,
            },
        };
        let filename = ensure_filename_extension(&fetched.filename, ext);
        Some(PreparedCover {
            bytes: fetched.bytes,
            mime_type,
            filename,
        })
    }

    /// Resolve any HLS (`.m3u8`) `<video>` references inside a `RichMessage` [`Document`]:
    /// - Remuxes each VOD `.m3u8` stream into Faststart `.mp4` and rewrites `<video src="...">`
    ///   to `tg://video?id=hls_vid_{n}` with an `attach://hls_vid_{n}` multipart part (plus
    ///   optional `<video poster="...">` cover attachment).
    /// - If remuxing fails (e.g. live stream or >50 MiB), downgrades that `<video>` block cleanly
    ///   to its `poster` photo (if available) or a clickable link paragraph so `sendRichMessage`
    ///   never rejects the whole post with HTTP 400.
    async fn resolve_rich_hls_videos(
        &self,
        ctx: &DeliveryContext<'_>,
        doc: &mut Document,
        limits: TelegramTransferLimits,
    ) -> (InputRichMessage, Vec<RichMultipartPart>) {
        let hls_urls: Vec<String> = {
            let mut seen = Vec::new();
            for media in doc.media() {
                if media.kind == MediaKind::Video
                    && is_hls_media(None, &media.src)
                    && !seen.iter().any(|u: &String| u == &media.src)
                {
                    seen.push(media.src.clone());
                }
            }
            seen
        };

        if hls_urls.is_empty() {
            return (doc.to_input_rich_message(), Vec::new());
        }

        let posters = collect_entry_video_posters(ctx.entry, &ctx.overrides);
        let mut rich_media_entries: Vec<InputRichMessageMedia> = Vec::new();
        let mut multipart_parts: Vec<RichMultipartPart> = Vec::new();
        let mut rewritten_video_ids: HashMap<String, String> = HashMap::new();
        let mut failed_urls: HashMap<String, Option<String>> = HashMap::new();

        let hls_cap = limits.max_hls_remux_bytes;
        for (idx, url) in hls_urls.iter().enumerate() {
            let _permit = self
                .upload_semaphore
                .acquire()
                .await
                .expect("media upload semaphore is never closed");
            let poster_url = posters.get(url.as_str()).cloned();

            match fetch_and_remux_hls_to_mp4(
                self.media_fetcher.as_ref(),
                url,
                hls_cap,
                ctx.channel.use_proxy,
            )
            .await
            {
                Ok(remuxed) if remuxed.mp4_bytes.len() <= hls_cap => {
                    let vid_id = format!("hls_vid_{idx}");
                    let mut cover_ref = None;
                    if let Some(cover) = self
                        .fetch_optional_cover(poster_url.as_deref(), ctx.channel.use_proxy)
                        .await
                    {
                        let cov_field = format!("hls_cov_{idx}");
                        cover_ref = Some(format!("attach://{cov_field}"));
                        multipart_parts.push(RichMultipartPart {
                            field_name: cov_field,
                            bytes: cover.bytes,
                            mime_type: cover.mime_type,
                            filename: cover.filename,
                        });
                    }

                    multipart_parts.push(RichMultipartPart {
                        field_name: vid_id.clone(),
                        bytes: remuxed.mp4_bytes,
                        mime_type: "video/mp4".to_owned(),
                        filename: format!("video_{idx}.mp4"),
                    });

                    rich_media_entries.push(InputRichMessageMedia::new(
                        vid_id.clone(),
                        InputMedia::Video(InputMediaVideo {
                            media: format!("attach://{vid_id}"),
                            thumbnail: None,
                            cover: cover_ref,
                            start_timestamp: None,
                            width: remuxed.video_meta.width,
                            height: remuxed.video_meta.height,
                            duration: remuxed.video_meta.duration_secs,
                            supports_streaming: Some(true),
                            has_spoiler: None,
                        }),
                    ));
                    rewritten_video_ids.insert(url.clone(), format!("tg://video?id={vid_id}"));
                }
                other => {
                    let reason = match other {
                        Err(err) => err.to_string(),
                        Ok(r) => format!("remuxed MP4 ({} bytes) exceeded cap", r.mp4_bytes.len()),
                    };
                    tracing::warn!(
                        task_id = ctx.task.id,
                        url = %url,
                        error = %reason,
                        "HLS video remux failed in rich_message; downgrading video block gracefully"
                    );
                    failed_urls.insert(url.clone(), poster_url);
                }
            }
        }

        if !rewritten_video_ids.is_empty() {
            doc.for_each_media_mut(|m| {
                if m.kind == MediaKind::Video
                    && let Some(tg_uri) = rewritten_video_ids.get(&m.src)
                {
                    m.src = tg_uri.clone();
                }
            });
        }

        if !failed_urls.is_empty() {
            let link_label = if self.locale.is_zh() {
                "查看视频"
            } else {
                "Watch video"
            };
            let fallback_target = ctx
                .overrides
                .effective_primary_link(ctx.entry)
                .map(ToOwned::to_owned);
            downgrade_failed_hls_blocks(
                &mut doc.blocks,
                &failed_urls,
                fallback_target.as_deref(),
                link_label,
            );
        }

        let mut rich_message = doc.to_input_rich_message();
        rich_message.media.extend(rich_media_entries);
        (rich_message, multipart_parts)
    }
}

#[async_trait]
impl ChannelSender for TelegramSender {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Telegram
    }

    async fn send(&self, ctx: &DeliveryContext<'_>) -> AppResult<DeliveryOutcome> {
        let ChannelConfig::Telegram(cfg) = ctx.channel_config else {
            return Err(AppError::Validation(format!(
                "TelegramSender received incompatible channel config kind '{}'",
                ctx.channel_config.kind()
            )));
        };
        let DestinationConfig::Telegram(dest) = ctx.destination_config else {
            return Err(AppError::Validation(format!(
                "TelegramSender received incompatible destination config kind '{}'",
                ctx.destination_config.kind()
            )));
        };

        // Per-route delivery language overrides the sender-wide (legacy system) default.
        let scoped;
        let this: &Self = match ctx.route_options.locale {
            Some(locale) if locale != self.locale => {
                scoped = self.clone().with_locale(locale);
                &scoped
            }
            _ => self,
        };

        match ctx.route_options.telegram_mode {
            TelegramDeliveryMode::RichMessage => this.send_rich_mode(ctx, cfg, dest).await,
            TelegramDeliveryMode::CompactCard => {
                this.send_compact_mode(ctx, cfg, dest, false, None).await
            }
            TelegramDeliveryMode::MediaMode => this.send_media_mode(ctx, cfg, dest).await,
        }
    }

    async fn send_test(
        &self,
        channel_config: &ChannelConfig,
        destination_config: &DestinationConfig,
        use_proxy: bool,
    ) -> AppResult<String> {
        let ChannelConfig::Telegram(cfg) = channel_config else {
            return Err(AppError::Validation(format!(
                "TelegramSender::send_test expected telegram account config, got '{}'",
                channel_config.kind()
            )));
        };
        let DestinationConfig::Telegram(dest) = destination_config else {
            return Err(AppError::Validation(format!(
                "TelegramSender::send_test expected telegram destination config, got '{}'",
                destination_config.kind()
            )));
        };
        channel_config.validate()?;
        destination_config.validate()?;

        let caps = self.probe_capabilities(cfg, use_proxy).await?;
        let client = self
            .validated_bot_client(cfg, &api_method_url(cfg, "sendMessage"), use_proxy)
            .await?;
        let bot_label = caps
            .bot_username
            .as_deref()
            .map(|u| format!("@{u}"))
            .or_else(|| caps.bot_first_name.clone())
            .unwrap_or_else(|| "bot".to_owned());

        let locale = self.locale;
        if caps.supports_rich_message {
            let repo_btn_label = if locale.is_zh() {
                "FeedCourier 源码仓库"
            } else {
                "FeedCourier Repository"
            };
            let fit = FitOptions {
                tail: vec![Block::link_button(repo_btn_label, crate::config::REPO_URL)],
                ..FitOptions::default()
            };
            let rich_body = if locale.is_zh() {
                format!(
                    "<h3>FeedCourier 已连接</h3><p>已通过 <b>{}</b> 验证向会话 <code>{}</code> 的 Telegram 富文本消息投递。</p>",
                    escape_html(&bot_label),
                    escape_html(dest.chat_id.trim())
                )
            } else {
                format!(
                    "<h3>FeedCourier Connected</h3><p>Verified Telegram Bot API 10.4 rich message delivery via <b>{}</b> to chat <code>{}</code>.</p>",
                    escape_html(&bot_label),
                    escape_html(dest.chat_id.trim())
                )
            };
            let rich =
                normalize(&rich_body, &ParseOptions::default(), &fit).into_input_rich_message();

            let mut payload = json!({
                "chat_id": dest.chat_id.trim(),
                "rich_message": rich,
            });
            if let Some(thread_id) = dest.message_thread_id {
                payload["message_thread_id"] = json!(thread_id);
            }

            match self
                .call_json_single_message(&client, cfg, "sendRichMessage", &payload)
                .await
            {
                Ok(msg_id) => {
                    return Ok(format!(
                        "Telegram rich test message delivered (id={msg_id}) via {bot_label}; sendRichMessage supported"
                    ));
                }
                Err(err) if err.ssrf_blocked.is_some() => return Err(err.into_app_error()),
                Err(_) => {}
            }
        }

        let compact_test_text = if locale.is_zh() {
            format!(
                "<b>FeedCourier 已连接</b>\n已通过 <b>{}</b> 验证向会话 <code>{}</code> 的 Telegram 消息投递。\n<i>模式：快讯卡片（富文本支持：{}）</i>",
                escape_html(&bot_label),
                escape_html(dest.chat_id.trim()),
                caps.supports_rich_message
            )
        } else {
            format!(
                "<b>FeedCourier Connected</b>\nVerified Telegram delivery via <b>{}</b> to chat <code>{}</code>.\n<i>Mode: Compact Card (sendRichMessage supported: {})</i>",
                escape_html(&bot_label),
                escape_html(dest.chat_id.trim()),
                caps.supports_rich_message
            )
        };

        let mut payload = json!({
            "chat_id": dest.chat_id.trim(),
            "text": compact_test_text,
            "parse_mode": "HTML",
        });
        if let Some(thread_id) = dest.message_thread_id {
            payload["message_thread_id"] = json!(thread_id);
        }

        let msg_id = self
            .call_json_single_message(&client, cfg, "sendMessage", &payload)
            .await
            .map_err(|err| err.into_app_error())?;

        Ok(format!(
            "Telegram test message delivered (id={msg_id}) via {bot_label} (sendRichMessage={})",
            caps.supports_rich_message
        ))
    }
}

/// Build a Bot API 10.4 [`InputRichMessage`] using `telegram-rich` normalization and limits fitting
/// (`AppLocale::En` and UTC defaults).
pub fn build_rich_message_payload(feed: &Feed, entry: &Entry) -> InputRichMessage {
    build_rich_message_payload_with_options(feed, entry, AppLocale::En, chrono_tz::UTC)
}

/// Build a Bot API 10.4 [`InputRichMessage`] localized to `locale` (UTC default).
pub fn build_rich_message_payload_with_locale(
    feed: &Feed,
    entry: &Entry,
    locale: AppLocale,
) -> InputRichMessage {
    build_rich_message_payload_with_options(feed, entry, locale, chrono_tz::UTC)
}

/// Build a Bot API 10.4 [`InputRichMessage`] localized to `locale` and route timezone `tz`:
/// - Article title rendered as plain foreground `<h4>` (no hyperlink blue; bottom button links out)
/// - Source · Author · Compact localized publish time rendered in native Telegram `<footer>`
/// - `<hr/>` divider separating header from body
/// - Body HTML parsed via `telegram-rich` with `heading_offset = 4` (`h1`→`h5`, `h2+`→`h6`)
///   and `group_consecutive_media = true` (auto `<tg-collage>` / `<tg-slideshow>`).
pub fn build_rich_message_payload_with_options(
    feed: &Feed,
    entry: &Entry,
    locale: AppLocale,
    tz: Tz,
) -> InputRichMessage {
    build_rich_message_payload_with_overrides(
        feed,
        entry,
        locale,
        tz,
        &crate::plugins::RenderOverrides::default(),
    )
}

/// Build a Bot API 10.4 `InputRichMessage` honoring any `on_render` plugin HTML/link overrides
/// (with `"Read original"` button shown by default).
pub fn build_rich_message_payload_with_overrides(
    feed: &Feed,
    entry: &Entry,
    locale: AppLocale,
    tz: Tz,
    overrides: &crate::plugins::RenderOverrides,
) -> InputRichMessage {
    build_rich_message_payload_with_display_options(feed, entry, locale, tz, overrides, true)
}

/// Build a Bot API 10.4 `InputRichMessage` honoring plugin overrides and route display options.
pub fn build_rich_message_payload_with_display_options(
    feed: &Feed,
    entry: &Entry,
    locale: AppLocale,
    tz: Tz,
    overrides: &crate::plugins::RenderOverrides,
    show_read_original: bool,
) -> InputRichMessage {
    build_rich_message_document_with_display_options(
        feed,
        entry,
        locale,
        tz,
        overrides,
        show_read_original,
    )
    .to_input_rich_message()
}

/// Build a fitted `telegram-rich` [`Document`] prior to rendering/media-upload rewriting.
pub fn build_rich_message_document_with_display_options(
    feed: &Feed,
    entry: &Entry,
    locale: AppLocale,
    tz: Tz,
    overrides: &crate::plugins::RenderOverrides,
    show_read_original: bool,
) -> Document {
    let default_title = if locale.is_zh() {
        "无标题"
    } else {
        "Untitled"
    };
    let title = entry
        .title
        .as_deref()
        .map(collapse_single_line)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_title.to_owned());

    let original_url = entry
        .canonical_url
        .as_deref()
        .map(str::trim)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"));

    let primary_url = overrides
        .effective_primary_link(entry)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"));

    let fallback_url = primary_url.or_else(|| {
        feed.site_url
            .as_deref()
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
    });

    let mut blocks: Vec<Block> = Vec::new();

    // 1. Calm editorial `<h4>` title header in native foreground text (bottom pill button links out).
    blocks.push(Block::Heading {
        level: 4,
        content: vec![Inline::Text(title)],
    });

    // 2. Native Telegram `<footer>` metadata line: Source · Author · Compact Localized Time.
    let meta_line = format_telegram_meta_line(feed, entry, tz);
    if !meta_line.is_empty() {
        blocks.push(Block::Footer(vec![Inline::Text(meta_line)]));
    }

    // 3. Body parsed with heading demotion (`h1`->`h5`, `h2+`->`h6`) and media grouping.
    let parse_opts = ParseOptions {
        base_url: original_url
            .or(fallback_url)
            .and_then(|u| Url::parse(u).ok()),
        keep_tracking_pixels: false,
        heading_offset: 4,
        group_consecutive_media: true,
    };

    let body_blocks: Vec<Block> = if let Some(body_html) = overrides
        .effective_content_html(entry)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parse_rich_html(body_html, &parse_opts).blocks
    } else if let Some(summary) = entry
        .summary_text
        .as_deref()
        .or(entry.first_sentence.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        summary
            .split("\n\n")
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(Block::paragraph)
            .collect()
    } else {
        Vec::new()
    };

    if !body_blocks.is_empty() {
        blocks.push(Block::Divider);
        blocks.extend(body_blocks);
    }

    let (read_original_label, truncation_text) = match (locale.is_zh(), show_read_original) {
        (true, true) => ("阅读原文", "文章较长已截断，点击下方按钮阅读全文。"),
        (true, false) => ("阅读原文", "文章较长已截断。"),
        (false, true) => (
            "Read original",
            "Article truncated — tap below to read the full post.",
        ),
        (false, false) => ("Read original", "Article truncated."),
    };

    let tail = if show_read_original {
        match fallback_url {
            Some(url) => vec![Block::link_button(read_original_label, url)],
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let fit_opts = FitOptions {
        tail,
        truncation_notice: vec![Block::paragraph(truncation_text)],
        ..FitOptions::default()
    };

    let mut doc = Document::new(blocks);
    doc.fit(&fit_opts);
    doc
}

/// Maximum UTF-16 length for Compact Card summaries before paragraph/word-boundary truncation.
pub const COMPACT_SUMMARY_MAX_UNITS: usize = 500;

/// Build the optional `reply_markup` inline keyboard URL button for `CompactCard` messages.
pub fn build_compact_card_reply_markup(
    entry: &Entry,
    locale: AppLocale,
    overrides: &crate::plugins::RenderOverrides,
) -> Option<Value> {
    let url = overrides
        .effective_primary_link(entry)
        .map(str::trim)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))?;
    let label = if locale.is_zh() {
        "阅读原文"
    } else {
        "Read original"
    };
    Some(json!({
        "inline_keyboard": [[
            { "text": label, "url": url }
        ]]
    }))
}

/// Format `TelegramDeliveryMode::CompactCard` HTML strictly bounded to `<= 4096` UTF-16 code units.
pub fn format_compact_card_html(feed: &Feed, entry: &Entry) -> String {
    format_compact_card_html_with_options(
        feed,
        entry,
        AppLocale::En,
        chrono_tz::UTC,
        &crate::plugins::RenderOverrides::default(),
    )
}

/// Format `TelegramDeliveryMode::CompactCard` HTML localized to `locale` (UTC default).
pub fn format_compact_card_html_with_locale(
    feed: &Feed,
    entry: &Entry,
    locale: AppLocale,
) -> String {
    format_compact_card_html_with_options(
        feed,
        entry,
        locale,
        chrono_tz::UTC,
        &crate::plugins::RenderOverrides::default(),
    )
}

/// Format `TelegramDeliveryMode::CompactCard` HTML localized to `locale` with plugin overrides.
pub fn format_compact_card_html_with_overrides(
    feed: &Feed,
    entry: &Entry,
    locale: AppLocale,
    overrides: &crate::plugins::RenderOverrides,
) -> String {
    format_compact_card_html_with_options(feed, entry, locale, chrono_tz::UTC, overrides)
}

/// Format `TelegramDeliveryMode::CompactCard` HTML localized to `locale` and route timezone `tz`:
/// - Bold article title at top (`<b>...</b>`)
/// - Clean direct structured summary paragraphs & `• ` bullet list items (no outer `<blockquote>`
///   wrapper, duplicate title / title prefix stripped, word/sentence-boundary truncated at
///   `<= 500` UTF-16 units, with zero-width suppression against false-positive `/cmd`, `@pkg`,
///   and filename-TLD highlights)
/// - Bottom italic metadata line (`<i>Source · Author · MM-DD HH:MM</i>`)
///
/// The optional original article link button is attached separately via
/// [`build_compact_card_reply_markup`] when `RouteOptions.show_read_original` is enabled.
pub fn format_compact_card_html_with_options(
    feed: &Feed,
    entry: &Entry,
    locale: AppLocale,
    tz: Tz,
    overrides: &crate::plugins::RenderOverrides,
) -> String {
    let default_title = if locale.is_zh() {
        "无标题"
    } else {
        "Untitled"
    };
    let raw_title = entry
        .title
        .as_deref()
        .map(collapse_single_line)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_title.to_owned());
    let title = truncate_utf16_word_boundary(&raw_title, 300, "…");
    let header = format!("<b>{}</b>", escape_html(&title));

    let raw_meta = format_telegram_meta_line(feed, entry, tz);
    let meta = truncate_utf16(&raw_meta, 200, "…");
    let meta_footer = if meta.is_empty() {
        String::new()
    } else {
        format!("\n\n<i>{}</i>", escape_html(&meta))
    };

    let raw_summary = extract_compact_digest(entry, overrides, &raw_title);
    if raw_summary.is_empty() {
        let combined = format!("{header}{meta_footer}");
        if utf16_len(&combined) <= MAX_MESSAGE_UTF16_UNITS {
            return combined;
        }
        return format!("<b>{}</b>", escape_html(&truncate_utf16(&title, 256, "…")));
    }

    let fixed_units = utf16_len(&header) + 2 + utf16_len(&meta_footer);
    let max_fit_budget = MAX_MESSAGE_UTF16_UNITS.saturating_sub(fixed_units + 16);
    let mut summary_budget = COMPACT_SUMMARY_MAX_UNITS.min(max_fit_budget);

    for _ in 0..16 {
        if summary_budget == 0 {
            break;
        }
        let clipped_summary = truncate_utf16_word_boundary(&raw_summary, summary_budget, "…");
        let suppressed = suppress_digest_auto_entities(&clipped_summary);
        let escaped_summary = escape_html(&suppressed);
        let candidate = if escaped_summary.is_empty() {
            format!("{header}{meta_footer}")
        } else {
            format!("{header}\n\n{escaped_summary}{meta_footer}")
        };
        if utf16_len(&candidate) <= MAX_MESSAGE_UTF16_UNITS
            && candidate.chars().count() <= MAX_MESSAGE_UTF16_UNITS
        {
            return candidate;
        }
        let over = utf16_len(&candidate).saturating_sub(MAX_MESSAGE_UTF16_UNITS);
        // HTML entity escaping (`&` -> `&amp;`, `<` -> `&lt;`) expands up to 5x, so scale down the
        // unescaped summary budget smoothly instead of wiping it to zero on a single overflow step.
        let mut step = (over / 5).max(16);
        if step >= summary_budget && summary_budget > 16 {
            step = summary_budget / 2;
        }
        summary_budget = summary_budget.saturating_sub(step);
    }

    format!("{header}{meta_footer}")
}

/// Format `TelegramDeliveryMode::MediaMode` strict 3-line minimalist HTML caption (`AppLocale::En` default):
/// 1. Author (fallback to `feed.title`), HTML-escaped
/// 2. `entry.first_sentence` without trailing `.` or `。` (fallback to `entry.title`), HTML-escaped
/// 3. `<a href="{entry.canonical_url}">Link</a>` (`链接` when `AppLocale::ZhCn`; omitted when `None`)
pub fn format_media_mode_caption(feed: &Feed, entry: &Entry, max_utf16_units: usize) -> String {
    format_media_mode_caption_with_locale(feed, entry, max_utf16_units, AppLocale::En)
}

/// Format `TelegramDeliveryMode::MediaMode` 3-line minimalist HTML caption localized to `locale`.
pub fn format_media_mode_caption_with_locale(
    feed: &Feed,
    entry: &Entry,
    max_utf16_units: usize,
    locale: AppLocale,
) -> String {
    format_media_mode_caption_with_overrides(
        feed,
        entry,
        max_utf16_units,
        locale,
        &crate::plugins::RenderOverrides::default(),
    )
}

/// Format `TelegramDeliveryMode::MediaMode` 3-line minimalist HTML caption with plugin overrides
/// (with trailing `"Link"` / `"链接"` line shown by default).
pub fn format_media_mode_caption_with_overrides(
    feed: &Feed,
    entry: &Entry,
    max_utf16_units: usize,
    locale: AppLocale,
    overrides: &crate::plugins::RenderOverrides,
) -> String {
    format_media_mode_caption_with_display_options(
        feed,
        entry,
        max_utf16_units,
        locale,
        overrides,
        true,
    )
}

/// Format `TelegramDeliveryMode::MediaMode` minimalist HTML caption honoring plugin overrides
/// and `RouteOptions.show_read_original`.
///
/// When `show_read_original` is `false`, returns an empty string so Media Mode sends strictly
/// captionless pure media (omitting author, opening sentence, and link).
pub fn format_media_mode_caption_with_display_options(
    feed: &Feed,
    entry: &Entry,
    max_utf16_units: usize,
    locale: AppLocale,
    overrides: &crate::plugins::RenderOverrides,
    show_read_original: bool,
) -> String {
    if !show_read_original {
        return String::new();
    }
    let line1_raw = entry
        .author
        .as_deref()
        .map(collapse_single_line)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let ft = collapse_single_line(&feed.title);
            (!ft.is_empty()).then_some(ft)
        })
        .unwrap_or_else(|| "Feed".to_owned());
    let line1_plain = truncate_utf16(&line1_raw, 160.min(max_utf16_units / 3), "…");
    let line1 = escape_html(&line1_plain);

    let sentence_source = entry
        .first_sentence
        .as_deref()
        .map(collapse_single_line)
        .map(|s| strip_trailing_sentence_period(&s))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            entry
                .title
                .as_deref()
                .map(collapse_single_line)
                .map(|t| strip_trailing_sentence_period(&t))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Update".to_owned());

    let canonical_url = if show_read_original {
        overrides.effective_primary_link(entry)
    } else {
        None
    };

    let link_label = if locale.is_zh() { "链接" } else { "Link" };
    let line3_html =
        canonical_url.map(|url| format!("<a href=\"{}\">{link_label}</a>", escape_html_attr(url)));

    let visible_reserved = utf16_len(&line1_plain)
        + 1
        + canonical_url
            .map(|_| 1 + utf16_len(link_label))
            .unwrap_or(0);
    let line2_budget = max_utf16_units.saturating_sub(visible_reserved);
    let mut line2_plain = truncate_utf16(&sentence_source, line2_budget, "…");
    line2_plain = strip_trailing_sentence_period(&line2_plain);
    let line2 = escape_html(&line2_plain);

    match line3_html {
        Some(link_tag) if visible_reserved <= max_utf16_units => {
            format!("{line1}\n{line2}\n{link_tag}")
        }
        _ => format!("{line1}\n{line2}"),
    }
}

fn strip_trailing_sentence_period(s: &str) -> String {
    s.trim()
        .trim_end_matches(|c: char| matches!(c, '.' | '。') || c.is_whitespace())
        .to_owned()
}

fn max_bytes_for_kind(_kind: MediaAttachmentKind, limits: TelegramTransferLimits) -> u64 {
    // On standard `api.telegram.org`, all media types share the `50 MiB` ceiling (with static
    // images `> 10 MiB` downscaled/transcoded to `<= 10 MiB` JPEG photos). On self-hosted
    // `telegram-bot-api --local`, uploads scale up to `2000 MiB` (with static images up to
    // `200 MiB` transcoded to inline `<= 10 MiB` JPEG photos and larger/animated/long-strip
    // assets promoted to streaming lossless `Document` uploads).
    limits.max_media_bytes
}

fn single_media_method_and_field(kind: MediaAttachmentKind) -> (&'static str, &'static str) {
    match kind {
        MediaAttachmentKind::Image => ("sendPhoto", "photo"),
        MediaAttachmentKind::Video => ("sendVideo", "video"),
        MediaAttachmentKind::Audio => ("sendAudio", "audio"),
        MediaAttachmentKind::Document => ("sendDocument", "document"),
    }
}

fn media_group_type_str(kind: MediaAttachmentKind) -> &'static str {
    match kind {
        MediaAttachmentKind::Image => "photo",
        MediaAttachmentKind::Video => "video",
        MediaAttachmentKind::Audio => "audio",
        MediaAttachmentKind::Document => "document",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MediaGroupBucket {
    Visual,
    Audio,
    Document,
}

fn bucket_for(kind: MediaAttachmentKind) -> MediaGroupBucket {
    match kind {
        MediaAttachmentKind::Image | MediaAttachmentKind::Video => MediaGroupBucket::Visual,
        MediaAttachmentKind::Audio => MediaGroupBucket::Audio,
        MediaAttachmentKind::Document => MediaGroupBucket::Document,
    }
}

fn partition_compatible_media<'a>(items: &[&'a MediaAttachment]) -> Vec<Vec<&'a MediaAttachment>> {
    let mut groups: Vec<Vec<&'a MediaAttachment>> = Vec::new();
    for &item in items {
        let b = bucket_for(item.kind);
        if let Some(last) = groups.last_mut()
            && bucket_for(last[0].kind) == b
        {
            last.push(item);
        } else {
            groups.push(vec![item]);
        }
    }
    groups
}

#[derive(Debug, Clone)]
struct PreparedCover {
    bytes: Bytes,
    mime_type: String,
    filename: String,
}

#[derive(Debug, Clone)]
struct RichMultipartPart {
    field_name: String,
    bytes: Bytes,
    mime_type: String,
    filename: String,
}

#[derive(Debug, Clone)]
struct PreparedUploadItem {
    kind: MediaAttachmentKind,
    payload: MediaPayload,
    mime_type: String,
    filename: String,
    video_meta: VideoMetadata,
    cover: Option<PreparedCover>,
}

impl PreparedUploadItem {
    fn total_upload_bytes(&self) -> u64 {
        self.payload
            .len()
            .saturating_add(self.cover.as_ref().map_or(0, |c| c.bytes.len() as u64))
    }
}

fn can_try_direct_url_pass(item: &MediaAttachment) -> bool {
    match item.kind {
        // Videos must go through our stream fetcher + MP4 metadata parser + multipart upload:
        // Telegram's URL mode silently downgrades videos to unpreviewable `Document` files (with
        // HTTP 200 OK) whenever the origin CDN omits a `.mp4` extension, serves `octet-stream`,
        // or lacks streaming/dimension hints.
        MediaAttachmentKind::Video => false,
        MediaAttachmentKind::Image | MediaAttachmentKind::Audio => true,
        // Extensionless or generic `<enclosure>` URLs are classified as `Document` at ingest;
        // only use direct URL mode when the attachment is explicitly a known document type.
        MediaAttachmentKind::Document => is_explicit_document_attachment(item),
    }
}

fn is_explicit_document_attachment(item: &MediaAttachment) -> bool {
    if let Some(mime) = item.mime_type.as_deref().map(str::trim) {
        let lower = mime.to_ascii_lowercase();
        if lower.starts_with("application/pdf")
            || lower.starts_with("application/zip")
            || lower.starts_with("application/x-rar")
            || lower.starts_with("application/x-7z")
            || lower.starts_with("application/gzip")
            || lower.starts_with("application/x-tar")
            || lower.starts_with("application/msword")
            || lower.starts_with("application/vnd.")
            || lower.starts_with("application/epub+zip")
            || lower.starts_with("application/rtf")
            || lower.starts_with("text/")
        {
            return true;
        }
    }

    let path = Url::parse(&item.url)
        .ok()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|| item.url.to_ascii_lowercase());

    [
        ".pdf", ".zip", ".rar", ".7z", ".gz", ".tar", ".tgz", ".bz2", ".xz", ".doc", ".docx",
        ".xls", ".xlsx", ".ppt", ".pptx", ".txt", ".csv", ".tsv", ".epub", ".rtf", ".json", ".xml",
    ]
    .iter()
    .any(|ext| path.ends_with(ext))
}

async fn normalize_and_inspect_media_payload(
    item: &MediaAttachment,
    fetched: FetchedMediaPayload,
) -> PreparedUploadItem {
    let sniffed = sniff_media_bytes(fetched.payload.head_bytes());

    let kind = match (item.kind, sniffed) {
        (MediaAttachmentKind::Document, Some((detected_kind, _, _))) => detected_kind,
        (MediaAttachmentKind::Image, Some((MediaAttachmentKind::Video, _, _))) => {
            MediaAttachmentKind::Video
        }
        (original, _) => original,
    };

    let (mime_type, canonical_ext) = match kind {
        MediaAttachmentKind::Video => {
            if let Some((MediaAttachmentKind::Video, m, ext)) = sniffed {
                (m.to_owned(), Some(ext))
            } else if fetched
                .content_type
                .as_deref()
                .or(item.mime_type.as_deref())
                .is_some_and(|m| m.eq_ignore_ascii_case("video/webm"))
            {
                ("video/webm".to_owned(), Some("webm"))
            } else {
                // Always normalize ISO-BMFF / QuickTime / generic video streams to `video/mp4` + `.mp4`
                // so Telegram renders an inline streaming player instead of a raw file attachment.
                ("video/mp4".to_owned(), Some("mp4"))
            }
        }
        MediaAttachmentKind::Image => {
            if let Some((MediaAttachmentKind::Image, m, ext)) = sniffed {
                (m.to_owned(), Some(ext))
            } else {
                match fetched
                    .content_type
                    .as_deref()
                    .or(item.mime_type.as_deref())
                {
                    Some("image/png") => ("image/png".to_owned(), Some("png")),
                    Some("image/webp") => ("image/webp".to_owned(), Some("webp")),
                    Some("image/gif") => ("image/gif".to_owned(), Some("gif")),
                    _ => ("image/jpeg".to_owned(), Some("jpg")),
                }
            }
        }
        MediaAttachmentKind::Audio => {
            if let Some((MediaAttachmentKind::Audio, m, ext)) = sniffed {
                (m.to_owned(), Some(ext))
            } else {
                match fetched
                    .content_type
                    .as_deref()
                    .or(item.mime_type.as_deref())
                {
                    Some("audio/ogg") => ("audio/ogg".to_owned(), Some("ogg")),
                    Some("audio/mp4" | "audio/x-m4a") => ("audio/mp4".to_owned(), Some("m4a")),
                    _ => ("audio/mpeg".to_owned(), Some("mp3")),
                }
            }
        }
        MediaAttachmentKind::Document => {
            if let Some((MediaAttachmentKind::Document, m, ext)) = sniffed {
                (m.to_owned(), Some(ext))
            } else {
                let m = fetched
                    .content_type
                    .as_deref()
                    .or(item.mime_type.as_deref())
                    .unwrap_or("application/octet-stream")
                    .to_owned();
                (m, None)
            }
        }
    };

    let filename = match canonical_ext {
        Some(ext) => ensure_filename_extension(&fetched.filename, ext),
        None => fetched.filename,
    };

    let video_meta = if kind == MediaAttachmentKind::Video {
        parse_mp4_metadata_for_payload(&fetched.payload).await
    } else {
        VideoMetadata::default()
    };

    PreparedUploadItem {
        kind,
        payload: fetched.payload,
        mime_type,
        filename,
        video_meta,
        cover: None,
    }
}

async fn parse_mp4_metadata_for_payload(payload: &MediaPayload) -> VideoMetadata {
    match payload {
        MediaPayload::Memory(bytes) => parse_mp4_metadata(bytes),
        MediaPayload::Spooled { file, .. } => {
            match read_mp4_moov_payload_from_file(file.path()).await {
                Some(moov_payload) => parse_mp4_moov_payload(&moov_payload),
                None => VideoMetadata::default(),
            }
        }
    }
}

fn ensure_filename_extension(raw_filename: &str, canonical_ext: &str) -> String {
    let expected_suffix = format!(".{canonical_ext}");
    if raw_filename
        .to_ascii_lowercase()
        .ends_with(&expected_suffix)
    {
        return raw_filename.to_owned();
    }

    let stem = raw_filename
        .rsplit_once('.')
        .map(|(base, _)| base)
        .filter(|base| !base.is_empty())
        .unwrap_or(raw_filename);
    let clean_stem = if stem.is_empty() { "media" } else { stem };
    format!("{clean_stem}.{canonical_ext}")
}

/// Inspect magic bytes at the start of a downloaded media buffer to detect actual container format.
pub fn sniff_media_bytes(
    bytes: &[u8],
) -> Option<(MediaAttachmentKind, &'static str, &'static str)> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some((MediaAttachmentKind::Image, "image/jpeg", "jpg"));
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((MediaAttachmentKind::Image, "image/png", "png"));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some((MediaAttachmentKind::Image, "image/gif", "gif"));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some((MediaAttachmentKind::Image, "image/webp", "webp"));
    }

    // ISO Base Media File Format (`ftyp` box at offset 4..8): MP4, M4V, MOV, M4A, 3GP
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let major_brand = &bytes[8..12];
        if matches!(major_brand, b"M4A " | b"M4B ") {
            return Some((MediaAttachmentKind::Audio, "audio/mp4", "m4a"));
        }
        if !matches!(major_brand, b"avif" | b"avis" | b"heic" | b"heix" | b"mif1") {
            return Some((MediaAttachmentKind::Video, "video/mp4", "mp4"));
        }
    }
    if bytes.len() >= 8 && matches!(&bytes[4..8], b"moov" | b"wide") {
        let meta = parse_mp4_metadata(bytes);
        if meta.width.is_some() || meta.duration_secs.is_some() {
            return Some((MediaAttachmentKind::Video, "video/mp4", "mp4"));
        }
    }

    // WebM / Matroska EBML header
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some((MediaAttachmentKind::Video, "video/webm", "webm"));
    }

    // MP3 (ID3v2 tag or MPEG ADTS sync word)
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        return Some((MediaAttachmentKind::Audio, "audio/mpeg", "mp3"));
    }
    if bytes.starts_with(b"OggS") {
        return Some((MediaAttachmentKind::Audio, "audio/ogg", "ogg"));
    }
    if bytes.starts_with(b"%PDF-") {
        return Some((MediaAttachmentKind::Document, "application/pdf", "pdf"));
    }

    None
}

/// Lightweight, zero-dependency ISO-BMFF (`MP4` / `MOV` / `M4V`) parser that extracts
/// display `width`, `height`, and `duration_secs` from `moov -> mvhd / tkhd / stsd`.
pub fn parse_mp4_metadata(bytes: &[u8]) -> VideoMetadata {
    let Some(moov_payload) = find_mp4_box_payload(bytes, b"moov") else {
        return VideoMetadata::default();
    };
    parse_mp4_moov_payload(moov_payload)
}

/// Extract display `width`, `height`, and `duration_secs` directly from the raw payload bytes of
/// an ISO-BMFF `moov` box (shared by in-memory buffers and seek-based disk-spooled MP4 files).
pub fn parse_mp4_moov_payload(moov_payload: &[u8]) -> VideoMetadata {
    let mut meta = VideoMetadata::default();

    if let Some(mvhd) = find_mp4_box_payload(moov_payload, b"mvhd") {
        meta.duration_secs = parse_mvhd_or_mdhd_duration(mvhd);
    }

    for (box_type, trak_payload) in Mp4BoxIter::new(moov_payload) {
        if &box_type != b"trak" {
            continue;
        }

        if meta.duration_secs.is_none()
            && let Some(mdia) = find_mp4_box_payload(trak_payload, b"mdia")
            && let Some(mdhd) = find_mp4_box_payload(mdia, b"mdhd")
        {
            meta.duration_secs = parse_mvhd_or_mdhd_duration(mdhd);
        }

        if meta.width.is_none() || meta.height.is_none() {
            let mut tkhd_dims: Option<(u32, u32, bool)> = None;
            if let Some(tkhd) = find_mp4_box_payload(trak_payload, b"tkhd") {
                tkhd_dims = parse_tkhd_dimensions(tkhd);
            }

            let rotated_90_or_270 = tkhd_dims.map(|(_, _, r)| r).unwrap_or(false);
            if let Some((w, h, _)) = tkhd_dims
                && w > 0
                && h > 0
            {
                meta.width = Some(w);
                meta.height = Some(h);
                continue;
            }

            if let Some(mdia) = find_mp4_box_payload(trak_payload, b"mdia")
                && let Some(minf) = find_mp4_box_payload(mdia, b"minf")
                && let Some(stbl) = find_mp4_box_payload(minf, b"stbl")
                && let Some(stsd) = find_mp4_box_payload(stbl, b"stsd")
                && let Some((w, h)) = parse_stsd_dimensions(stsd)
            {
                let (final_w, final_h) = if rotated_90_or_270 { (h, w) } else { (w, h) };
                meta.width = Some(final_w);
                meta.height = Some(final_h);
            }
        }
    }

    meta
}

struct Mp4BoxIter<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Mp4BoxIter<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }
}

impl<'a> Iterator for Mp4BoxIter<'a> {
    type Item = ([u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset.checked_add(8)? > self.data.len() {
            return None;
        }
        let size32 =
            u32::from_be_bytes(self.data[self.offset..self.offset + 4].try_into().ok()?) as usize;
        let box_type: [u8; 4] = self.data[self.offset + 4..self.offset + 8]
            .try_into()
            .ok()?;

        let (header_len, total_size) = if size32 == 1 {
            if self.offset.checked_add(16)? > self.data.len() {
                return None;
            }
            let size64 = u64::from_be_bytes(
                self.data[self.offset + 8..self.offset + 16]
                    .try_into()
                    .ok()?,
            );
            let total = usize::try_from(size64).ok()?;
            if total < 16 {
                return None;
            }
            (16usize, total)
        } else if size32 == 0 {
            (8usize, self.data.len() - self.offset)
        } else if size32 >= 8 {
            (8usize, size32)
        } else {
            return None;
        };

        let end = self.offset.checked_add(total_size)?;
        if end > self.data.len() {
            self.offset = self.data.len();
            return None;
        }
        let payload = &self.data[self.offset + header_len..end];
        self.offset = end;
        Some((box_type, payload))
    }
}

fn find_mp4_box_payload<'a>(data: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    for (box_type, payload) in Mp4BoxIter::new(data) {
        if &box_type == target {
            return Some(payload);
        }
    }
    None
}

fn parse_mvhd_or_mdhd_duration(payload: &[u8]) -> Option<u32> {
    let version = *payload.first()?;
    let (timescale, duration) = if version == 0 {
        if payload.len() < 20 {
            return None;
        }
        let ts = u32::from_be_bytes(payload[12..16].try_into().ok()?);
        let dur = u32::from_be_bytes(payload[16..20].try_into().ok()?);
        if dur == u32::MAX {
            return None;
        }
        (ts, u64::from(dur))
    } else if version == 1 {
        if payload.len() < 32 {
            return None;
        }
        let ts = u32::from_be_bytes(payload[20..24].try_into().ok()?);
        let dur = u64::from_be_bytes(payload[24..32].try_into().ok()?);
        if dur == u64::MAX {
            return None;
        }
        (ts, dur)
    } else {
        return None;
    };

    if timescale == 0 || duration == 0 {
        return None;
    }

    let secs = ((duration as f64) / (timescale as f64)).round();
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    u32::try_from(secs as u64).ok().map(|s| s.max(1))
}

fn parse_tkhd_dimensions(payload: &[u8]) -> Option<(u32, u32, bool)> {
    let version = *payload.first()?;
    let (matrix_offset, dims_offset) = match version {
        0 if payload.len() >= 84 => (40usize, 76usize),
        1 if payload.len() >= 96 => (52usize, 88usize),
        _ => return None,
    };

    let a = i32::from_be_bytes(payload[matrix_offset..matrix_offset + 4].try_into().ok()?);
    let b = i32::from_be_bytes(
        payload[matrix_offset + 4..matrix_offset + 8]
            .try_into()
            .ok()?,
    );
    let c = i32::from_be_bytes(
        payload[matrix_offset + 12..matrix_offset + 16]
            .try_into()
            .ok()?,
    );
    let d = i32::from_be_bytes(
        payload[matrix_offset + 16..matrix_offset + 20]
            .try_into()
            .ok()?,
    );

    let rotated_90_or_270 = a == 0 && d == 0 && (b != 0 || c != 0);

    let width_fixed = u32::from_be_bytes(payload[dims_offset..dims_offset + 4].try_into().ok()?);
    let height_fixed =
        u32::from_be_bytes(payload[dims_offset + 4..dims_offset + 8].try_into().ok()?);
    let width = width_fixed >> 16;
    let height = height_fixed >> 16;

    let (final_w, final_h) = if rotated_90_or_270 {
        (height, width)
    } else {
        (width, height)
    };
    Some((final_w, final_h, rotated_90_or_270))
}

fn parse_stsd_dimensions(payload: &[u8]) -> Option<(u32, u32)> {
    if payload.len() < 16 {
        return None;
    }
    for (entry_type, entry_payload) in Mp4BoxIter::new(&payload[8..]) {
        if matches!(
            &entry_type,
            b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"vp08" | b"vp09" | b"av01" | b"mp4v"
        ) && entry_payload.len() >= 28
        {
            let w = u32::from(u16::from_be_bytes(entry_payload[24..26].try_into().ok()?));
            let h = u32::from(u16::from_be_bytes(entry_payload[26..28].try_into().ok()?));
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
    }
    None
}

fn partition_compatible_uploaded<'a>(
    items: &'a [PreparedUploadItem],
    max_batch_bytes: u64,
) -> Vec<Vec<&'a PreparedUploadItem>> {
    let mut groups: Vec<Vec<&'a PreparedUploadItem>> = Vec::new();
    let mut group_bytes: Vec<u64> = Vec::new();
    for item in items {
        let b = bucket_for(item.kind);
        let item_size = item.total_upload_bytes();
        if let (Some(last), Some(last_bytes)) = (groups.last_mut(), group_bytes.last_mut())
            && bucket_for(last[0].kind) == b
            && last.len() < MEDIA_GROUP_BATCH_SIZE
            && last_bytes.saturating_add(item_size) <= max_batch_bytes
        {
            last.push(item);
            *last_bytes = last_bytes.saturating_add(item_size);
        } else {
            groups.push(vec![item]);
            group_bytes.push(item_size);
        }
    }
    groups
}

enum MediaBatchOutcome {
    Sent {
        message_ids: Vec<i64>,
        warnings: Vec<String>,
    },
    /// Pure-media mode (`show_read_original == false`) skipped an all-failed batch without sending
    /// any degraded text/link fallback.
    SkippedAllFailed { warnings: Vec<String> },
    RetryBatch {
        retry_after_secs: Option<u64>,
        diagnostic: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaFetchFailureKind {
    Transient,
    Permanent,
}

enum ItemFetchOutcome {
    Ready(PreparedUploadItem),
    ReadyWithDegradedLink {
        prepared: PreparedUploadItem,
        degraded_url: String,
        reason: String,
    },
    Failed {
        url: String,
        kind: MediaFetchFailureKind,
        retry_after_secs: Option<u64>,
        reason: String,
    },
}

fn normalized_url_host(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.trim();
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

fn format_degraded_batch_warnings(degraded_urls: &[String], notes: &[String]) -> Vec<String> {
    if degraded_urls.is_empty() {
        return Vec::new();
    }
    let summary = notes.iter().take(2).cloned().collect::<Vec<_>>().join("; ");
    if summary.is_empty() {
        vec![format!(
            "Degraded {} media item(s) to links",
            degraded_urls.len()
        )]
    } else {
        vec![format!(
            "Degraded {} media item(s) to links ({summary})",
            degraded_urls.len()
        )]
    }
}

fn extract_retry_after_hint(msg: &str) -> Option<u64> {
    let marker = "(retry_after=";
    let start = msg.find(marker)? + marker.len();
    let rest = &msg[start..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok()
}

fn extract_http_status_code_from_msg(lower: &str) -> Option<u16> {
    for marker in ["returned http ", "http status "] {
        if let Some(pos) = lower.find(marker) {
            let rest = &lower[pos + marker.len()..];
            let digits: String = rest.chars().take(3).collect();
            if digits.len() == 3
                && digits.chars().all(|c| c.is_ascii_digit())
                && let Ok(code) = digits.parse::<u16>()
            {
                return Some(code);
            }
        }
    }
    None
}

fn classify_media_fetch_error(err: &AppError) -> (MediaFetchFailureKind, Option<u64>) {
    match err {
        AppError::SsrfBlocked(_) | AppError::Validation(_) => {
            (MediaFetchFailureKind::Permanent, None)
        }
        AppError::RateLimited {
            retry_after_secs, ..
        } => (MediaFetchFailureKind::Transient, *retry_after_secs),
        AppError::Upstream(msg) => {
            let retry_after = extract_retry_after_hint(msg);
            let lower = msg.to_ascii_lowercase();
            if lower.contains("exceeds maximum allowed size")
                || lower.contains("exceeded maximum allowed size")
                || lower.contains("exceeded cap")
                || lower.contains("exceeds cap")
                || lower.contains("redirect loop")
                || lower.contains("exceeded maximum redirect hops")
                || lower.contains("redirect hops")
                || lower.contains("missing location header")
                || lower.contains("non-ascii location")
                || lower.contains("live hls")
                || lower.contains("encrypted hls")
                || lower.contains("unsupported")
                || lower.contains("mock 404")
            {
                return (MediaFetchFailureKind::Permanent, None);
            }
            if let Some(code) = extract_http_status_code_from_msg(&lower) {
                return match code {
                    408 | 425 | 429 | 500..=599 => (MediaFetchFailureKind::Transient, retry_after),
                    400..=499 => (MediaFetchFailureKind::Permanent, None),
                    _ => (MediaFetchFailureKind::Transient, retry_after),
                };
            }
            (MediaFetchFailureKind::Transient, retry_after)
        }
        _ => (MediaFetchFailureKind::Permanent, None),
    }
}

fn build_raw_multipart_part(
    bytes: &Bytes,
    filename: &str,
    mime_type: &str,
) -> Result<Part, TgCallError> {
    let len = bytes.len() as u64;
    let part = Part::stream_with_length(reqwest::Body::from(bytes.clone()), len)
        .file_name(filename.to_owned());
    part.mime_str(mime_type)
        .or_else(|_| {
            Part::stream_with_length(reqwest::Body::from(bytes.clone()), len)
                .file_name(filename.to_owned())
                .mime_str("application/octet-stream")
        })
        .map_err(|err| TgCallError {
            status_code: None,
            description: format!("invalid multipart MIME type: {err}"),
            retry_after_secs: None,
            network_error: false,
            ssrf_blocked: None,
        })
}

fn collect_entry_video_posters(
    entry: &Entry,
    overrides: &crate::plugins::RenderOverrides,
) -> HashMap<String, String> {
    let mut posters = HashMap::new();
    if let Some(html) = overrides.effective_content_html(entry) {
        posters.extend(extract_video_posters_from_html(html));
    }
    for m in entry.media() {
        if let Some(ref p) = m.poster_url {
            posters.entry(m.url.clone()).or_insert_with(|| p.clone());
        }
    }
    posters
}

fn downgrade_failed_hls_blocks(
    blocks: &mut Vec<Block>,
    failed_urls: &HashMap<String, Option<String>>,
    fallback_target: Option<&str>,
    link_label: &str,
) {
    let mut idx = 0;
    while idx < blocks.len() {
        match &mut blocks[idx] {
            Block::Media(m) => {
                if m.kind == MediaKind::Video
                    && let Some(poster_opt) = failed_urls.get(&m.src)
                {
                    let link_href = fallback_target
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| m.src.clone());
                    if let Some(poster) = poster_opt {
                        m.kind = MediaKind::Photo;
                        m.src = poster.clone();
                        idx += 1;
                        blocks.insert(
                            idx,
                            Block::Paragraph(vec![Inline::Link {
                                href: link_href,
                                content: vec![Inline::Text(link_label.to_owned())],
                            }]),
                        );
                    } else {
                        blocks[idx] = Block::Paragraph(vec![Inline::Link {
                            href: link_href,
                            content: vec![Inline::Text(link_label.to_owned())],
                        }]);
                    }
                }
            }
            Block::Collage { media, .. } | Block::Slideshow { media, .. } => {
                media.retain_mut(|m| {
                    if m.kind == MediaKind::Video
                        && let Some(poster_opt) = failed_urls.get(&m.src)
                    {
                        if let Some(poster) = poster_opt {
                            m.kind = MediaKind::Photo;
                            m.src = poster.clone();
                            true
                        } else {
                            false
                        }
                    } else {
                        true
                    }
                });
            }
            Block::List { items, .. } => {
                for it in items {
                    downgrade_failed_hls_blocks(
                        &mut it.blocks,
                        failed_urls,
                        fallback_target,
                        link_label,
                    );
                }
            }
            Block::Quote { blocks: inner, .. } | Block::Details { blocks: inner, .. } => {
                downgrade_failed_hls_blocks(inner, failed_urls, fallback_target, link_label);
            }
            _ => {}
        }
        idx += 1;
    }
}

async fn build_prepared_multipart_part(item: &PreparedUploadItem) -> Result<Part, TgCallError> {
    let default_mime = match item.kind {
        MediaAttachmentKind::Image => "image/jpeg",
        MediaAttachmentKind::Video => "video/mp4",
        MediaAttachmentKind::Audio => "audio/mpeg",
        MediaAttachmentKind::Document => "application/octet-stream",
    };

    match item
        .payload
        .to_multipart_part(&item.filename, &item.mime_type)
        .await
    {
        Ok(part) => Ok(part),
        Err(_) => item
            .payload
            .to_multipart_part(&item.filename, default_mime)
            .await
            .map_err(|err| TgCallError {
                status_code: None,
                description: format!("failed to build multipart upload part: {err}"),
                retry_after_secs: None,
                network_error: false,
                ssrf_blocked: None,
            }),
    }
}

fn reply_parameters_json(root_message_id: i64) -> Value {
    json!({
        "message_id": root_message_id,
        "allow_sending_without_reply": true,
    })
}

fn is_custom_api_base_url(cfg: &TelegramChannelConfig) -> bool {
    let Some(raw) = cfg
        .api_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let normalized = raw.trim_end_matches('/').to_ascii_lowercase();
    normalized != DEFAULT_TELEGRAM_API_BASE_URL
}

fn classify_local_mode_probe_response(err_code: i32, desc: &str) -> bool {
    let lower = desc.to_ascii_lowercase();
    err_code == 400
        && lower.contains("chat not found")
        && !lower.contains("inputfile")
        && !lower.contains("no photo")
}

fn is_size_cap_error_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("exceeds maximum allowed size")
        || lower.contains("exceeded maximum allowed size")
        || lower.contains("exceeded cap")
        || lower.contains("exceeds cap")
        || lower.contains("out of bounds")
        || lower.contains("byte cap")
}

fn adaptive_transfer_timeout(expected_bytes: u64) -> Duration {
    // Allow at least 180s and scale conservatively at 512 KiB/s up to 3600s (1 hour) so
    // multi-hundred-MiB / 2000 MiB transfers on `--local` Bot API never abort prematurely while
    // active bytes are still flowing (`30s` per-chunk idle timeout still catches stalls fast).
    let scaled_secs = expected_bytes / (512 * 1024);
    Duration::from_secs(scaled_secs).clamp(MULTIPART_UPLOAD_TIMEOUT, MAX_ADAPTIVE_TRANSFER_TIMEOUT)
}

async fn run_with_lease_heartbeat<F, T>(
    checkpoint_sink: Option<&dyn crate::channels::CheckpointSink>,
    fut: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    let Some(sink) = checkpoint_sink else {
        return fut.await;
    };
    tokio::pin!(fut);
    let mut ticker = tokio::time::interval(Duration::from_secs(30));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    loop {
        tokio::select! {
            res = &mut fut => return res,
            _ = ticker.tick() => {
                let _ = sink.renew_lease().await;
            }
        }
    }
}

fn format_media_hyperlink(url: &str, index_one_based: usize, locale: AppLocale) -> String {
    let label = if locale.is_zh() {
        format!("媒体 {index_one_based}")
    } else {
        format!("Media {index_one_based}")
    };
    format!("<a href=\"{}\">{label}</a>", escape_html_attr(url))
}

fn append_degraded_links_to_caption(
    base_caption: Option<&str>,
    degraded_urls: &[String],
    entry: &Entry,
    locale: AppLocale,
) -> (Option<String>, Vec<String>, usize) {
    let canonical = entry.canonical_url.as_deref().map(str::trim);
    let mut current = base_caption.unwrap_or("").to_owned();
    let mut overflow = Vec::new();
    let mut has_link_line = current.contains("<a href=");
    let mut media_idx = 0usize;
    let mut first_overflow_idx = 1usize;

    for url in degraded_urls {
        if canonical == Some(url.as_str()) && base_caption.is_some() {
            continue;
        }
        media_idx += 1;
        let tag = format_media_hyperlink(url, media_idx, locale);
        let sep = if current.is_empty() {
            ""
        } else if has_link_line {
            " · "
        } else {
            "\n"
        };
        let needed_visible = visible_html_utf16_len(sep) + visible_html_utf16_len(&tag);
        if overflow.is_empty()
            && visible_html_utf16_len(&current) + needed_visible <= MAX_CAPTION_UTF16_UNITS
        {
            current.push_str(sep);
            current.push_str(&tag);
            has_link_line = true;
            first_overflow_idx = media_idx + 1;
        } else {
            overflow.push(url.clone());
        }
    }

    if visible_html_utf16_len(&current) > MAX_CAPTION_UTF16_UNITS {
        current = clamp_caption_html_utf16(&current, MAX_CAPTION_UTF16_UNITS);
    }

    let opt = (!current.is_empty()).then_some(current);
    (opt, overflow, first_overflow_idx)
}

/// Count visible UTF-16 code units of a Telegram HTML snippet (ignoring HTML markup tags and
/// counting common HTML entities `&amp;`, `&lt;`, `&gt;`, `&quot;` as 1 visible character each,
/// matching Telegram Bot API's caption/message entity length accounting).
fn visible_html_utf16_len(html: &str) -> usize {
    let mut visible = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => visible.push(ch),
            _ => {}
        }
    }
    let decoded = crate::ingest::html::decode_html_attr_entities(&visible);
    utf16_len(&decoded)
}

/// Safely clamp an HTML caption to at most `max_units` visible UTF-16 code units without splitting
/// an `<a href="...">...</a>` tag or HTML entity in half.
fn clamp_caption_html_utf16(html: &str, max_units: usize) -> String {
    if visible_html_utf16_len(html) <= max_units {
        return html.to_owned();
    }
    let lines: Vec<&str> = html.lines().collect();
    if let Some((&last_line, body_lines)) = lines.split_last()
        && last_line.contains("<a href=")
        && !body_lines.is_empty()
    {
        let link_units = visible_html_utf16_len(last_line);
        if link_units + 1 < max_units {
            let body_budget = max_units - link_units - 1;
            let body = body_lines.join("\n");
            let truncated_body = truncate_escaped_html_utf16(&body, body_budget);
            return if truncated_body.is_empty() {
                last_line.to_owned()
            } else {
                format!("{truncated_body}\n{last_line}")
            };
        }
        // Link line alone exceeds visible budget: fall back to body text without breaking tags.
        let body = body_lines.join("\n");
        return truncate_escaped_html_utf16(&body, max_units);
    }

    truncate_escaped_html_utf16(html, max_units)
}

/// Truncate plain/entity-escaped text to `max_units` UTF-16 units without breaking an `&...;` entity
/// or leaving an unclosed HTML tag.
fn truncate_escaped_html_utf16(text: &str, max_units: usize) -> String {
    let stripped = if text.contains('<') {
        let mut plain = String::with_capacity(text.len());
        let mut in_tag = false;
        for ch in text.chars() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => plain.push(ch),
                _ => {}
            }
        }
        plain
    } else {
        text.to_owned()
    };

    let mut clipped = truncate_utf16(&stripped, max_units, "…");
    // Avoid truncating mid-entity (e.g. `&am…`).
    if let Some(amp_idx) = clipped.rfind('&') {
        let tail = &clipped[amp_idx..];
        if !tail.contains(';') && tail.len() <= 10 {
            clipped.truncate(amp_idx);
            let trimmed = clipped.trim_end();
            clipped = if trimmed.is_empty() {
                String::new()
            } else {
                format!("{trimmed}…")
            };
        }
    }
    clipped
}

fn compose_degraded_text_message(
    feed: &Feed,
    entry: &Entry,
    batch_idx: usize,
    degraded_urls: &[String],
    locale: AppLocale,
    overrides: &crate::plugins::RenderOverrides,
    show_read_original: bool,
) -> String {
    let canonical = entry.canonical_url.as_deref().map(str::trim);
    let primary = overrides.effective_primary_link(entry);
    let mut out = if batch_idx == 0 {
        format_media_mode_caption_with_display_options(
            feed,
            entry,
            MAX_MESSAGE_UTF16_UNITS,
            locale,
            overrides,
            show_read_original,
        )
    } else {
        String::new()
    };
    let mut has_link_line = out.contains("<a href=");
    let mut media_idx = 0usize;

    for url in degraded_urls {
        if batch_idx == 0 && (canonical == Some(url.as_str()) || primary == Some(url.as_str())) {
            continue;
        }
        media_idx += 1;
        let tag = format_media_hyperlink(url, media_idx, locale);
        let sep = if out.is_empty() {
            ""
        } else if has_link_line {
            " · "
        } else {
            "\n"
        };
        if visible_html_utf16_len(&out) + visible_html_utf16_len(sep) + visible_html_utf16_len(&tag)
            <= MAX_MESSAGE_UTF16_UNITS
        {
            out.push_str(sep);
            out.push_str(&tag);
            has_link_line = true;
        }
    }
    out
}

fn format_overflow_links(urls: &[String], start_media_idx: usize, locale: AppLocale) -> String {
    let mut out = String::new();
    for (idx, url) in urls.iter().enumerate() {
        let tag = format_media_hyperlink(url, start_media_idx + idx, locale);
        let sep = if out.is_empty() { "" } else { " · " };
        if utf16_len(&out) + utf16_len(sep) + utf16_len(&tag) <= MAX_MESSAGE_UTF16_UNITS {
            out.push_str(sep);
            out.push_str(&tag);
        }
    }
    out
}

#[derive(Clone)]
struct TgCheckpointState {
    next_batch_offset: usize,
    sent_message_ids: Vec<i64>,
    degraded_to_compact: bool,
}

impl TgCheckpointState {
    fn into_checkpoint(self) -> DeliveryCheckpoint {
        DeliveryCheckpoint::Telegram {
            next_batch_offset: self.next_batch_offset,
            sent_message_ids: self.sent_message_ids,
            degraded_to_compact: self.degraded_to_compact,
        }
    }
}

fn extract_telegram_checkpoint(cp: &Option<DeliveryCheckpoint>) -> TgCheckpointState {
    match cp {
        Some(DeliveryCheckpoint::Telegram {
            next_batch_offset,
            sent_message_ids,
            degraded_to_compact,
        }) => TgCheckpointState {
            next_batch_offset: *next_batch_offset,
            sent_message_ids: sent_message_ids.clone(),
            degraded_to_compact: *degraded_to_compact,
        },
        _ => TgCheckpointState {
            next_batch_offset: 0,
            sent_message_ids: Vec::new(),
            degraded_to_compact: false,
        },
    }
}

#[derive(Debug, Deserialize)]
struct TgApiResponse<T> {
    ok: bool,
    result: Option<T>,
    #[serde(default)]
    error_code: Option<i32>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<TgResponseParameters>,
}

#[derive(Debug, Deserialize)]
struct TgResponseParameters {
    #[serde(default)]
    retry_after: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TgUser {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    first_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TgChat {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    first_name: Option<String>,
    #[serde(default)]
    last_name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct TgSentMessage {
    message_id: i64,
}

fn map_tg_reqwest_error(context: &str, err: reqwest::Error) -> AppError {
    if let Some(detail) = find_ssrf_blocked_in_error(&err) {
        return AppError::SsrfBlocked(detail);
    }
    AppError::Upstream(format!("{context}: {err}"))
}

#[derive(Debug)]
struct TgCallError {
    status_code: Option<i32>,
    description: String,
    retry_after_secs: Option<u64>,
    network_error: bool,
    ssrf_blocked: Option<String>,
}

impl TgCallError {
    fn from_reqwest(err: reqwest::Error) -> Self {
        let ssrf_blocked = find_ssrf_blocked_in_error(&err);
        Self {
            status_code: err.status().map(|s| i32::from(s.as_u16())),
            description: format!("Telegram network/HTTP error: {err}"),
            retry_after_secs: None,
            network_error: ssrf_blocked.is_none(),
            ssrf_blocked,
        }
    }

    fn is_rich_method_unsupported(&self) -> bool {
        match self.status_code {
            Some(code) => is_rich_method_unsupported(code, &self.description),
            None => false,
        }
    }

    fn is_rich_content_error(&self) -> bool {
        if self.status_code != Some(400) || self.is_rich_method_unsupported() {
            return false;
        }
        let lower = self.description.to_ascii_lowercase();
        // Exclude destination/permission/topic errors (both human-readable and Telegram RPC codes)
        // that CompactCard cannot resolve.
        !(lower.contains("chat not found")
            || lower.contains("chat_not_found")
            || lower.contains("chat_id is empty")
            || lower.contains("peer_id_invalid")
            || lower.contains("chat_write_forbidden")
            || lower.contains("channel_private")
            || lower.contains("user not found")
            || lower.contains("user_not_found")
            || lower.contains("user_is_blocked")
            || lower.contains("bot was blocked")
            || lower.contains("bot was kicked")
            || lower.contains("have no rights")
            || lower.contains("not enough rights")
            || lower.contains("message thread not found")
            || lower.contains("message_thread_not_found")
            || lower.contains("topic_deleted")
            || lower.contains("topic_closed")
            || lower.contains("group chat was upgraded"))
    }

    fn is_url_media_fetch_error(&self) -> bool {
        if self.status_code != Some(400) {
            return false;
        }
        let lower = self.description.to_ascii_lowercase();
        lower.contains("webpage_curl_failed")
            || lower.contains("webpage_media_empty")
            || lower.contains("failed to get http url content")
            || lower.contains("wrong file identifier/http url specified")
            || lower.contains("wrong type of the web page content")
            || lower.contains("photo_invalid_dimensions")
            || lower.contains("photo_save_file_invalid")
            || lower.contains("file is too big")
            || lower.contains("failed to send message #")
    }

    fn into_app_error(self) -> AppError {
        if let Some(reason) = self.ssrf_blocked {
            return AppError::SsrfBlocked(reason);
        }
        match self.status_code {
            Some(401) => AppError::Unauthorized(self.description),
            Some(403) => AppError::Forbidden(self.description),
            Some(429) => AppError::RateLimited {
                message: self.description,
                retry_after_secs: self.retry_after_secs,
            },
            _ => AppError::Upstream(self.description),
        }
    }
}

fn is_rich_method_unsupported(code: i32, description: &str) -> bool {
    if code == 404 || code == 501 {
        return true;
    }
    let lower = description.to_ascii_lowercase();
    lower.contains("method not found")
        || lower.contains("unknown method")
        || lower.contains("method is not available")
}

async fn parse_single_message_response(
    method: &str,
    resp: reqwest::Response,
) -> Result<i64, TgCallError> {
    let http_status = i32::from(resp.status().as_u16());
    if (300..=399).contains(&http_status) {
        let reason = format!("Telegram Bot API redirect (HTTP {http_status}) is disallowed");
        return Err(TgCallError {
            status_code: Some(http_status),
            description: reason.clone(),
            retry_after_secs: None,
            network_error: false,
            ssrf_blocked: Some(reason),
        });
    }
    let header_retry = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());

    let raw_bytes = resp.bytes().await.map_err(TgCallError::from_reqwest)?;
    let parsed: TgApiResponse<TgSentMessage> = match serde_json::from_slice(&raw_bytes) {
        Ok(val) => val,
        Err(err) => {
            let preview = String::from_utf8_lossy(&raw_bytes);
            return Err(TgCallError {
                status_code: Some(http_status),
                description: format!(
                    "Telegram {method} returned non-JSON HTTP {http_status} ({err}): {}",
                    truncate_utf16(&preview, 200, "…")
                ),
                retry_after_secs: header_retry,
                network_error: false,
                ssrf_blocked: None,
            });
        }
    };

    if parsed.ok
        && let Some(msg) = parsed.result
    {
        return Ok(msg.message_id);
    }

    let code = parsed.error_code.unwrap_or(http_status);
    let desc = parsed
        .description
        .unwrap_or_else(|| format!("Telegram {method} failed with code {code}"));
    let retry_after = parsed
        .parameters
        .and_then(|p| p.retry_after)
        .or(header_retry)
        .or_else(|| parse_retry_after_from_description(&desc));

    Err(TgCallError {
        status_code: Some(code),
        description: desc,
        retry_after_secs: retry_after,
        network_error: false,
        ssrf_blocked: None,
    })
}

async fn parse_media_group_response(resp: reqwest::Response) -> Result<Vec<i64>, TgCallError> {
    let http_status = i32::from(resp.status().as_u16());
    if (300..=399).contains(&http_status) {
        let reason = format!("Telegram Bot API redirect (HTTP {http_status}) is disallowed");
        return Err(TgCallError {
            status_code: Some(http_status),
            description: reason.clone(),
            retry_after_secs: None,
            network_error: false,
            ssrf_blocked: Some(reason),
        });
    }
    let header_retry = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());

    let raw_bytes = resp.bytes().await.map_err(TgCallError::from_reqwest)?;
    let parsed: TgApiResponse<Vec<TgSentMessage>> = match serde_json::from_slice(&raw_bytes) {
        Ok(val) => val,
        Err(err) => {
            let preview = String::from_utf8_lossy(&raw_bytes);
            return Err(TgCallError {
                status_code: Some(http_status),
                description: format!(
                    "Telegram sendMediaGroup returned non-JSON HTTP {http_status} ({err}): {}",
                    truncate_utf16(&preview, 200, "…")
                ),
                retry_after_secs: header_retry,
                network_error: false,
                ssrf_blocked: None,
            });
        }
    };

    if parsed.ok
        && let Some(msgs) = parsed.result
    {
        return Ok(msgs.into_iter().map(|m| m.message_id).collect());
    }

    let code = parsed.error_code.unwrap_or(http_status);
    let desc = parsed
        .description
        .unwrap_or_else(|| format!("Telegram sendMediaGroup failed with code {code}"));
    let retry_after = parsed
        .parameters
        .and_then(|p| p.retry_after)
        .or(header_retry)
        .or_else(|| parse_retry_after_from_description(&desc));

    Err(TgCallError {
        status_code: Some(code),
        description: desc,
        retry_after_secs: retry_after,
        network_error: false,
        ssrf_blocked: None,
    })
}

fn parse_retry_after_from_description(desc: &str) -> Option<u64> {
    let lower = desc.to_ascii_lowercase();
    let rest = lower.split("retry after ").nth(1)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u64>().ok().filter(|&v| v > 0)
}

fn classify_telegram_error(
    err: TgCallError,
    checkpoint: Option<DeliveryCheckpoint>,
) -> DeliveryOutcome {
    if err.network_error {
        return DeliveryOutcome::Retry {
            retry_after_secs: None,
            status_code: err.status_code,
            checkpoint,
            diagnostic: err.description,
            cooldown_credential_group: false,
        };
    }

    match err.status_code {
        Some(429) => DeliveryOutcome::Retry {
            retry_after_secs: err.retry_after_secs,
            status_code: Some(429),
            checkpoint,
            diagnostic: format!("Telegram 429: {}", err.description),
            cooldown_credential_group: true,
        },
        Some(code @ 500..=599) => DeliveryOutcome::Retry {
            retry_after_secs: err.retry_after_secs,
            status_code: Some(code),
            checkpoint,
            diagnostic: format!("Telegram {code}: {}", err.description),
            cooldown_credential_group: false,
        },
        Some(code @ (401 | 403)) => DeliveryOutcome::PermanentFailure {
            status_code: Some(code),
            checkpoint,
            diagnostic: format!("Telegram {code}: {}", err.description),
        },
        Some(code) => DeliveryOutcome::PermanentFailure {
            status_code: Some(code),
            checkpoint,
            diagnostic: format!("Telegram {code}: {}", err.description),
        },
        None => DeliveryOutcome::Retry {
            retry_after_secs: None,
            status_code: None,
            checkpoint,
            diagnostic: err.description,
            cooldown_credential_group: false,
        },
    }
}

fn api_method_url(cfg: &TelegramChannelConfig, method: &str) -> String {
    let base = cfg
        .api_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_TELEGRAM_API_BASE_URL)
        .trim_end_matches('/');
    let token = cfg.bot_token.trim();
    format!("{base}/bot{token}/{method}")
}

fn format_source_author_line(feed: &Feed, entry: &Entry) -> String {
    let feed_title = collapse_single_line(&feed.title);
    let author = entry
        .author
        .as_deref()
        .map(collapse_single_line)
        .filter(|a| !a.is_empty());

    match (!feed_title.is_empty(), author) {
        (true, Some(a)) if !feed_title.eq_ignore_ascii_case(&a) => format!("{feed_title} · {a}"),
        (true, _) => feed_title,
        (false, Some(a)) => a,
        (false, None) => String::new(),
    }
}

fn format_telegram_meta_line(feed: &Feed, entry: &Entry, tz: Tz) -> String {
    let mut parts = Vec::with_capacity(2);
    let source_author = format_source_author_line(feed, entry);
    if !source_author.is_empty() {
        parts.push(source_author);
    }
    if let Some(local_ts) = entry
        .published_at
        .and_then(|ts| format_local_timestamp_compact(ts, tz))
    {
        parts.push(local_ts);
    }
    parts.join(" · ")
}

/// Unambiguous code/document file extensions colliding with ICANN ccTLDs/gTLDs (such as `.md`,
/// `.go`, `.rs`, `.sh`, `.py`, `.ts`, `.js`, `.zip`, `.mov`) that Telegram's `sendMessage`
/// auto-linker mistakenly turns into clickable domain hyperlinks.
const FILENAME_TLD_EXTENSIONS: &[&str] = &[
    "md", "markdown", "go", "rs", "sh", "bash", "zsh", "py", "pl", "rb", "php", "cpp", "hpp", "ts",
    "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "vue", "css", "html", "xml", "yml", "yaml",
    "json", "jsonc", "toml", "sql", "lock", "mod", "sum", "txt", "log", "cfg", "ini", "env", "zip",
    "mov", "tar", "gz", "png", "jpg", "jpeg", "svg", "pdf", "tf", "java", "kt", "swift", "dart",
];

/// Extensions that are also very common website ccTLDs (e.g. `notion.so`, `italia.it`) and are
/// therefore only treated as filenames when the stem carries clear file/path markers (`/`, `\`,
/// `_`, uppercase letters, or a `lib` prefix like `libssl.so`).
const AMBIGUOUS_FILENAME_TLD_EXTENSIONS: &[&str] =
    &["so", "cc", "ml", "re", "pm", "am", "is", "it", "in", "im"];

fn is_hard_url_stop(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '<' | '>' | '"' | '\'' | '”' | '’' | '）' | '」' | '』' | '。' | '，' | '；' | '、'
        )
}

/// Scan the end byte offset (relative to `s`) of an embedded `http://` / `https://` URL.
///
/// Preserves balanced parentheses/brackets/braces (e.g. Wikipedia
/// `https://en.wikipedia.org/wiki/Rust_(programming_language)`) and internal commas
/// (e.g. `https://example.com/a,b/c`), while stopping at the first unmatched closing delimiter
/// (such as Markdown `[Wiki](https://..._(lang))`) and stripping trailing sentence punctuation.
fn scan_embedded_url_end(s: &str) -> usize {
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut raw_end = 0usize;

    for (offset, c) in s.char_indices() {
        if is_hard_url_stop(c) {
            break;
        }
        match c {
            '(' => paren_depth += 1,
            ')' => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
            }
            '[' => bracket_depth += 1,
            ']' => {
                if bracket_depth == 0 {
                    break;
                }
                bracket_depth -= 1;
            }
            '{' => brace_depth += 1,
            '}' => {
                if brace_depth == 0 {
                    break;
                }
                brace_depth -= 1;
            }
            _ => {}
        }
        raw_end = offset + c.len_utf8();
    }

    let mut end = raw_end;
    while end > 0 {
        let Some(last) = s[..end].chars().next_back() else {
            break;
        };
        if matches!(last, ',' | ';' | '.' | ':' | '!' | '?') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn find_next_http_scheme(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].len() >= 7 && bytes[i..i + 7].eq_ignore_ascii_case(b"http://") {
            return Some(i);
        }
        if bytes[i..].len() >= 8 && bytes[i..i + 8].eq_ignore_ascii_case(b"https://") {
            return Some(i);
        }
        let ch = s[i..].chars().next().expect("valid char boundary");
        i += ch.len_utf8();
    }
    None
}

fn is_subtoken_separator(ch: char) -> bool {
    matches!(
        ch,
        '、' | '，'
            | '。'
            | '；'
            | '：'
            | '（'
            | '）'
            | '「'
            | '」'
            | '『'
            | '』'
            | '《'
            | '》'
            | ','
            | ';'
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '<'
            | '>'
            | '"'
            | '“'
            | '”'
    )
}

fn suppress_non_url_segment(seg: &str, out: &mut String) {
    if seg.is_empty() {
        return;
    }

    // Split on CJK/list punctuation (`、`, `，`, `。`, parentheses, brackets, etc.) so lists like
    // `README.fr.md、sku.go、libssl.so` are evaluated individually per filename/word atom.
    let mut start = 0;
    for (idx, ch) in seg.char_indices() {
        if is_subtoken_separator(ch) {
            if idx > start {
                suppress_non_url_atom(&seg[start..idx], out);
            }
            out.push(ch);
            start = idx + ch.len_utf8();
        }
    }
    if start < seg.len() {
        suppress_non_url_atom(&seg[start..], out);
    }
}

fn suppress_non_url_atom(seg: &str, out: &mut String) {
    const ZWNJ: char = '\u{200C}';
    if seg.is_empty() {
        return;
    }

    let trimmed_leading = seg.trim_start_matches(['\'', '‘', '`']);
    let core = trimmed_leading.trim_end_matches(['.', ':', '!', '?', '\'', '’', '`']);

    // Never apply filename-TLD splitting to email-like tokens (e.g. `alice@company.it`).
    let is_filename_like = !core.contains('@')
        && core.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && stem
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                && (FILENAME_TLD_EXTENSIONS
                    .iter()
                    .any(|known| ext.eq_ignore_ascii_case(known))
                    || (AMBIGUOUS_FILENAME_TLD_EXTENSIONS
                        .iter()
                        .any(|ambig| ext.eq_ignore_ascii_case(ambig))
                        && (stem.contains('/')
                            || stem.contains('\\')
                            || stem.contains('_')
                            || stem.starts_with("lib")
                            || stem.chars().any(|c| c.is_ascii_uppercase()))))
        });

    let chars: Vec<char> = seg.chars().collect();
    for (idx, &c) in chars.iter().enumerate() {
        out.push(c);
        let next = chars.get(idx + 1).copied();
        let prev = idx.checked_sub(1).and_then(|p| chars.get(p).copied());
        match c {
            // Suppress `/cmd` false-positive bot commands (e.g. `/firewall`, `/vps`, `/api/v1`).
            '/' if next.is_some_and(|n| n.is_ascii_alphabetic()) => {
                out.push(ZWNJ);
            }
            // Suppress `@mention` false-positive handles (e.g. `@astrojs/starlight`, `@types/node`).
            '@' if prev.is_none_or(|p| !p.is_ascii_alphanumeric() && p != '_')
                && next.is_some_and(|n| n.is_ascii_alphabetic() || n == '_') =>
            {
                out.push(ZWNJ);
            }
            // Suppress filename ccTLD collisions across multi-dot names (`README.fr.md`, `sku.go`).
            '.' if is_filename_like && next.is_some_and(|n| n.is_ascii_alphabetic()) => {
                out.push(ZWNJ);
            }
            _ => {}
        }
    }
}

/// Suppress false-positive Telegram `sendMessage` auto-detected entities in plain-text summaries
/// (`/command`, `@mention`, and code/doc filenames like `README.md`, `README.fr.md`, `sku.go`)
/// by inserting an invisible ZERO WIDTH NON-JOINER (`\u{200C}`) while leaving real `http://` and
/// `https://` URLs (including inline CJK-prefixed or Markdown-wrapped URLs), email addresses, and
/// bare website domains like `notion.so` completely untouched.
pub fn suppress_telegram_auto_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut i = 0;
    let bytes = text.as_bytes();

    while i < bytes.len() {
        let ch = text[i..].chars().next().expect("valid char boundary");
        if ch.is_whitespace() {
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        // Capture one contiguous non-whitespace token.
        let start = i;
        while i < bytes.len() {
            let c = text[i..].chars().next().expect("valid char boundary");
            if c.is_whitespace() {
                break;
            }
            i += c.len_utf8();
        }
        let token = &text[start..i];

        // Scan token for embedded `http://` or `https://` substrings so URLs glued to CJK text
        // (`详见https://...`, `链接：https://...`) or Markdown (`[原文](https://...)`) are copied
        // verbatim while surrounding non-URL segments still get entity suppression.
        let mut cursor = 0;
        while cursor < token.len() {
            if let Some(rel_url) = find_next_http_scheme(&token[cursor..]) {
                let url_start = cursor + rel_url;
                suppress_non_url_segment(&token[cursor..url_start], &mut out);

                let url_end = url_start + scan_embedded_url_end(&token[url_start..]);
                out.push_str(&token[url_start..url_end]);
                cursor = url_end;
            } else {
                suppress_non_url_segment(&token[cursor..], &mut out);
                break;
            }
        }
    }

    out
}

fn extract_compact_digest(
    entry: &Entry,
    overrides: &crate::plugins::RenderOverrides,
    raw_title: &str,
) -> String {
    let raw = if let Some(html) = overrides
        .effective_content_html(entry)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        html_to_digest_text(html)
    } else if let Some(summary) = entry
        .summary_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        normalize_digest_paragraphs(summary)
    } else {
        entry
            .first_sentence
            .as_deref()
            .map(collapse_single_line)
            .unwrap_or_default()
    };

    strip_duplicate_title_from_digest(&raw, raw_title)
}

fn normalize_digest_paragraphs(s: &str) -> String {
    let mut paragraphs = Vec::new();
    let mut current = Vec::new();
    for line in s.lines() {
        let collapsed = collapse_single_line(line);
        if collapsed.is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join("\n"));
                current.clear();
            }
        } else {
            current.push(collapsed);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join("\n"));
    }
    paragraphs.join("\n\n")
}

fn strip_duplicate_title_from_digest(digest: &str, raw_title: &str) -> String {
    let trimmed = digest.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let norm_title = collapse_single_line(raw_title);
    if norm_title.is_empty() {
        return trimmed.to_owned();
    }

    // 1. Entire digest equals title (typical for Bluesky/Mastodon/Twitter microblog posts).
    if collapse_single_line(trimmed).eq_ignore_ascii_case(&norm_title) {
        return String::new();
    }

    // 2. Check the first paragraph for exact equality or leading title prefix repetition.
    let mut blocks: Vec<&str> = trimmed
        .split("\n\n")
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .collect();
    if blocks.is_empty() {
        return String::new();
    }

    let first_norm = collapse_single_line(blocks[0]);
    if first_norm.eq_ignore_ascii_case(&norm_title) {
        blocks.remove(0);
        return blocks.join("\n\n");
    }

    let first_lower = first_norm.to_lowercase();
    let title_lower = norm_title.to_lowercase();
    if first_lower.starts_with(&title_lower) && norm_title.chars().count() >= 12 {
        // Compute character-aligned prefix byte length safely (case-folding safe for ASCII/CJK).
        let title_chars = norm_title.chars().count();
        if let Some((byte_idx, _)) = first_norm.char_indices().nth(title_chars) {
            let remainder = first_norm[byte_idx..]
                .trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, ':' | '：' | '-' | '—' | '–' | '|' | '·')
                })
                .trim();
            if remainder.is_empty() {
                blocks.remove(0);
                return blocks.join("\n\n");
            }
            let mut owned_blocks: Vec<String> = Vec::with_capacity(blocks.len());
            owned_blocks.push(remainder.to_owned());
            owned_blocks.extend(blocks[1..].iter().map(|s| (*s).to_owned()));
            return owned_blocks.join("\n\n");
        }
    }

    blocks.join("\n\n")
}

/// Apply Telegram auto-entity suppression line-by-line while preserving `\n` and `\n\n` breaks.
fn suppress_digest_auto_entities(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                suppress_telegram_auto_entities(line)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn collapse_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_owned()
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_html_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn truncate_utf16(s: &str, max_units: usize, ellipsis: &str) -> String {
    if utf16_len(s) <= max_units {
        return s.to_owned();
    }
    if max_units == 0 {
        return String::new();
    }
    let ell_units = utf16_len(ellipsis);
    if max_units <= ell_units {
        let mut out = String::new();
        let mut used = 0;
        for grapheme in s.graphemes(true) {
            let w = utf16_len(grapheme);
            if used + w > max_units {
                break;
            }
            out.push_str(grapheme);
            used += w;
        }
        return out;
    }

    let target = max_units - ell_units;
    let mut out = String::new();
    let mut used = 0;
    for grapheme in s.graphemes(true) {
        let w = utf16_len(grapheme);
        if used + w > target {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    let trimmed = out.trim_end();
    format!("{trimmed}{ellipsis}")
}

/// Truncate `s` to at most `max_units` UTF-16 code units along Unicode grapheme-cluster
/// boundaries (never splitting ZWJ emoji sequences), preferring to step back cleanly to a
/// nearby sentence/word boundary instead of chopping an ASCII word mid-token (e.g. `ad…`).
fn truncate_utf16_word_boundary(s: &str, max_units: usize, ellipsis: &str) -> String {
    if utf16_len(s) <= max_units {
        return s.to_owned();
    }
    let ell_units = utf16_len(ellipsis);
    if max_units <= ell_units {
        return truncate_utf16(s, max_units, ellipsis);
    }

    let target = max_units - ell_units;
    let mut byte_end = 0;
    let mut used = 0;
    for (idx, grapheme) in s.grapheme_indices(true) {
        let w = utf16_len(grapheme);
        if used + w > target {
            break;
        }
        byte_end = idx + grapheme.len();
        used += w;
    }

    let mut cut = &s[..byte_end];
    let next_char = s[byte_end..].chars().next();
    let mid_ascii_word = next_char.is_some_and(|c| c.is_ascii_alphanumeric())
        && cut
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric());

    if mid_ascii_word {
        // Prefer stepping back to the last whitespace or clean punctuation boundary while keeping
        // at least 60% of the allocated length.
        let min_bytes = (byte_end * 3) / 5;
        if let Some((b_idx, b_ch)) = cut.char_indices().rev().find(|&(idx, ch)| {
            idx >= min_bytes
                && (ch.is_whitespace()
                    || matches!(
                        ch,
                        '.' | '!' | '?' | ';' | ',' | ')' | ']' | '。' | '，' | '；'
                    ))
        }) {
            cut = if b_ch.is_whitespace() {
                &cut[..b_idx]
            } else {
                &cut[..b_idx + b_ch.len_utf8()]
            };
        }
    }

    let cleaned = cut.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-' | '—' | '(' | '[' | '/')
    });
    let final_slice = if cleaned.is_empty() {
        cut.trim_end()
    } else {
        cleaned
    };
    format!("{final_slice}{ellipsis}")
}

fn derive_filename(url: &Url, content_type: Option<&str>) -> String {
    let ext_from_mime = match content_type {
        Some("image/jpeg" | "image/jpg") => "jpg",
        Some("image/png") => "png",
        Some("image/webp") => "webp",
        Some("image/gif") => "gif",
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
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            .take(64)
            .collect();
        let trimmed = sanitized.trim_matches(['.', '-', '_']);
        if !trimmed.is_empty() {
            if trimmed.contains('.') {
                return trimmed.to_owned();
            }
            return format!("{trimmed}.{ext_from_mime}");
        }
    }

    format!("media.{ext_from_mime}")
}

fn check_ip_allowed(ip: IpAddr, allow_private_for_tests: bool) -> AppResult<()> {
    let canonical = match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(mapped) => IpAddr::V4(mapped),
            None => IpAddr::V6(v6),
        },
    };

    // Cloud metadata endpoint `169.254.169.254` is NEVER permitted via generic test flags.
    if canonical == IpAddr::from([169, 254, 169, 254]) {
        return Err(AppError::SsrfBlocked(
            "cloud metadata IP 169.254.169.254 is blocked".to_owned(),
        ));
    }

    if allow_private_for_tests {
        return Ok(());
    }

    let blocked = match canonical {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                // CGNAT 100.64.0.0/10
                || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
                // Benchmarking 198.18.0.0/15
                || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
                // Reserved 240.0.0.0/4
                || octets[0] >= 240
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique Local Address fc00::/7
                || (segments[0] & 0xfe00) == 0xfc00
                // Link-Local fe80::/10
                || (segments[0] & 0xffc0) == 0xfe80
                // Documentation 2001:db8::/32
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        }
    };

    if blocked {
        return Err(AppError::SsrfBlocked(format!(
            "resolved non-public IP address {ip}"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod v034_media_tests {
    use super::*;

    #[test]
    fn classifies_transient_vs_permanent_media_fetch_errors() {
        let (k, ra) = classify_media_fetch_error(&AppError::Upstream(
            "media origin 'https://i.pixiv.re/p0.png' returned HTTP 503 Service Unavailable (retry_after=12s)".to_owned(),
        ));
        assert_eq!(k, MediaFetchFailureKind::Transient);
        assert_eq!(ra, Some(12));

        let (k, ra) = classify_media_fetch_error(&AppError::Upstream(
            "media stream idle read timeout after 30s fetching 'https://i.pixiv.re/p3.png'"
                .to_owned(),
        ));
        assert_eq!(k, MediaFetchFailureKind::Transient);
        assert_eq!(ra, None);

        let (k, _) = classify_media_fetch_error(&AppError::Upstream(
            "media origin 'https://cdn.example/missing.png' returned HTTP 404 Not Found".to_owned(),
        ));
        assert_eq!(k, MediaFetchFailureKind::Permanent);

        let (k, _) = classify_media_fetch_error(&AppError::Upstream(
            "streamed response body from 'https://cdn.example/huge.png' exceeded maximum allowed size (52428800 bytes)".to_owned(),
        ));
        assert_eq!(k, MediaFetchFailureKind::Permanent);

        let (k, _) =
            classify_media_fetch_error(&AppError::SsrfBlocked("private ip blocked".to_owned()));
        assert_eq!(k, MediaFetchFailureKind::Permanent);
    }

    #[test]
    fn partitions_large_uploaded_photo_albums_within_45_mib_multipart_cap() {
        // 8 photos of 8 MiB each (64 MiB total): must split cleanly into 2 groups of <=45 MiB
        // (5 items = 40 MiB, then 3 items = 24 MiB) so no HTTP POST exceeds api.telegram.org's 50 MiB limit.
        let eight_mib = Bytes::from(vec![0xAAu8; 8 * 1024 * 1024]);
        let items: Vec<PreparedUploadItem> = (0..8)
            .map(|idx| PreparedUploadItem {
                kind: MediaAttachmentKind::Image,
                payload: MediaPayload::Memory(eight_mib.clone()),
                mime_type: "image/jpeg".to_owned(),
                filename: format!("img_{idx}.jpg"),
                video_meta: VideoMetadata::default(),
                cover: None,
            })
            .collect();

        let groups = partition_compatible_uploaded(&items, MAX_MULTIPART_BATCH_BYTES as u64);
        assert_eq!(
            groups.len(),
            2,
            "64 MiB across 8 photos must split into 2 groups on standard 50 MiB API"
        );
        assert_eq!(groups[0].len(), 5);
        assert_eq!(groups[1].len(), 3);
        for g in &groups {
            let total: u64 = g.iter().map(|i| i.payload.len()).sum();
            assert!(total <= MAX_MULTIPART_BATCH_BYTES as u64);
        }

        // Under `--local` (1950 MiB multipart cap), all 8 photos fit into a single album call.
        let local_groups = partition_compatible_uploaded(&items, MAX_LOCAL_MULTIPART_BATCH_BYTES);
        assert_eq!(
            local_groups.len(),
            1,
            "64 MiB across 8 photos must remain 1 album on --local 2000 MiB Bot API"
        );
        assert_eq!(local_groups[0].len(), 8);
    }

    #[tokio::test]
    #[ignore = "requires live network access to i.pixiv.re"]
    async fn live_pixiv_five_images_concurrent_fetch_smoke() {
        let fetcher = Arc::new(DefaultMediaStreamFetcher::new().with_allow_private_for_tests(true));
        let sender = TelegramSender::with_media_fetcher(fetcher);
        let urls: Vec<String> = (0..5)
            .map(|i| {
                format!(
                    "https://i.pixiv.re/img-original/img/2024/08/17/00/01/38/121555597_p{i}.png"
                )
            })
            .collect();
        let items: Vec<MediaAttachment> = urls
            .iter()
            .map(|u| MediaAttachment {
                url: u.clone(),
                mime_type: Some("image/png".to_owned()),
                kind: MediaAttachmentKind::Image,
                length_bytes: None,
                caption: None,
                poster_url: None,
            })
            .collect();
        let posters = Arc::new(HashMap::new());
        let started = Instant::now();
        let outcomes: Vec<ItemFetchOutcome> = stream::iter(items)
            .map(|item| {
                let p = Arc::clone(&posters);
                let s = sender.clone();
                async move {
                    s.fetch_and_prepare_media_item(
                        &item,
                        &p,
                        false,
                        1,
                        TelegramTransferLimits::standard(),
                        None,
                    )
                    .await
                }
            })
            .buffered(BATCH_MEDIA_FETCH_CONCURRENCY)
            .collect()
            .await;
        let elapsed = started.elapsed();

        let mut ready_count = 0usize;
        let mut total_bytes = 0u64;
        for (idx, out) in outcomes.into_iter().enumerate() {
            match out {
                ItemFetchOutcome::Ready(prepared) => {
                    assert_eq!(prepared.kind, MediaAttachmentKind::Image);
                    assert_eq!(prepared.mime_type, "image/png");
                    assert!(prepared.payload.len() > 1_000_000);
                    total_bytes += prepared.payload.len();
                    ready_count += 1;
                }
                ItemFetchOutcome::Failed { url, reason, .. } => {
                    panic!("Pixiv image p{idx} ({url}) failed: {reason}");
                }
                ItemFetchOutcome::ReadyWithDegradedLink { reason, .. } => {
                    panic!("Pixiv image p{idx} degraded unexpectedly: {reason}");
                }
            }
        }
        assert_eq!(ready_count, 5);
        println!(
            "Fetched all 5 Pixiv PNGs concurrently ({total_bytes} bytes total) in {:.2}s",
            elapsed.as_secs_f64()
        );
    }
}

#[cfg(test)]
mod proxied_client_cache_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    struct KeepAliveTestProxy {
        proxy_url: String,
        connections: Arc<AtomicUsize>,
        requests: Arc<AtomicUsize>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for KeepAliveTestProxy {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn spawn_keepalive_test_proxy(
        content_type: &'static str,
        body: &'static [u8],
    ) -> KeepAliveTestProxy {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local test proxy");
        let addr = listener.local_addr().expect("local proxy addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let connections_bg = Arc::clone(&connections);
        let requests_bg = Arc::clone(&requests);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                connections_bg.fetch_add(1, Ordering::SeqCst);
                let req_counter = Arc::clone(&requests_bg);
                tokio::spawn(async move {
                    let _ = stream.set_nodelay(true);
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 2048];
                    let mut response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(body);
                    loop {
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                            match stream.read(&mut tmp).await {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        };
                        let Some(header_end) = header_end else {
                            break;
                        };

                        let headers_str = String::from_utf8_lossy(&buf[..header_end]);
                        let content_length = headers_str
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                if name.eq_ignore_ascii_case("content-length") {
                                    value.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);

                        let total_len = header_end + content_length;
                        while buf.len() < total_len {
                            match stream.read(&mut tmp).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        }
                        buf.drain(..total_len);

                        req_counter.fetch_add(1, Ordering::SeqCst);
                        if stream.write_all(&response).await.is_err()
                            || stream.flush().await.is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        KeepAliveTestProxy {
            proxy_url: format!("http://{addr}"),
            connections,
            requests,
            handle,
        }
    }

    fn test_telegram_cfg(api_base_url: &str) -> TelegramChannelConfig {
        TelegramChannelConfig {
            bot_token: "123456:test-token".to_owned(),
            api_base_url: Some(api_base_url.to_owned()),
        }
    }

    #[tokio::test]
    async fn telegram_sender_reuses_cached_proxied_client_and_keepalive_connection() {
        let proxy = spawn_keepalive_test_proxy(
            "application/json",
            br#"{"ok":true,"result":{"id":42,"title":"Cached Proxy Chat"}}"#,
        )
        .await;
        let sender = TelegramSender::with_proxy_and_fetcher(
            Some(format!("  {}  ", proxy.proxy_url)),
            Arc::new(DefaultMediaStreamFetcher::new()),
        )
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist 127.0.0.1/32");
        let cloned_sender = sender.clone();
        let cfg = test_telegram_cfg("http://127.0.0.1:18080");

        let started = Instant::now();
        for idx in 0..10 {
            let active = if idx % 2 == 0 {
                &sender
            } else {
                &cloned_sender
            };
            let title = active
                .get_chat_name(&cfg, "-1001234567890", true)
                .await
                .expect("proxied get_chat_name should succeed");
            assert_eq!(title.as_deref(), Some("Cached Proxy Chat"));
        }
        let elapsed = started.elapsed();
        let conn_count = proxy.connections.load(Ordering::SeqCst);
        let req_count = proxy.requests.load(Ordering::SeqCst);
        eprintln!(
            "TelegramSender proxied benchmark: requests={req_count}, tcp_connections={conn_count}, elapsed_ms={:.2}",
            elapsed.as_secs_f64() * 1000.0
        );

        assert_eq!(req_count, 10);
        assert_eq!(
            conn_count, 1,
            "sequential proxied Bot API calls across cloned TelegramSenders must reuse 1 keep-alive TCP connection"
        );
    }

    #[tokio::test]
    async fn default_media_stream_fetcher_reuses_cached_proxied_client_and_keepalive_connection() {
        let proxy = spawn_keepalive_test_proxy("image/png", b"fake-png-payload").await;
        let fetcher =
            DefaultMediaStreamFetcher::with_proxy(Some(format!("  {}  ", proxy.proxy_url)))
                .with_allow_private_for_tests(true);
        let cloned_fetcher = fetcher.clone();

        let started = Instant::now();
        for idx in 0..10 {
            let active = if idx % 2 == 0 {
                &fetcher
            } else {
                &cloned_fetcher
            };
            let fetched = active
                .fetch_media("http://127.0.0.1:18080/sample.png", 1024, true)
                .await
                .expect("proxied fetch_media should succeed");
            assert_eq!(fetched.bytes.as_ref(), b"fake-png-payload");
        }
        let elapsed = started.elapsed();
        let conn_count = proxy.connections.load(Ordering::SeqCst);
        let req_count = proxy.requests.load(Ordering::SeqCst);
        eprintln!(
            "DefaultMediaStreamFetcher proxied benchmark: requests={req_count}, tcp_connections={conn_count}, elapsed_ms={:.2}",
            elapsed.as_secs_f64() * 1000.0
        );

        assert_eq!(req_count, 10);
        assert_eq!(
            conn_count, 1,
            "sequential proxied media fetches across cloned DefaultMediaStreamFetchers must reuse 1 keep-alive TCP connection"
        );
    }

    #[tokio::test]
    async fn proxied_client_validation_config_and_ssrf_errors_preserved() {
        let cfg = test_telegram_cfg("http://127.0.0.1:18080");
        let method_url = api_method_url(&cfg, "getMe");

        // 1. Missing or blank proxy URL -> AppError::Validation
        for missing in [None, Some("   ".to_owned())] {
            let sender = TelegramSender::with_proxy_and_fetcher(
                missing.clone(),
                Arc::new(DefaultMediaStreamFetcher::new()),
            )
            .with_ssrf_allowlist(&["127.0.0.1/32"])
            .expect("allowlist");
            let err = sender
                .validated_bot_client(&cfg, &method_url, true)
                .await
                .expect_err("missing proxy must fail");
            assert!(
                matches!(err, AppError::Validation(_)),
                "expected Validation error, got {err:?}"
            );

            let fetcher = DefaultMediaStreamFetcher::with_proxy(missing);
            let err = fetcher
                .client_for(true)
                .expect_err("missing proxy on fetcher must fail");
            assert!(
                matches!(err, AppError::Validation(_)),
                "expected Validation error, got {err:?}"
            );
        }

        // 2. Invalid proxy URL or unsupported scheme -> AppError::Config on every attempt
        for bad_proxy in ["://not-a-valid-url", "ftp://127.0.0.1:8080"] {
            let sender = TelegramSender::with_proxy_and_fetcher(
                Some(bad_proxy.to_owned()),
                Arc::new(DefaultMediaStreamFetcher::new()),
            )
            .with_ssrf_allowlist(&["127.0.0.1/32"])
            .expect("allowlist");
            for _ in 0..2 {
                let err = sender
                    .validated_bot_client(&cfg, &method_url, true)
                    .await
                    .expect_err("invalid proxy must fail");
                assert!(
                    matches!(err, AppError::Config(_)),
                    "expected Config error for '{bad_proxy}', got {err:?}"
                );
            }
        }

        let bad_fetcher =
            DefaultMediaStreamFetcher::with_proxy(Some("://not-a-valid-url".to_owned()));
        for _ in 0..2 {
            let err = bad_fetcher
                .client_for(true)
                .expect_err("invalid proxy on fetcher must fail");
            assert!(
                matches!(err, AppError::Config(_)),
                "expected Config error, got {err:?}"
            );
        }

        // 3. SSRF checks still block disallowed Bot API targets even after proxied client is cached
        let sender = TelegramSender::with_proxy_and_fetcher(
            Some("http://127.0.0.1:18081".to_owned()),
            Arc::new(DefaultMediaStreamFetcher::new()),
        )
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");
        sender
            .validated_bot_client(&cfg, &method_url, true)
            .await
            .expect("allowed target should warm proxied client cache");

        let metadata_cfg = test_telegram_cfg("http://169.254.169.254");
        let metadata_url = api_method_url(&metadata_cfg, "getMe");
        let err = sender
            .validated_bot_client(&metadata_cfg, &metadata_url, true)
            .await
            .expect_err("cloud metadata IP must remain blocked even with cached proxied client");
        assert!(
            matches!(err, AppError::SsrfBlocked(_)),
            "expected SsrfBlocked error, got {err:?}"
        );
    }
}
