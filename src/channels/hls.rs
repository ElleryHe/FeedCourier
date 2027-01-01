//! Pure-Rust, SSRF-safe HLS (`.m3u8`) VOD stream fetcher and lossless Faststart ISO-BMFF (`.mp4`)
//! remuxer for Telegram video uploads.
//!
//! Features:
//! - Zero external binary dependencies (no `ffmpeg`) and zero `unsafe` code.
//! - Every playlist and media segment fetch runs through [`MediaStreamFetcher`] (preserving
//!   `ProtectedHttpClient`'s connect-time DNS-rebinding SSRF guard and per-channel proxy).
//! - Smart variant selection within Telegram's 50 MiB Bot API upload limit (prefers highest
//!   H.264/AAC resolution `<= 1080p` that fits the byte budget, automatically stepping down to
//!   lower bitrates like `360p` for longer clips).
//! - Rejects live streams (missing `#EXT-X-ENDLIST`) and encrypted DRM streams (`#EXT-X-KEY` !=
//!   `NONE`) cleanly so callers can fall back gracefully to poster/link without failing delivery.
//! - Supports both **MPEG-TS (`.ts`)** (H.264 Annex-B + ADTS AAC, e.g. Bluesky) and **CMAF / fMP4**
//!   (`#EXT-X-MAP` + `.m4s`) VOD playlists, emitting a single interleaved Faststart `.mp4`
//!   (`ftyp` + `moov` + `mdat`) compatible with Telegram `supports_streaming = true`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use bytes::Bytes;
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::sync::Semaphore;
use url::Url;

use crate::channels::telegram::{MediaStreamFetcher, VideoMetadata};
use crate::error::{AppError, AppResult};

/// Maximum size for any single `.m3u8` master or media playlist file (2 MiB).
const MAX_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;

/// Maximum number of segments allowed in a single VOD playlist.
const MAX_HLS_SEGMENTS: usize = 300;

/// Maximum total VOD duration allowed (1 hour).
const MAX_HLS_DURATION_SECS: f64 = 3600.0;

/// Global cap on total parsed media samples across all tracks (video + audio) in a single stream.
/// Covers 1 hour of 60fps video (~216k frames) plus 48kHz AAC audio (~169k frames) with headroom,
/// while bounding heap usage against adversarial 0-byte CMAF `trun` or ADTS floods.
const MAX_HLS_TOTAL_SAMPLES: usize = 400_000;

/// Maximum number of master playlist variants attempted before failing over to poster/link.
const MAX_MASTER_VARIANT_ATTEMPTS: usize = 6;

/// Maximum accepted display dimension (width or height in pixels) from SPS or playlist metadata.
const MAX_VIDEO_DIMENSION: u32 = 16_384;

/// Headroom reserved for ISO-BMFF `ftyp` + `moov` headers so the final `.mp4` never exceeds `max_bytes`.
const MP4_CONTAINER_RESERVE_BYTES: usize = 256 * 1024;

/// Maximum concurrent HLS media segment downloads per playlist (keeps memory & origin load bounded).
const HLS_SEGMENT_CONCURRENCY: usize = 4;

/// Process-wide single-permit gate serializing CPU-heavy HLS remuxing on Tokio's blocking pool
/// so concurrent deliveries never starve async workers or overlap multi-hundred-MiB remux spikes.
static HLS_REMUX_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// Output of a successful HLS fetch + lossless MP4 remux.
#[derive(Debug, Clone)]
pub struct RemuxedHlsVideo {
    pub mp4_bytes: Bytes,
    pub video_meta: VideoMetadata,
    pub variant_resolution: Option<(u32, u32)>,
}

/// Returns `true` if raw bytes start with an `#EXTM3U` HLS playlist header.
pub fn looks_like_m3u8_bytes(bytes: &[u8]) -> bool {
    let trimmed = strip_utf8_bom_and_ws(bytes);
    trimmed.starts_with(b"#EXTM3U")
}

fn strip_utf8_bom_and_ws(mut bytes: &[u8]) -> &[u8] {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        bytes = &bytes[3..];
    }
    while let Some(&b) = bytes.first() {
        if b.is_ascii_whitespace() {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    bytes
}

// ============================================================================
// Public Entry Point: Fetch HLS Playlist(s) + Segments -> Faststart MP4
// ============================================================================

/// Fetch an HLS VOD playlist (master or media), select the best H.264/AAC variant fitting within
/// `max_bytes`, download all segments via `fetcher`, and remux losslessly into Faststart `.mp4`.
pub async fn fetch_and_remux_hls_to_mp4(
    fetcher: &dyn MediaStreamFetcher,
    playlist_url: &str,
    max_bytes: usize,
    use_proxy: bool,
) -> AppResult<RemuxedHlsVideo> {
    if max_bytes <= MP4_CONTAINER_RESERVE_BYTES {
        return Err(AppError::Validation(
            "HLS max_bytes cap is too small for MP4 container".to_owned(),
        ));
    }
    let root_url = Url::parse(playlist_url.trim())
        .map_err(|err| AppError::Validation(format!("invalid HLS playlist URL: {err}")))?;
    if !matches!(root_url.scheme(), "http" | "https") {
        return Err(AppError::Validation(
            "HLS playlist URL must use http or https".to_owned(),
        ));
    }

    let root_fetched = fetcher
        .fetch_media(
            root_url.as_str(),
            MAX_PLAYLIST_BYTES.min(max_bytes),
            use_proxy,
        )
        .await?;
    let root_text = decode_playlist_text(&root_fetched.bytes)?;

    let parsed = parse_m3u8(&root_text, &root_url)?;
    match parsed {
        ParsedPlaylist::Media(media_pl) => {
            download_and_remux_media_playlist(fetcher, &media_pl, None, None, max_bytes, use_proxy)
                .await
        }
        ParsedPlaylist::Master(master) => {
            let mut candidates = rank_master_variants(&master);
            candidates.truncate(MAX_MASTER_VARIANT_ATTEMPTS);
            if candidates.is_empty() {
                return Err(AppError::Upstream(
                    "HLS master playlist has no compatible H.264 video variants".to_owned(),
                ));
            }

            let mut last_err =
                AppError::Upstream("no HLS variant fit within Telegram size limit".to_owned());
            let target_raw_budget = max_bytes.saturating_sub(MP4_CONTAINER_RESERVE_BYTES);

            for (idx, variant) in candidates.iter().enumerate() {
                let variant_fetched = match fetcher
                    .fetch_media(
                        variant.uri.as_str(),
                        MAX_PLAYLIST_BYTES.min(max_bytes),
                        use_proxy,
                    )
                    .await
                {
                    Ok(f) => f,
                    Err(err) => {
                        last_err = err;
                        continue;
                    }
                };
                let variant_text = match decode_playlist_text(&variant_fetched.bytes) {
                    Ok(t) => t,
                    Err(err) => {
                        last_err = err;
                        continue;
                    }
                };
                let media_pl = match parse_m3u8(&variant_text, &variant.uri) {
                    Ok(ParsedPlaylist::Media(pl)) => pl,
                    Ok(ParsedPlaylist::Master(_)) => {
                        last_err = AppError::Upstream(
                            "nested HLS master playlist is unsupported".to_owned(),
                        );
                        continue;
                    }
                    Err(err) => {
                        last_err = err;
                        continue;
                    }
                };

                // If another lower-bandwidth variant exists and bandwidth * duration clearly
                // exceeds our upload budget, skip straight to the smaller variant without wasting
                // bandwidth downloading segments that will overflow.
                let has_smaller_fallback = idx + 1 < candidates.len();
                let effective_bw = variant.average_bandwidth.unwrap_or(variant.bandwidth);
                if has_smaller_fallback && effective_bw > 0 && media_pl.total_duration_secs > 0.0 {
                    let est_bytes = (effective_bw as f64 / 8.0) * media_pl.total_duration_secs;
                    if est_bytes > (target_raw_budget as f64) * 0.96 {
                        last_err = AppError::Validation(format!(
                            "HLS variant {} estimated at {:.1} MiB exceeds budget",
                            variant.uri,
                            est_bytes / (1024.0 * 1024.0)
                        ));
                        continue;
                    }
                }

                // Resolve optional separate audio rendition referenced by `AUDIO="group-id"`.
                let audio_pl = if let Some(ref audio_group) = variant.audio_group
                    && let Some(audio_uri) = master.audio_renditions.get(audio_group)
                {
                    match fetcher
                        .fetch_media(
                            audio_uri.as_str(),
                            MAX_PLAYLIST_BYTES.min(max_bytes),
                            use_proxy,
                        )
                        .await
                        .and_then(|f| decode_playlist_text(&f.bytes))
                        .and_then(|t| parse_m3u8(&t, audio_uri))
                    {
                        Ok(ParsedPlaylist::Media(apl)) => Some(apl),
                        _ => None,
                    }
                } else {
                    None
                };

                match download_and_remux_media_playlist(
                    fetcher,
                    &media_pl,
                    audio_pl.as_ref(),
                    variant.resolution,
                    max_bytes,
                    use_proxy,
                )
                .await
                {
                    Ok(remuxed) => return Ok(remuxed),
                    Err(err) => {
                        last_err = err;
                        continue;
                    }
                }
            }

            Err(last_err)
        }
    }
}

fn decode_playlist_text(bytes: &[u8]) -> AppResult<String> {
    let trimmed = strip_utf8_bom_and_ws(bytes);
    if !trimmed.starts_with(b"#EXTM3U") {
        return Err(AppError::Validation(
            "downloaded resource is not a valid #EXTM3U playlist".to_owned(),
        ));
    }
    let text = std::str::from_utf8(trimmed)
        .map_err(|err| AppError::Validation(format!("HLS playlist is not valid UTF-8: {err}")))?;
    Ok(text.to_owned())
}

// ============================================================================
// M3U8 Master & Media Playlist Parser
// ============================================================================

#[derive(Debug, Clone)]
enum ParsedPlaylist {
    Master(MasterPlaylist),
    Media(MediaPlaylist),
}

#[derive(Debug, Clone)]
struct MasterPlaylist {
    variants: Vec<StreamVariant>,
    /// Map of `GROUP-ID` -> audio media playlist URL for demuxed `#EXT-X-MEDIA:TYPE=AUDIO`.
    audio_renditions: HashMap<String, Url>,
}

#[derive(Debug, Clone)]
struct StreamVariant {
    uri: Url,
    bandwidth: u64,
    average_bandwidth: Option<u64>,
    resolution: Option<(u32, u32)>,
    codecs: Option<String>,
    audio_group: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct ByteRange {
    length: usize,
    offset: usize,
}

#[derive(Debug, Clone)]
struct MediaSegment {
    uri: Url,
    #[allow(dead_code)]
    duration_secs: f64,
    byte_range: Option<ByteRange>,
}

#[derive(Debug, Clone)]
struct MediaMap {
    uri: Url,
    byte_range: Option<ByteRange>,
}

#[derive(Debug, Clone)]
struct MediaPlaylist {
    init_map: Option<MediaMap>,
    segments: Vec<MediaSegment>,
    total_duration_secs: f64,
}

fn parse_m3u8(text: &str, base_url: &Url) -> AppResult<ParsedPlaylist> {
    let mut is_master = false;
    let mut variants = Vec::new();
    let mut audio_renditions: HashMap<String, Url> = HashMap::new();
    let mut pending_stream_inf: Option<HashMap<String, String>> = None;

    let mut has_endlist = false;
    let mut init_map: Option<MediaMap> = None;
    let mut segments = Vec::new();
    let mut total_duration_secs = 0.0_f64;
    let mut pending_duration: Option<f64> = None;
    let mut pending_byterange: Option<ByteRange> = None;
    let mut last_byterange_end: usize = 0;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            is_master = true;
            let attrs = parse_m3u8_attrs(rest);
            pending_stream_inf = Some(attrs);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let attrs = parse_m3u8_attrs(rest);
            let is_audio = attrs
                .get("TYPE")
                .is_some_and(|t| t.eq_ignore_ascii_case("AUDIO"));
            if is_audio
                && let (Some(group_id), Some(uri_raw)) = (attrs.get("GROUP-ID"), attrs.get("URI"))
                && let Ok(resolved) = base_url.join(uri_raw)
                && matches!(resolved.scheme(), "http" | "https")
            {
                let is_default = attrs
                    .get("DEFAULT")
                    .is_some_and(|v| v.eq_ignore_ascii_case("YES"));
                if is_default || !audio_renditions.contains_key(group_id) {
                    audio_renditions.insert(group_id.clone(), resolved);
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_m3u8_attrs(rest);
            let method = attrs
                .get("METHOD")
                .map(|m| m.trim().to_ascii_uppercase())
                .unwrap_or_default();
            if !method.is_empty() && method != "NONE" {
                return Err(AppError::Validation(format!(
                    "encrypted HLS stream (METHOD={method}) is unsupported"
                )));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_m3u8_attrs(rest);
            if let Some(uri_raw) = attrs.get("URI") {
                let resolved = base_url.join(uri_raw).map_err(|err| {
                    AppError::Validation(format!("invalid #EXT-X-MAP URI '{uri_raw}': {err}"))
                })?;
                if !matches!(resolved.scheme(), "http" | "https") {
                    return Err(AppError::Validation(
                        "HLS #EXT-X-MAP URI must use http or https".to_owned(),
                    ));
                }
                let byte_range = attrs
                    .get("BYTERANGE")
                    .and_then(|raw| parse_byterange(raw, 0));
                init_map = Some(MediaMap {
                    uri: resolved,
                    byte_range,
                });
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let raw = rest.trim();
            if let Some(br) = parse_byterange(raw, last_byterange_end) {
                last_byterange_end = br.offset.saturating_add(br.length);
                pending_byterange = Some(br);
            }
            continue;
        }
        if let Some(body) = line.strip_prefix("#EXTINF:") {
            let dur_str = body.split(',').next().unwrap_or("").trim();
            let dur = dur_str.parse::<f64>().unwrap_or(0.0).max(0.0);
            pending_duration = Some(dur);
            continue;
        }
        if line == "#EXT-X-ENDLIST" {
            has_endlist = true;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        // Non-comment URI line
        if let Some(attrs) = pending_stream_inf.take() {
            if let Ok(resolved) = base_url.join(line)
                && matches!(resolved.scheme(), "http" | "https")
            {
                let bandwidth = attrs
                    .get("BANDWIDTH")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                let average_bandwidth = attrs
                    .get("AVERAGE-BANDWIDTH")
                    .and_then(|v| v.parse::<u64>().ok());
                let resolution = attrs.get("RESOLUTION").and_then(|v| parse_resolution(v));
                let codecs = attrs.get("CODECS").cloned();
                let audio_group = attrs.get("AUDIO").cloned();
                variants.push(StreamVariant {
                    uri: resolved,
                    bandwidth,
                    average_bandwidth,
                    resolution,
                    codecs,
                    audio_group,
                });
            }
        } else if let Some(dur) = pending_duration.take() {
            let resolved = base_url.join(line).map_err(|err| {
                AppError::Validation(format!("invalid HLS segment URI '{line}': {err}"))
            })?;
            if !matches!(resolved.scheme(), "http" | "https") {
                return Err(AppError::Validation(
                    "HLS segment URI must use http or https".to_owned(),
                ));
            }
            segments.push(MediaSegment {
                uri: resolved,
                duration_secs: dur,
                byte_range: pending_byterange.take(),
            });
            total_duration_secs += dur;
            if segments.len() > MAX_HLS_SEGMENTS {
                return Err(AppError::Validation(format!(
                    "HLS playlist exceeds max segment cap ({MAX_HLS_SEGMENTS})"
                )));
            }
            if total_duration_secs > MAX_HLS_DURATION_SECS {
                return Err(AppError::Validation(format!(
                    "HLS VOD duration ({total_duration_secs:.0}s) exceeds cap"
                )));
            }
        }
    }

    if is_master {
        return Ok(ParsedPlaylist::Master(MasterPlaylist {
            variants,
            audio_renditions,
        }));
    }

    if !has_endlist {
        return Err(AppError::Validation(
            "HLS playlist is a live/event stream without #EXT-X-ENDLIST".to_owned(),
        ));
    }
    if segments.is_empty() {
        return Err(AppError::Validation(
            "HLS media playlist contains zero segments".to_owned(),
        ));
    }

    Ok(ParsedPlaylist::Media(MediaPlaylist {
        init_map,
        segments,
        total_duration_secs,
    }))
}

fn parse_m3u8_attrs(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = raw[key_start..i].trim().to_ascii_uppercase();
        i += 1; // skip '='
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let v = raw[val_start..i].to_owned();
            if i < bytes.len() {
                i += 1; // skip closing '"'
            }
            v
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            raw[val_start..i].trim().to_owned()
        };
        if !key.is_empty() {
            map.insert(key, val);
        }
    }
    map
}

fn parse_resolution(raw: &str) -> Option<(u32, u32)> {
    let (w, h) = raw.split_once('x').or_else(|| raw.split_once('X'))?;
    let width = w.trim().parse::<u32>().ok()?;
    let height = h.trim().parse::<u32>().ok()?;
    ((1..=MAX_VIDEO_DIMENSION).contains(&width) && (1..=MAX_VIDEO_DIMENSION).contains(&height))
        .then_some((width, height))
}

fn parse_byterange(raw: &str, default_offset: usize) -> Option<ByteRange> {
    if let Some((len_s, off_s)) = raw.split_once('@') {
        let length = len_s.trim().parse::<usize>().ok()?;
        let offset = off_s.trim().parse::<usize>().ok()?;
        Some(ByteRange { length, offset })
    } else {
        let length = raw.trim().parse::<usize>().ok()?;
        Some(ByteRange {
            length,
            offset: default_offset,
        })
    }
}

fn is_compatible_video_variant(variant: &StreamVariant) -> bool {
    let Some(codecs) = variant.codecs.as_deref() else {
        return true;
    };
    let lower = codecs.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split(',').map(str::trim).collect();
    // Reject audio-only variants if no video codec token is present.
    let has_avc = tokens
        .iter()
        .any(|c| c.starts_with("avc1") || c.starts_with("avc3"));
    if has_avc {
        return true;
    }
    let has_other_video = tokens.iter().any(|c| {
        c.starts_with("hvc1")
            || c.starts_with("hev1")
            || c.starts_with("av01")
            || c.starts_with("vp09")
            || c.starts_with("vp8")
    });
    if has_other_video {
        return false;
    }
    // If only `mp4a` appears, this is an audio-only stream.
    let audio_only = !tokens.is_empty()
        && tokens
            .iter()
            .all(|c| c.starts_with("mp4a") || c.starts_with("ac-3") || c.starts_with("ec-3"));
    !audio_only
}

fn rank_master_variants(master: &MasterPlaylist) -> Vec<StreamVariant> {
    let mut compatible: Vec<StreamVariant> = master
        .variants
        .iter()
        .filter(|v| is_compatible_video_variant(v))
        .cloned()
        .collect();

    // Prefer variants with height <= 1080 first (ordered highest bandwidth -> lowest), then any
    // > 1080p variants last so Telegram mobile playback stays fast and under the 50 MiB limit.
    compatible.sort_by(|a, b| {
        let a_over_1080 = a.resolution.is_some_and(|(_, h)| h > 1080);
        let b_over_1080 = b.resolution.is_some_and(|(_, h)| h > 1080);
        a_over_1080.cmp(&b_over_1080).then_with(|| {
            let a_bw = a.average_bandwidth.unwrap_or(a.bandwidth);
            let b_bw = b.average_bandwidth.unwrap_or(b.bandwidth);
            b_bw.cmp(&a_bw)
        })
    });
    compatible
}

// ============================================================================
// Segment Downloader (Cumulative Byte-Cap + Byte-Range Cache)
// ============================================================================

async fn fetch_segment_bytes(
    fetcher: &dyn MediaStreamFetcher,
    uri: &Url,
    byte_range: Option<ByteRange>,
    remaining_budget: usize,
    use_proxy: bool,
    range_file_cache: &mut HashMap<String, Bytes>,
) -> AppResult<(Bytes, usize)> {
    if let Some(br) = byte_range {
        let key = uri.as_str().to_owned();
        if let Some(full) = range_file_cache.get(&key) {
            let end = br.offset.saturating_add(br.length);
            if end > full.len() {
                return Err(AppError::Validation(
                    "HLS #EXT-X-BYTERANGE exceeds downloaded resource length".to_owned(),
                ));
            }
            return Ok((full.slice(br.offset..end), 0));
        }
        let fetched = fetcher
            .fetch_media(&key, remaining_budget, use_proxy)
            .await?;
        let downloaded_len = fetched.bytes.len();
        let end = br.offset.saturating_add(br.length);
        if end > downloaded_len {
            return Err(AppError::Validation(
                "HLS #EXT-X-BYTERANGE exceeds downloaded resource length".to_owned(),
            ));
        }
        let sliced = fetched.bytes.slice(br.offset..end);
        range_file_cache.insert(key, fetched.bytes);
        return Ok((sliced, downloaded_len));
    }

    let fetched = fetcher
        .fetch_media(uri.as_str(), remaining_budget, use_proxy)
        .await?;
    let downloaded_len = fetched.bytes.len();
    Ok((fetched.bytes, downloaded_len))
}

/// Download all segments of a playlist while enforcing the shared cumulative `raw_budget` cap and
/// returning bytes in original playlist order. Uses bounded concurrent downloads for standard
/// distinct-URL segments, and falls back to sequential `range_cache` reuse for `#EXT-X-BYTERANGE`
/// playlists so shared backing files are never fetched multiple times.
async fn download_segments_ordered<'a>(
    fetcher: &'a dyn MediaStreamFetcher,
    segments: &[MediaSegment],
    raw_budget: usize,
    downloaded_total: &mut usize,
    use_proxy: bool,
    range_cache: &mut HashMap<String, Bytes>,
    budget_err_msg: &'static str,
) -> AppResult<Vec<Bytes>> {
    if segments.is_empty() {
        return Ok(Vec::new());
    }

    if segments.iter().any(|seg| seg.byte_range.is_some()) {
        let mut out = Vec::with_capacity(segments.len());
        for seg in segments {
            let rem = raw_budget.saturating_sub(*downloaded_total);
            if rem == 0 {
                return Err(AppError::Validation(budget_err_msg.to_owned()));
            }
            let (seg_bytes, used) = fetch_segment_bytes(
                fetcher,
                &seg.uri,
                seg.byte_range,
                rem,
                use_proxy,
                range_cache,
            )
            .await?;
            *downloaded_total = downloaded_total.saturating_add(used);
            out.push(seg_bytes);
        }
        return Ok(out);
    }

    let total_counter = Arc::new(AtomicUsize::new(*downloaded_total));
    let mut ordered: Vec<Option<Bytes>> = vec![None; segments.len()];
    let mut next_idx = 0usize;
    let mut in_flight = FuturesUnordered::new();

    let spawn_one = |idx: usize,
                     uri: Url,
                     counter: Arc<AtomicUsize>,
                     fetcher: &'a dyn MediaStreamFetcher| async move {
        let used_so_far = counter.load(Ordering::Acquire);
        let rem = raw_budget.saturating_sub(used_so_far);
        if rem == 0 {
            return Err(AppError::Validation(budget_err_msg.to_owned()));
        }
        let fetched = fetcher.fetch_media(uri.as_str(), rem, use_proxy).await?;
        let len = fetched.bytes.len();
        let prev = counter.fetch_add(len, Ordering::AcqRel);
        if prev.saturating_add(len) > raw_budget {
            return Err(AppError::Validation(budget_err_msg.to_owned()));
        }
        Ok((idx, fetched.bytes))
    };

    while next_idx < segments.len() && in_flight.len() < HLS_SEGMENT_CONCURRENCY {
        let uri = segments[next_idx].uri.clone();
        in_flight.push(spawn_one(
            next_idx,
            uri,
            Arc::clone(&total_counter),
            fetcher,
        ));
        next_idx += 1;
    }

    while let Some(res) = in_flight.next().await {
        let (idx, bytes) = res?;
        ordered[idx] = Some(bytes);
        if next_idx < segments.len() {
            let uri = segments[next_idx].uri.clone();
            in_flight.push(spawn_one(
                next_idx,
                uri,
                Arc::clone(&total_counter),
                fetcher,
            ));
            next_idx += 1;
        }
    }

    *downloaded_total = total_counter.load(Ordering::Acquire);
    Ok(ordered
        .into_iter()
        .map(|slot| slot.expect("all HLS segments populated"))
        .collect())
}

async fn run_hls_remux_blocking<T, F>(work: F) -> AppResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> AppResult<T> + Send + 'static,
{
    let permit = HLS_REMUX_SEMAPHORE
        .acquire()
        .await
        .expect("HLS remux semaphore is never closed");
    let result = tokio::task::spawn_blocking(work).await;
    drop(permit);
    result.map_err(|err| AppError::Internal(anyhow::anyhow!("HLS remux task panicked: {err}")))?
}

fn finalize_remuxed_mp4(
    mp4_bytes: Vec<u8>,
    max_bytes: usize,
    variant_resolution: Option<(u32, u32)>,
    container_label: &str,
) -> AppResult<RemuxedHlsVideo> {
    if mp4_bytes.len() > max_bytes {
        return Err(AppError::Validation(format!(
            "remuxed {container_label} ({} bytes) exceeded cap ({max_bytes} bytes)",
            mp4_bytes.len()
        )));
    }
    let mut video_meta = crate::channels::telegram::parse_mp4_metadata(&mp4_bytes);
    if video_meta.width.is_none()
        && let Some((w, h)) = variant_resolution
    {
        video_meta.width = Some(w);
        video_meta.height = Some(h);
    }
    Ok(RemuxedHlsVideo {
        mp4_bytes: Bytes::from(mp4_bytes),
        video_meta,
        variant_resolution,
    })
}

async fn download_and_remux_media_playlist(
    fetcher: &dyn MediaStreamFetcher,
    playlist: &MediaPlaylist,
    separate_audio: Option<&MediaPlaylist>,
    variant_resolution: Option<(u32, u32)>,
    max_bytes: usize,
    use_proxy: bool,
) -> AppResult<RemuxedHlsVideo> {
    let raw_budget = max_bytes.saturating_sub(MP4_CONTAINER_RESERVE_BYTES);
    let mut downloaded_total: usize = 0;
    let mut range_cache: HashMap<String, Bytes> = HashMap::new();

    // CMAF / fMP4 path (`#EXT-X-MAP` present)
    if let Some(ref map) = playlist.init_map {
        let remaining = raw_budget.saturating_sub(downloaded_total);
        if remaining == 0 {
            return Err(AppError::Validation(
                "HLS stream exceeded size budget".to_owned(),
            ));
        }
        let (init_bytes, used) = fetch_segment_bytes(
            fetcher,
            &map.uri,
            map.byte_range,
            remaining,
            use_proxy,
            &mut range_cache,
        )
        .await?;
        downloaded_total = downloaded_total.saturating_add(used);

        let fragments = download_segments_ordered(
            fetcher,
            &playlist.segments,
            raw_budget,
            &mut downloaded_total,
            use_proxy,
            &mut range_cache,
            "HLS fMP4 segments exceeded size budget",
        )
        .await?;

        // When no separate fMP4 audio playlist exists, parse, mux, and extract metadata in a
        // single blocking call.
        let Some(audio_pl) = separate_audio.filter(|pl| pl.init_map.is_some()) else {
            return run_hls_remux_blocking(move || {
                let tracks = parse_cmaf_tracks(&init_bytes, &fragments, MAX_HLS_TOTAL_SAMPLES)?;
                let mp4_bytes = write_faststart_mp4(&tracks)?;
                finalize_remuxed_mp4(mp4_bytes, max_bytes, variant_resolution, "fMP4")
            })
            .await;
        };
        let audio_map = audio_pl
            .init_map
            .as_ref()
            .expect("filtered separate audio playlist has init_map");

        let mut tracks = run_hls_remux_blocking(move || {
            parse_cmaf_tracks(&init_bytes, &fragments, MAX_HLS_TOTAL_SAMPLES)
        })
        .await?;

        // Optional separate fMP4 audio rendition (downloaded asynchronously outside the remux gate)
        let mut separate_audio_bufs: Option<(Bytes, Vec<Bytes>, usize)> = None;
        if !tracks.iter().any(|t| t.handler == TrackHandler::Audio) {
            let used_samples: usize = tracks.iter().map(|t| t.samples.len()).sum();
            let remaining_samples = MAX_HLS_TOTAL_SAMPLES.saturating_sub(used_samples);
            let rem = raw_budget.saturating_sub(downloaded_total);
            if rem > 0
                && remaining_samples > 0
                && let Ok((a_init, a_used)) = fetch_segment_bytes(
                    fetcher,
                    &audio_map.uri,
                    audio_map.byte_range,
                    rem,
                    use_proxy,
                    &mut range_cache,
                )
                .await
            {
                downloaded_total = downloaded_total.saturating_add(a_used);
                if let Ok(a_frags) = download_segments_ordered(
                    fetcher,
                    &audio_pl.segments,
                    raw_budget,
                    &mut downloaded_total,
                    use_proxy,
                    &mut range_cache,
                    "HLS fMP4 audio segments exceeded size budget",
                )
                .await
                {
                    separate_audio_bufs = Some((a_init, a_frags, remaining_samples));
                }
            }
        }

        return run_hls_remux_blocking(move || {
            if let Some((a_init, a_frags, remaining_samples)) = separate_audio_bufs
                && let Ok(a_tracks) = parse_cmaf_tracks(&a_init, &a_frags, remaining_samples)
            {
                for at in a_tracks {
                    if at.handler == TrackHandler::Audio {
                        tracks.push(at);
                        break;
                    }
                }
            }

            let mp4_bytes = write_faststart_mp4(&tracks)?;
            finalize_remuxed_mp4(mp4_bytes, max_bytes, variant_resolution, "fMP4")
        })
        .await;
    }

    // MPEG-TS (`.ts`) path
    let ts_segments = download_segments_ordered(
        fetcher,
        &playlist.segments,
        raw_budget,
        &mut downloaded_total,
        use_proxy,
        &mut range_cache,
        "HLS MPEG-TS segments exceeded size budget",
    )
    .await?;

    let mut separate_audio_segments: Vec<Bytes> = Vec::new();
    if let Some(audio_pl) = separate_audio
        && audio_pl.init_map.is_none()
        && let Ok(segs) = download_segments_ordered(
            fetcher,
            &audio_pl.segments,
            raw_budget,
            &mut downloaded_total,
            use_proxy,
            &mut range_cache,
            "HLS MPEG-TS audio segments exceeded size budget",
        )
        .await
    {
        separate_audio_segments = segs;
    }

    run_hls_remux_blocking(move || {
        let mp4_bytes = remux_mpegts_segments_to_mp4(
            &ts_segments,
            &separate_audio_segments,
            variant_resolution,
        )?;
        finalize_remuxed_mp4(mp4_bytes, max_bytes, variant_resolution, "MP4")
    })
    .await
}

// ============================================================================
// MPEG-TS (`.ts`) Demuxer: PAT / PMT / PES -> H.264 Annex-B + ADTS AAC
// ============================================================================

#[derive(Debug, Clone)]
struct PesPacket {
    pts: Option<u64>,
    dts: Option<u64>,
    payload: Vec<u8>,
}

#[derive(Default)]
struct TsDemuxState {
    pmt_pid: Option<u16>,
    video_pid: Option<u16>,
    audio_pid: Option<u16>,
    video_buf: Vec<u8>,
    audio_buf: Vec<u8>,
    video_pes: Vec<PesPacket>,
    audio_pes: Vec<PesPacket>,
    video_last_pts: Option<u64>,
    video_last_dts: Option<u64>,
    audio_last_pts: Option<u64>,
    audio_last_dts: Option<u64>,
}

impl TsDemuxState {
    fn feed_segment(&mut self, data: &[u8]) {
        let Some((mut offset, stride)) = detect_ts_stride(data) else {
            return;
        };

        while offset + 188 <= data.len() {
            let pkt = if stride == 192 {
                &data[offset + 4..offset + 192]
            } else {
                &data[offset..offset + 188]
            };
            offset += stride;

            if pkt[0] != 0x47 {
                // Attempt quick resync on next 0x47
                if let Some(next_sync) = data[offset.saturating_sub(stride - 1)..]
                    .iter()
                    .position(|&b| b == 0x47)
                {
                    offset = offset.saturating_sub(stride - 1) + next_sync;
                } else {
                    break;
                }
                continue;
            }

            let pusi = (pkt[1] & 0x40) != 0;
            let pid = (((pkt[1] & 0x1F) as u16) << 8) | (pkt[2] as u16);
            let afc = (pkt[3] >> 4) & 0x03;

            let mut pos = 4usize;
            if afc == 0 || afc == 2 {
                continue; // no payload
            }
            if afc == 3 {
                let adapt_len = pkt[4] as usize;
                pos = 5 + adapt_len;
                if pos >= 188 {
                    continue;
                }
            }
            let payload = &pkt[pos..188];

            if pid == 0x0000 {
                self.parse_pat(payload, pusi);
            } else if Some(pid) == self.pmt_pid {
                self.parse_pmt(payload, pusi);
            } else if Some(pid) == self.video_pid {
                if pusi {
                    self.flush_video_pes();
                }
                self.video_buf.extend_from_slice(payload);
            } else if Some(pid) == self.audio_pid {
                if pusi {
                    self.flush_audio_pes();
                }
                self.audio_buf.extend_from_slice(payload);
            }
        }

        // Flush segment-terminal PES packets cleanly.
        self.flush_video_pes();
        self.flush_audio_pes();
    }

    fn parse_pat(&mut self, payload: &[u8], pusi: bool) {
        let mut idx = 0usize;
        if pusi {
            if payload.is_empty() {
                return;
            }
            idx = 1 + payload[0] as usize;
        }
        if idx + 8 > payload.len() || payload[idx] != 0x00 {
            return;
        }
        let section_len = ((((payload[idx + 1] & 0x0F) as usize) << 8)
            | (payload[idx + 2] as usize))
            .min(payload.len().saturating_sub(idx + 3));
        let entries_start = idx + 8;
        let entries_end = (idx + 3 + section_len).saturating_sub(4);
        let mut p = entries_start;
        while p + 4 <= entries_end && p + 4 <= payload.len() {
            let program_num = u16::from_be_bytes([payload[p], payload[p + 1]]);
            let pid = (((payload[p + 2] & 0x1F) as u16) << 8) | (payload[p + 3] as u16);
            if program_num != 0 {
                self.pmt_pid = Some(pid);
                break;
            }
            p += 4;
        }
    }

    fn parse_pmt(&mut self, payload: &[u8], pusi: bool) {
        let mut idx = 0usize;
        if pusi {
            if payload.is_empty() {
                return;
            }
            idx = 1 + payload[0] as usize;
        }
        if idx + 12 > payload.len() || payload[idx] != 0x02 {
            return;
        }
        let section_len = ((((payload[idx + 1] & 0x0F) as usize) << 8)
            | (payload[idx + 2] as usize))
            .min(payload.len().saturating_sub(idx + 3));
        let prog_info_len =
            (((payload[idx + 10] & 0x0F) as usize) << 8) | (payload[idx + 11] as usize);
        let mut p = idx + 12 + prog_info_len;
        let end = (idx + 3 + section_len).saturating_sub(4);
        while p + 5 <= end && p + 5 <= payload.len() {
            let stream_type = payload[p];
            let es_pid = (((payload[p + 1] & 0x1F) as u16) << 8) | (payload[p + 2] as u16);
            let es_info_len = (((payload[p + 3] & 0x0F) as usize) << 8) | (payload[p + 4] as usize);
            match stream_type {
                0x1B if self.video_pid.is_none() => self.video_pid = Some(es_pid),
                0x0F if self.audio_pid.is_none() => self.audio_pid = Some(es_pid),
                _ => {}
            }
            p += 5 + es_info_len;
        }
    }

    fn flush_video_pes(&mut self) {
        if self.video_buf.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.video_buf);
        if let Some(pkt) =
            parse_pes_packet(&raw, &mut self.video_last_pts, &mut self.video_last_dts)
        {
            self.video_pes.push(pkt);
        }
    }

    fn flush_audio_pes(&mut self) {
        if self.audio_buf.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.audio_buf);
        if let Some(pkt) =
            parse_pes_packet(&raw, &mut self.audio_last_pts, &mut self.audio_last_dts)
        {
            self.audio_pes.push(pkt);
        }
    }
}

fn detect_ts_stride(data: &[u8]) -> Option<(usize, usize)> {
    if data.len() < 188 {
        return None;
    }
    for offset in 0..data.len().min(512) {
        if data[offset] == 0x47 {
            if offset + 188 < data.len() && data[offset + 188] == 0x47 {
                return Some((offset, 188));
            }
            if offset >= 4 && offset + 192 < data.len() && data[offset + 192] == 0x47 {
                return Some((offset - 4, 192));
            }
            if offset + 188 == data.len() {
                return Some((offset, 188));
            }
        }
    }
    None
}

fn parse_pes_packet(
    raw: &[u8],
    last_pts: &mut Option<u64>,
    last_dts: &mut Option<u64>,
) -> Option<PesPacket> {
    if raw.len() < 9 || raw[0] != 0x00 || raw[1] != 0x00 || raw[2] != 0x01 {
        return None;
    }
    let flags = raw[7];
    let header_data_len = raw[8] as usize;
    let payload_start = 9 + header_data_len;
    if payload_start > raw.len() {
        return None;
    }
    let pts_dts_flags = (flags >> 6) & 0x03;
    let mut pts = None;
    let mut dts = None;
    if pts_dts_flags == 0x02 && raw.len() >= 14 {
        let p = unwrap_ts_33bit(parse_ts_timestamp(&raw[9..14]), *last_pts);
        *last_pts = Some(p);
        *last_dts = Some(p);
        pts = Some(p);
        dts = Some(p);
    } else if pts_dts_flags == 0x03 && raw.len() >= 19 {
        let p = unwrap_ts_33bit(parse_ts_timestamp(&raw[9..14]), *last_pts);
        let d = unwrap_ts_33bit(parse_ts_timestamp(&raw[14..19]), *last_dts);
        *last_pts = Some(p);
        *last_dts = Some(d);
        pts = Some(p);
        dts = Some(d);
    }

    Some(PesPacket {
        pts,
        dts,
        payload: raw[payload_start..].to_vec(),
    })
}

fn parse_ts_timestamp(b: &[u8]) -> u64 {
    ((((b[0] as u64) >> 1) & 0x07) << 30)
        | ((b[1] as u64) << 22)
        | ((((b[2] as u64) >> 1) & 0x7F) << 15)
        | ((b[3] as u64) << 7)
        | (((b[4] as u64) >> 1) & 0x7F)
}

fn unwrap_ts_33bit(raw_33: u64, prev: Option<u64>) -> u64 {
    const WRAP: u64 = 1u64 << 33;
    const HALF: u64 = 1u64 << 32;
    let Some(prev_val) = prev else {
        return raw_33;
    };
    let base = prev_val & !(WRAP - 1);
    let mut candidate = base + raw_33;
    if candidate + HALF < prev_val {
        candidate += WRAP;
    } else if candidate > prev_val + HALF && candidate >= WRAP {
        candidate -= WRAP;
    }
    candidate
}

/// Remux MPEG-TS segments (plus optional separate MPEG-TS/ADTS audio segments) into a single
/// Faststart ISO-BMFF `.mp4` buffer.
pub fn remux_mpegts_segments_to_mp4(
    segments: &[Bytes],
    separate_audio_segments: &[Bytes],
    fallback_resolution: Option<(u32, u32)>,
) -> AppResult<Vec<u8>> {
    let mut demux = TsDemuxState::default();
    for seg in segments {
        demux.feed_segment(seg);
    }

    // Parse H.264 video samples from PES packets, consuming video PES buffers immediately to
    // keep peak memory bounded.
    let video_pes = std::mem::take(&mut demux.video_pes);
    let mut sps_list: Vec<Vec<u8>> = Vec::new();
    let mut pps_list: Vec<Vec<u8>> = Vec::new();
    let mut raw_video_frames: Vec<(u64, u64, bool, Vec<u8>)> = Vec::new();

    for pes in video_pes {
        let nals = split_annex_b_nals(&pes.payload);
        let mut avcc_sample = Vec::new();
        let mut is_sync = false;
        let mut has_vcl = false;

        for nal in nals {
            if nal.is_empty() {
                continue;
            }
            let nal_type = nal[0] & 0x1F;
            match nal_type {
                7 => {
                    if !sps_list.iter().any(|s| s.as_slice() == nal) {
                        sps_list.push(nal.to_vec());
                    }
                }
                8 => {
                    if !pps_list.iter().any(|p| p.as_slice() == nal) {
                        pps_list.push(nal.to_vec());
                    }
                }
                9..=12 => {
                    // Drop AUD, End of Sequence, End of Stream, and Filler NALs.
                }
                _ => {
                    if nal_type == 5 {
                        is_sync = true;
                        has_vcl = true;
                    } else if (1..=4).contains(&nal_type) {
                        has_vcl = true;
                    }
                    avcc_sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc_sample.extend_from_slice(nal);
                }
            }
        }

        if has_vcl && !avcc_sample.is_empty() {
            if raw_video_frames.len() >= MAX_HLS_TOTAL_SAMPLES {
                return Err(AppError::Validation(format!(
                    "MPEG-TS video stream exceeds total sample cap ({MAX_HLS_TOTAL_SAMPLES})"
                )));
            }
            let dts = pes.dts.or(pes.pts).unwrap_or(0);
            let pts = pes.pts.unwrap_or(dts);
            raw_video_frames.push((dts, pts, is_sync, avcc_sample));
        }
    }

    if raw_video_frames.is_empty() || sps_list.is_empty() || pps_list.is_empty() {
        return Err(AppError::Validation(
            "MPEG-TS stream does not contain valid H.264 (SPS/PPS + video) frames".to_owned(),
        ));
    }

    // Derive video dimensions from SPS RBSP first, falling back to HLS playlist RESOLUTION.
    let valid_fallback = fallback_resolution.filter(|&(w, h)| {
        (1..=MAX_VIDEO_DIMENSION).contains(&w) && (1..=MAX_VIDEO_DIMENSION).contains(&h)
    });
    let (width, height) = sps_list
        .first()
        .and_then(|sps| parse_h264_sps_dimensions(sps))
        .or(valid_fallback)
        .unwrap_or((1280, 720));

    // Compute per-frame durations & composition offsets in 90kHz ticks without cloning frame data.
    let frame_dts: Vec<u64> = raw_video_frames.iter().map(|f| f.0).collect();
    let mut deltas: Vec<u32> = Vec::with_capacity(frame_dts.len());
    for win in frame_dts.windows(2) {
        let diff = win[1].saturating_sub(win[0]);
        if diff > 0 && diff < 90_000 {
            deltas.push(diff as u32);
        }
    }
    let default_delta = if deltas.is_empty() {
        3000u32 // 30 fps fallback in 90kHz ticks
    } else {
        deltas.sort_unstable();
        deltas[deltas.len() / 2]
    };

    let video_first_dts = frame_dts[0];
    let frame_count = raw_video_frames.len();
    let mut video_samples = Vec::with_capacity(frame_count);
    for (idx, (dts, pts, is_sync, data)) in raw_video_frames.into_iter().enumerate() {
        let dur = if idx + 1 < frame_count {
            let diff = frame_dts[idx + 1].saturating_sub(dts);
            if diff > 0 && diff < 90_000 {
                diff as u32
            } else {
                default_delta
            }
        } else {
            default_delta
        };
        let ctts = (pts as i64)
            .saturating_sub(dts as i64)
            .clamp(-90_000, 90_000) as i32;
        video_samples.push(MuxSample {
            duration: dur,
            ctts_offset: ctts,
            is_sync,
            data,
        });
    }
    drop(frame_dts);

    let video_stsd = build_avc1_stsd_entry(width, height, &sps_list, &pps_list)?;

    // Parse ADTS AAC audio (either muxed inside the main TS or from a separate audio rendition).
    let mut audio_pes_source = std::mem::take(&mut demux.audio_pes);
    drop(demux);
    if audio_pes_source.is_empty() && !separate_audio_segments.is_empty() {
        let mut audio_demux = TsDemuxState::default();
        for seg in separate_audio_segments {
            if detect_ts_stride(seg).is_some() {
                audio_demux.feed_segment(seg);
            } else {
                // Raw ADTS segment (common in Apple HLS audio-only renditions).
                audio_pes_source.push(PesPacket {
                    pts: None,
                    dts: None,
                    payload: seg.to_vec(),
                });
            }
        }
        if !audio_demux.audio_pes.is_empty() {
            audio_pes_source = audio_demux.audio_pes;
        }
    }

    let audio_first_pts = audio_pes_source.iter().find_map(|p| p.pts);
    let mut audio_raw_stream = Vec::new();
    for pes in audio_pes_source {
        audio_raw_stream.extend_from_slice(&pes.payload);
    }

    let mut tracks = Vec::with_capacity(2);
    let min_start_90k = match audio_first_pts {
        Some(a_pts) => video_first_dts.min(a_pts),
        None => video_first_dts,
    };

    let video_sample_count = video_samples.len();
    let video_delay_ms = ((video_first_dts.saturating_sub(min_start_90k)) * 1000) / 90_000;
    tracks.push(MuxTrack {
        handler: TrackHandler::Video,
        timescale: 90_000,
        width,
        height,
        initial_delay_ms: video_delay_ms,
        stsd_entry: video_stsd,
        samples: video_samples,
    });

    let remaining_audio_samples = MAX_HLS_TOTAL_SAMPLES.saturating_sub(video_sample_count);
    let parsed_aac = parse_adts_aac_stream(&audio_raw_stream, remaining_audio_samples)?;
    drop(audio_raw_stream);
    if let Some(aac) = parsed_aac {
        let audio_stsd =
            build_mp4a_stsd_entry(aac.sample_rate, aac.channels, &aac.audio_specific_config);
        let audio_samples = aac
            .frames
            .into_iter()
            .map(|frame| MuxSample {
                duration: 1024,
                ctts_offset: 0,
                is_sync: true,
                data: frame,
            })
            .collect();
        let audio_delay_ms = audio_first_pts
            .map(|a_pts| ((a_pts.saturating_sub(min_start_90k)) * 1000) / 90_000)
            .unwrap_or(0);
        tracks.push(MuxTrack {
            handler: TrackHandler::Audio,
            timescale: aac.sample_rate,
            width: 0,
            height: 0,
            initial_delay_ms: audio_delay_ms,
            stsd_entry: audio_stsd,
            samples: audio_samples,
        });
    }

    write_faststart_mp4(&tracks)
}

fn split_annex_b_nals(buf: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= buf.len() {
        if buf[i] == 0x00 && buf[i + 1] == 0x00 {
            if buf[i + 2] == 0x01 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 4 <= buf.len() && buf[i + 2] == 0x00 && buf[i + 3] == 0x01 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let nal_start = starts[idx].1;
        let nal_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            buf.len()
        };
        if nal_start < nal_end {
            nals.push(&buf[nal_start..nal_end]);
        }
    }
    nals
}

// ============================================================================
// H.264 SPS RBSP Dimension Parser (ISO/IEC 14496-10 §7.3.2.1.1)
// ============================================================================

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.data.len() {
            return None;
        }
        let shift = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some(((self.data[byte_idx] >> shift) & 1) as u32)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let base = (1u64 << leading_zeros) - 1;
        let suffix = u64::from(self.read_bits(leading_zeros)?);
        u32::try_from(base.checked_add(suffix)?).ok()
    }

    fn read_se(&mut self) -> Option<i64> {
        let code_num = i64::from(self.read_ue()?);
        let val = (code_num + 1) / 2;
        if code_num % 2 == 0 {
            Some(-val)
        } else {
            Some(val)
        }
    }
}

fn remove_emulation_prevention_bytes(nal: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(nal.len());
    let mut i = 0;
    while i < nal.len() {
        if i + 2 < nal.len() && nal[i] == 0x00 && nal[i + 1] == 0x00 && nal[i + 2] == 0x03 {
            rbsp.push(0x00);
            rbsp.push(0x00);
            i += 3;
        } else {
            rbsp.push(nal[i]);
            i += 1;
        }
    }
    rbsp
}

fn parse_h264_sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    if sps_nal.len() < 4 || (sps_nal[0] & 0x1F) != 7 {
        return None;
    }
    let rbsp = remove_emulation_prevention_bytes(&sps_nal[1..]);
    let mut br = BitReader::new(&rbsp);

    let profile_idc = br.read_bits(8)?;
    let _constraint_flags = br.read_bits(8)?;
    let _level_idc = br.read_bits(8)?;
    let _sps_id = br.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.read_ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = br.read_bit()?;
        }
        let _bit_depth_luma = br.read_ue()?;
        let _bit_depth_chroma = br.read_ue()?;
        let _qpprime_y_zero = br.read_bit()?;
        let seq_scaling_matrix_present = br.read_bit()?;
        if seq_scaling_matrix_present != 0 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if br.read_bit()? != 0 {
                    let size = if i < 6 { 16 } else { 64 };
                    let mut last_scale = 8i64;
                    let mut next_scale = 8i64;
                    for _ in 0..size {
                        if next_scale != 0 {
                            let delta_scale = br.read_se()?;
                            next_scale = last_scale.wrapping_add(delta_scale).rem_euclid(256);
                        }
                        last_scale = if next_scale == 0 {
                            last_scale
                        } else {
                            next_scale
                        };
                    }
                }
            }
        }
    }

    let _log2_max_frame_num = br.read_ue()?;
    let pic_order_cnt_type = br.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc_lsb = br.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order_always_zero = br.read_bit()?;
        let _offset_for_non_ref = br.read_se()?;
        let _offset_for_top_to_bottom = br.read_se()?;
        let num_ref_frames_in_poc = br.read_ue()?;
        for _ in 0..num_ref_frames_in_poc.min(256) {
            let _ = br.read_se()?;
        }
    }

    let _max_num_ref_frames = br.read_ue()?;
    let _gaps_in_frame_num = br.read_bit()?;
    let pic_width_in_mbs_minus1 = br.read_ue()?;
    let pic_height_in_map_units_minus1 = br.read_ue()?;
    let frame_mbs_only_flag = br.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_frame_field = br.read_bit()?;
    }
    let _direct_8x8_inference = br.read_bit()?;
    let frame_cropping_flag = br.read_bit()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag != 0 {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let frame_height_mult = 2u32.checked_sub(frame_mbs_only_flag)?;
    let (crop_unit_x, crop_unit_y) = if chroma_format_idc == 0 || separate_colour_plane_flag != 0 {
        (1u32, frame_height_mult)
    } else {
        let sub_width_c = if chroma_format_idc == 3 { 1u32 } else { 2u32 };
        let sub_height_c = if chroma_format_idc == 1 { 2u32 } else { 1u32 };
        (sub_width_c, sub_height_c.checked_mul(frame_height_mult)?)
    };

    let raw_w = pic_width_in_mbs_minus1.checked_add(1)?.checked_mul(16)?;
    let raw_h = pic_height_in_map_units_minus1
        .checked_add(1)?
        .checked_mul(16)?
        .checked_mul(frame_height_mult)?;
    let crop_x = crop_left
        .checked_add(crop_right)?
        .checked_mul(crop_unit_x)?;
    let crop_y = crop_top
        .checked_add(crop_bottom)?
        .checked_mul(crop_unit_y)?;
    let width = raw_w.checked_sub(crop_x)?;
    let height = raw_h.checked_sub(crop_y)?;
    ((1..=MAX_VIDEO_DIMENSION).contains(&width) && (1..=MAX_VIDEO_DIMENSION).contains(&height))
        .then_some((width, height))
}

// ============================================================================
// ADTS AAC Frame Parser
// ============================================================================

const AAC_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

#[derive(Debug)]
struct ParsedAdtsStream {
    sample_rate: u32,
    channels: u16,
    audio_specific_config: [u8; 2],
    frames: Vec<Vec<u8>>,
}

fn parse_adts_aac_stream(buf: &[u8], max_frames: usize) -> AppResult<Option<ParsedAdtsStream>> {
    let mut frames = Vec::new();
    let mut config: Option<(u32, u16, [u8; 2])> = None;
    let mut i = 0usize;

    while i + 7 <= buf.len() {
        if buf[i] != 0xFF || (buf[i + 1] & 0xF0) != 0xF0 {
            i += 1;
            continue;
        }
        let protection_absent = (buf[i + 1] & 0x01) != 0;
        let hdr_len = if protection_absent { 7 } else { 9 };
        let object_type = ((buf[i + 2] >> 6) & 0x03) + 1;
        let sf_index = ((buf[i + 2] >> 2) & 0x0F) as usize;
        let channel_cfg = (((buf[i + 2] & 0x01) << 2) | ((buf[i + 3] >> 6) & 0x03)) as u16;
        let frame_len = (((buf[i + 3] & 0x03) as usize) << 11)
            | ((buf[i + 4] as usize) << 3)
            | (((buf[i + 5] >> 5) & 0x07) as usize);

        if sf_index >= AAC_SAMPLE_RATES.len()
            || frame_len < hdr_len
            || i.checked_add(frame_len).is_none_or(|end| end > buf.len())
        {
            i += 1;
            continue;
        }
        // Validate next syncword if not at end of stream so random 0xFFF bytes don't false-match.
        if let Some(next_end) = i.checked_add(frame_len).and_then(|p| p.checked_add(2))
            && next_end <= buf.len()
            && (buf[i + frame_len] != 0xFF || (buf[i + frame_len + 1] & 0xF0) != 0xF0)
        {
            i += 1;
            continue;
        }

        if frames.len() >= max_frames {
            return Err(AppError::Validation(format!(
                "ADTS AAC audio stream exceeds total sample cap ({MAX_HLS_TOTAL_SAMPLES})"
            )));
        }

        if config.is_none() {
            let sr = AAC_SAMPLE_RATES[sf_index];
            let channels = if channel_cfg == 7 {
                8
            } else {
                channel_cfg.max(1)
            };
            let asc0 = (object_type << 3) | ((sf_index as u8) >> 1);
            let asc1 = (((sf_index as u8) & 1) << 7) | ((channel_cfg as u8 & 0x0F) << 3);
            config = Some((sr, channels, [asc0, asc1]));
        }

        frames.push(buf[i + hdr_len..i + frame_len].to_vec());
        i += frame_len;
    }

    let Some((sample_rate, channels, audio_specific_config)) = config else {
        return Ok(None);
    };
    if frames.is_empty() {
        return Ok(None);
    }
    Ok(Some(ParsedAdtsStream {
        sample_rate,
        channels,
        audio_specific_config,
        frames,
    }))
}

// ============================================================================
// CMAF / fMP4 (`init.mp4` + `.m4s`) Defragmenter
// ============================================================================

#[derive(Debug, Clone)]
struct CmafTrackInit {
    track_id: u32,
    handler: TrackHandler,
    timescale: u32,
    width: u32,
    height: u32,
    stsd_entry: Vec<u8>,
    default_duration: u32,
    default_size: u32,
    default_flags: u32,
}

fn parse_cmaf_tracks(
    init_bytes: &[u8],
    fragments: &[Bytes],
    max_total_samples: usize,
) -> AppResult<Vec<MuxTrack>> {
    let moov = find_child_box(init_bytes, b"moov")
        .ok_or_else(|| AppError::Validation("CMAF init segment missing moov box".to_owned()))?;

    let mut trex_defaults: HashMap<u32, (u32, u32, u32)> = HashMap::new();
    if let Some(mvex) = find_child_box(moov, b"mvex") {
        for (box_type, payload) in iter_mp4_boxes(mvex) {
            if box_type == *b"trex" && payload.len() >= 24 {
                let tid = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                let dur = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
                let size = u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]);
                let flags =
                    u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
                trex_defaults.insert(tid, (dur, size, flags));
            }
        }
    }

    let mut track_inits: Vec<CmafTrackInit> = Vec::new();
    for (box_type, trak) in iter_mp4_boxes(moov) {
        if box_type != *b"trak" {
            continue;
        }
        let Some(tkhd) = find_child_box(trak, b"tkhd") else {
            continue;
        };
        let Some((track_id, width, height)) = parse_tkhd_id_and_dims(tkhd) else {
            continue;
        };
        let Some(mdia) = find_child_box(trak, b"mdia") else {
            continue;
        };
        let Some(mdhd) = find_child_box(mdia, b"mdhd") else {
            continue;
        };
        let Some(timescale) = parse_mdhd_timescale(mdhd) else {
            continue;
        };
        let Some(hdlr) = find_child_box(mdia, b"hdlr") else {
            continue;
        };
        if hdlr.len() < 12 {
            continue;
        }
        let handler = match &hdlr[8..12] {
            b"vide" => TrackHandler::Video,
            b"soun" => TrackHandler::Audio,
            _ => continue,
        };
        let Some(minf) = find_child_box(mdia, b"minf") else {
            continue;
        };
        let Some(stbl) = find_child_box(minf, b"stbl") else {
            continue;
        };
        let Some(stsd) = find_child_box(stbl, b"stsd") else {
            continue;
        };
        // Skip FullBox header (4 bytes) + entry_count (4 bytes); keep first sample entry box verbatim.
        if stsd.len() <= 8 {
            continue;
        }
        let Some(first_entry) = first_raw_mp4_box(&stsd[8..]) else {
            continue;
        };
        let (default_duration, default_size, default_flags) =
            trex_defaults.get(&track_id).copied().unwrap_or((0, 0, 0));
        track_inits.push(CmafTrackInit {
            track_id,
            handler,
            timescale: timescale.max(1),
            width,
            height,
            stsd_entry: first_entry.to_vec(),
            default_duration,
            default_size,
            default_flags,
        });
    }

    if track_inits.is_empty() {
        return Err(AppError::Validation(
            "CMAF init segment contains no video/audio tracks".to_owned(),
        ));
    }

    let mut samples_by_track: HashMap<u32, Vec<MuxSample>> = HashMap::new();
    let mut total_samples: usize = 0;

    for frag in fragments {
        let mut cursor = 0usize;
        while cursor + 8 <= frag.len() {
            let (box_type, box_total_len, header_len) = match read_box_header(&frag[cursor..]) {
                Some(v) => v,
                None => break,
            };
            let Some(box_end) = cursor
                .checked_add(box_total_len)
                .filter(|&e| e <= frag.len())
            else {
                break;
            };
            if box_type == *b"moof" {
                let moof_offset = cursor;
                let moof_payload = &frag[cursor + header_len..box_end];
                for (child_type, traf) in iter_mp4_boxes(moof_payload) {
                    if child_type != *b"traf" {
                        continue;
                    }
                    let Some(tfhd) = find_child_box(traf, b"tfhd") else {
                        continue;
                    };
                    if tfhd.len() < 8 {
                        continue;
                    }
                    let tfhd_flags = u32::from_be_bytes([0, tfhd[1], tfhd[2], tfhd[3]]);
                    let track_id = u32::from_be_bytes([tfhd[4], tfhd[5], tfhd[6], tfhd[7]]);
                    let Some(init) = track_inits.iter().find(|t| t.track_id == track_id) else {
                        continue;
                    };
                    let mut p = 8usize;
                    let mut base_data_offset = moof_offset;
                    if (tfhd_flags & 0x00_0001) != 0 {
                        if p + 8 > tfhd.len() {
                            return Err(AppError::Validation(
                                "truncated CMAF tfhd base_data_offset".to_owned(),
                            ));
                        }
                        let raw_base = u64::from_be_bytes(tfhd[p..p + 8].try_into().unwrap());
                        let parsed_base = usize::try_from(raw_base).map_err(|_| {
                            AppError::Validation(
                                "CMAF tfhd base_data_offset exceeds addressable range".to_owned(),
                            )
                        })?;
                        if parsed_base > frag.len() {
                            return Err(AppError::Validation(
                                "CMAF tfhd base_data_offset exceeds fragment length".to_owned(),
                            ));
                        }
                        base_data_offset = parsed_base;
                        p += 8;
                    }
                    if (tfhd_flags & 0x00_0002) != 0 {
                        p += 4; // sample_description_index
                    }
                    let mut def_dur = init.default_duration;
                    if (tfhd_flags & 0x00_0008) != 0 && p + 4 <= tfhd.len() {
                        def_dur = u32::from_be_bytes(tfhd[p..p + 4].try_into().unwrap());
                        p += 4;
                    }
                    let mut def_size = init.default_size;
                    if (tfhd_flags & 0x00_0010) != 0 && p + 4 <= tfhd.len() {
                        def_size = u32::from_be_bytes(tfhd[p..p + 4].try_into().unwrap());
                        p += 4;
                    }
                    let mut def_flags = init.default_flags;
                    if (tfhd_flags & 0x00_0020) != 0 && p + 4 <= tfhd.len() {
                        def_flags = u32::from_be_bytes(tfhd[p..p + 4].try_into().unwrap());
                    }

                    let out_samples = samples_by_track.entry(track_id).or_default();

                    for (sub_type, trun) in iter_mp4_boxes(traf) {
                        if sub_type != *b"trun" || trun.len() < 8 {
                            continue;
                        }
                        let trun_version = trun[0];
                        let trun_flags = u32::from_be_bytes([0, trun[1], trun[2], trun[3]]);
                        let sample_count =
                            u32::from_be_bytes([trun[4], trun[5], trun[6], trun[7]]) as usize;

                        let remaining_samples = max_total_samples.saturating_sub(total_samples);
                        if sample_count > remaining_samples {
                            return Err(AppError::Validation(format!(
                                "CMAF trun sample_count ({sample_count}) exceeds total sample cap ({max_total_samples})"
                            )));
                        }

                        let mut tp = 8usize;
                        let mut data_pos = base_data_offset;
                        if (trun_flags & 0x00_0001) != 0 {
                            if tp + 4 > trun.len() {
                                return Err(AppError::Validation(
                                    "truncated CMAF trun data_offset".to_owned(),
                                ));
                            }
                            let data_offset =
                                i32::from_be_bytes(trun[tp..tp + 4].try_into().unwrap());
                            let shifted =
                                i128::from(base_data_offset as u64) + i128::from(data_offset);
                            if shifted < 0 || shifted > frag.len() as i128 {
                                return Err(AppError::Validation(
                                    "CMAF trun data_offset is out of fragment bounds".to_owned(),
                                ));
                            }
                            data_pos = shifted as usize;
                            tp += 4;
                        }
                        let mut first_sample_flags = None;
                        if (trun_flags & 0x00_0004) != 0 {
                            if tp + 4 > trun.len() {
                                return Err(AppError::Validation(
                                    "truncated CMAF trun first_sample_flags".to_owned(),
                                ));
                            }
                            first_sample_flags =
                                Some(u32::from_be_bytes(trun[tp..tp + 4].try_into().unwrap()));
                            tp += 4;
                        }

                        // Pre-validate that per-sample trun rows fit inside the trun box itself.
                        let per_sample_bytes = usize::from((trun_flags & 0x00_0100) != 0) * 4
                            + usize::from((trun_flags & 0x00_0200) != 0) * 4
                            + usize::from((trun_flags & 0x00_0400) != 0) * 4
                            + usize::from((trun_flags & 0x00_0800) != 0) * 4;
                        if per_sample_bytes > 0 {
                            let required = sample_count
                                .checked_mul(per_sample_bytes)
                                .and_then(|n| tp.checked_add(n));
                            if required.is_none_or(|end| end > trun.len()) {
                                return Err(AppError::Validation(
                                    "CMAF trun table truncated before sample_count".to_owned(),
                                ));
                            }
                        }

                        for s_idx in 0..sample_count {
                            if total_samples >= max_total_samples {
                                return Err(AppError::Validation(format!(
                                    "CMAF stream exceeds total sample cap ({max_total_samples})"
                                )));
                            }
                            let duration = if (trun_flags & 0x00_0100) != 0 {
                                let d = u32::from_be_bytes(trun[tp..tp + 4].try_into().unwrap());
                                tp += 4;
                                d
                            } else {
                                def_dur
                            };
                            let size = if (trun_flags & 0x00_0200) != 0 {
                                let sz = u32::from_be_bytes(trun[tp..tp + 4].try_into().unwrap());
                                tp += 4;
                                sz as usize
                            } else {
                                def_size as usize
                            };
                            let flags = if (trun_flags & 0x00_0400) != 0 {
                                let fl = u32::from_be_bytes(trun[tp..tp + 4].try_into().unwrap());
                                tp += 4;
                                fl
                            } else if s_idx == 0 {
                                first_sample_flags.unwrap_or(def_flags)
                            } else {
                                def_flags
                            };
                            let ctts_offset = if (trun_flags & 0x00_0800) != 0 {
                                let raw_ct = if trun_version == 0 {
                                    u32::from_be_bytes(trun[tp..tp + 4].try_into().unwrap()) as i32
                                } else {
                                    i32::from_be_bytes(trun[tp..tp + 4].try_into().unwrap())
                                };
                                tp += 4;
                                raw_ct
                            } else {
                                0
                            };

                            let Some(end) = data_pos.checked_add(size).filter(|&e| e <= frag.len())
                            else {
                                return Err(AppError::Validation(
                                    "CMAF trun sample range exceeds fragment buffer".to_owned(),
                                ));
                            };
                            let is_sync =
                                init.handler == TrackHandler::Audio || (flags & 0x0001_0000) == 0;
                            out_samples.push(MuxSample {
                                duration: duration.max(1),
                                ctts_offset,
                                is_sync,
                                data: frag[data_pos..end].to_vec(),
                            });
                            total_samples += 1;
                            data_pos = end;
                        }
                    }
                }
            }
            cursor = box_end;
        }
    }

    let mut mux_tracks = Vec::new();
    for init in track_inits {
        let samples = samples_by_track.remove(&init.track_id).unwrap_or_default();
        if !samples.is_empty() {
            mux_tracks.push(MuxTrack {
                handler: init.handler,
                timescale: init.timescale,
                width: init.width,
                height: init.height,
                initial_delay_ms: 0,
                stsd_entry: init.stsd_entry,
                samples,
            });
        }
    }
    if !mux_tracks.iter().any(|t| t.handler == TrackHandler::Video) {
        return Err(AppError::Validation(
            "CMAF stream produced zero video samples".to_owned(),
        ));
    }
    Ok(mux_tracks)
}

fn read_box_header(buf: &[u8]) -> Option<([u8; 4], usize, usize)> {
    if buf.len() < 8 {
        return None;
    }
    let size32 = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let box_type = [buf[4], buf[5], buf[6], buf[7]];
    let (total_len, header_len) = match size32 {
        0 => (buf.len(), 8),
        1 => {
            if buf.len() < 16 {
                return None;
            }
            let size64 = u64::from_be_bytes(buf[8..16].try_into().ok()?);
            let total = usize::try_from(size64).ok()?;
            (total, 16)
        }
        n => (n, 8),
    };
    if total_len < header_len || total_len > buf.len() {
        return None;
    }
    Some((box_type, total_len, header_len))
}

fn iter_mp4_boxes(mut buf: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    while let Some((box_type, total_len, header_len)) = read_box_header(buf) {
        out.push((box_type, &buf[header_len..total_len]));
        buf = &buf[total_len..];
    }
    out
}

fn find_child_box<'a>(buf: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    iter_mp4_boxes(buf)
        .into_iter()
        .find(|(t, _)| t == target)
        .map(|(_, payload)| payload)
}

fn first_raw_mp4_box(buf: &[u8]) -> Option<&[u8]> {
    let (_, total_len, _) = read_box_header(buf)?;
    Some(&buf[..total_len])
}

fn parse_tkhd_id_and_dims(payload: &[u8]) -> Option<(u32, u32, u32)> {
    if payload.len() < 84 {
        return None;
    }
    let version = payload[0];
    let (id_off, dim_off) = if version == 1 {
        (20usize, 88usize)
    } else {
        (12usize, 76usize)
    };
    if payload.len() < dim_off + 8 {
        return None;
    }
    let track_id = u32::from_be_bytes(payload[id_off..id_off + 4].try_into().ok()?);
    let w_fixed = u32::from_be_bytes(payload[dim_off..dim_off + 4].try_into().ok()?);
    let h_fixed = u32::from_be_bytes(payload[dim_off + 4..dim_off + 8].try_into().ok()?);
    Some((track_id, w_fixed >> 16, h_fixed >> 16))
}

fn parse_mdhd_timescale(payload: &[u8]) -> Option<u32> {
    if payload.len() < 16 {
        return None;
    }
    let off = if payload[0] == 1 { 20usize } else { 12usize };
    if payload.len() < off + 4 {
        return None;
    }
    Some(u32::from_be_bytes(payload[off..off + 4].try_into().ok()?))
}

// ============================================================================
// Faststart ISO-BMFF (`.mp4`) Interleaved Muxer
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackHandler {
    Video,
    Audio,
}

#[derive(Debug, Clone)]
struct MuxSample {
    duration: u32,
    ctts_offset: i32,
    is_sync: bool,
    data: Vec<u8>,
}

#[derive(Debug, Clone)]
struct MuxTrack {
    handler: TrackHandler,
    timescale: u32,
    width: u32,
    height: u32,
    initial_delay_ms: u64,
    stsd_entry: Vec<u8>,
    samples: Vec<MuxSample>,
}

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn mp4_full_box(fourcc: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + body.len());
    payload.push(version);
    payload.push(((flags >> 16) & 0xFF) as u8);
    payload.push(((flags >> 8) & 0xFF) as u8);
    payload.push((flags & 0xFF) as u8);
    payload.extend_from_slice(body);
    mp4_box(fourcc, &payload)
}

fn build_avc1_stsd_entry(
    width: u32,
    height: u32,
    sps_list: &[Vec<u8>],
    pps_list: &[Vec<u8>],
) -> AppResult<Vec<u8>> {
    let first_sps = sps_list
        .first()
        .filter(|s| s.len() >= 4)
        .ok_or_else(|| AppError::Validation("H.264 SPS is too short".to_owned()))?;

    let mut avcc = vec![
        1,                                     // configurationVersion
        first_sps[1],                          // AVCProfileIndication
        first_sps[2],                          // profile_compatibility
        first_sps[3],                          // AVCLevelIndication
        0xFF,                                  // 6 reserved 1-bits + lengthSizeMinusOne = 3
        0xE0 | (sps_list.len().min(31) as u8), // numOfSequenceParameterSets
    ];
    for sps in sps_list.iter().take(31) {
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(sps);
    }
    avcc.push(pps_list.len().min(255) as u8);
    for pps in pps_list.iter().take(255) {
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(pps);
    }
    let avcc_box = mp4_box(b"avcC", &avcc);

    let mut avc1 = Vec::with_capacity(78 + avcc_box.len());
    avc1.extend_from_slice(&[0u8; 6]); // reserved
    avc1.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    avc1.extend_from_slice(&(width as u16).to_be_bytes());
    avc1.extend_from_slice(&(height as u16).to_be_bytes());
    avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    avc1.extend_from_slice(&0u32.to_be_bytes()); // reserved
    avc1.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1.extend_from_slice(&[0u8; 32]); // compressorname
    avc1.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
    avc1.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1
    avc1.extend_from_slice(&avcc_box);

    Ok(mp4_box(b"avc1", &avc1))
}

fn build_mp4a_stsd_entry(sample_rate: u32, channels: u16, asc: &[u8; 2]) -> Vec<u8> {
    // ISO 14496-1 ES_Descriptor wrapping DecoderConfigDescriptor + AudioSpecificConfig
    let mut dec_spec = vec![0x05, 0x02, asc[0], asc[1]];
    let mut dec_cfg = vec![
        0x04,
        (13 + dec_spec.len()) as u8,
        0x40, // MPEG-4 Audio (AAC)
        0x15, // AudioStream (5 << 2 | 1)
        0x00,
        0x00,
        0x00, // bufferSizeDB
        0x00,
        0x01,
        0xF4,
        0x00, // maxBitrate (128 kbps hint)
        0x00,
        0x01,
        0xF4,
        0x00, // avgBitrate
    ];
    dec_cfg.append(&mut dec_spec);
    let sl_cfg = [0x06u8, 0x01, 0x02];
    let mut es_desc = vec![
        0x03,
        (3 + dec_cfg.len() + sl_cfg.len()) as u8,
        0x00,
        0x02, // ES_ID
        0x00, // flags
    ];
    es_desc.extend_from_slice(&dec_cfg);
    es_desc.extend_from_slice(&sl_cfg);
    let esds_box = mp4_full_box(b"esds", 0, 0, &es_desc);

    let mut mp4a = Vec::with_capacity(28 + esds_box.len());
    mp4a.extend_from_slice(&[0u8; 6]); // reserved
    mp4a.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    mp4a.extend_from_slice(&[0u8; 8]); // reserved
    mp4a.extend_from_slice(&channels.to_be_bytes());
    mp4a.extend_from_slice(&16u16.to_be_bytes()); // sampleSize = 16 bits
    mp4a.extend_from_slice(&[0u8; 4]); // pre_defined + reserved
    mp4a.extend_from_slice(&(sample_rate.min(0xFFFF) << 16).to_be_bytes());
    mp4a.extend_from_slice(&esds_box);

    mp4_box(b"mp4a", &mp4a)
}

/// Build an interleaved Faststart MP4 (`ftyp` + `moov` + `mdat`) with ~1s chunks per track so
/// Telegram clients can stream immediately from the start of the file.
fn write_faststart_mp4(tracks: &[MuxTrack]) -> AppResult<Vec<u8>> {
    if tracks.is_empty() {
        return Err(AppError::Validation(
            "cannot mux MP4 with zero tracks".to_owned(),
        ));
    }

    // 1. Interleave samples into ~1-second chunks across tracks and record per-track chunk plans.
    let mut mdat_payload: Vec<u8> = Vec::new();
    let mut track_chunks: Vec<Vec<(usize, u32)>> = vec![Vec::new(); tracks.len()];
    let mut cursors = vec![0usize; tracks.len()];
    let mut track_time_ms = vec![0u64; tracks.len()];

    loop {
        // Pick the unfinished track with the earliest current timestamp (ms).
        let next_t = (0..tracks.len())
            .filter(|&ti| cursors[ti] < tracks[ti].samples.len())
            .min_by_key(|&ti| track_time_ms[ti]);
        let Some(ti) = next_t else {
            break;
        };

        let track = &tracks[ti];
        let chunk_rel_offset = mdat_payload.len();
        let target_ticks = track.timescale.max(1) as u64; // ~1 second per interleaved chunk
        let mut chunk_ticks = 0u64;
        let mut chunk_samples = 0u32;

        while cursors[ti] < track.samples.len()
            && (chunk_samples == 0 || chunk_ticks < target_ticks)
        {
            let sample = &track.samples[cursors[ti]];
            mdat_payload.extend_from_slice(&sample.data);
            chunk_ticks = chunk_ticks.saturating_add(sample.duration as u64);
            chunk_samples += 1;
            cursors[ti] += 1;
        }

        track_time_ms[ti] =
            track_time_ms[ti].saturating_add((chunk_ticks * 1000) / track.timescale.max(1) as u64);
        track_chunks[ti].push((chunk_rel_offset, chunk_samples));
    }

    // 2. Build `ftyp`.
    let mut ftyp_payload = Vec::with_capacity(24);
    ftyp_payload.extend_from_slice(b"isom");
    ftyp_payload.extend_from_slice(&512u32.to_be_bytes());
    ftyp_payload.extend_from_slice(b"isom");
    ftyp_payload.extend_from_slice(b"iso2");
    ftyp_payload.extend_from_slice(b"avc1");
    ftyp_payload.extend_from_slice(b"mp41");
    let ftyp = mp4_box(b"ftyp", &ftyp_payload);

    // 3. Two-pass `moov` assembly: pass 1 computes exact `moov` byte length so pass 2 writes
    //    exact `stco` absolute file offsets into `mdat`!
    let moov_pass1 = build_moov_box(tracks, &track_chunks, 0);
    let mdat_data_offset = ftyp
        .len()
        .checked_add(moov_pass1.len())
        .and_then(|v| v.checked_add(8))
        .ok_or_else(|| AppError::Validation("MP4 file offset overflow".to_owned()))?;
    if mdat_data_offset + mdat_payload.len() > u32::MAX as usize {
        return Err(AppError::Validation(
            "remuxed MP4 exceeds 4 GiB 32-bit stco limit".to_owned(),
        ));
    }
    let moov_final = build_moov_box(tracks, &track_chunks, mdat_data_offset as u32);
    debug_assert_eq!(moov_pass1.len(), moov_final.len());

    let mut out = Vec::with_capacity(ftyp.len() + moov_final.len() + 8 + mdat_payload.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov_final);
    out.extend_from_slice(&((8 + mdat_payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(b"mdat");
    out.extend_from_slice(&mdat_payload);
    Ok(out)
}

fn build_moov_box(
    tracks: &[MuxTrack],
    track_chunks: &[Vec<(usize, u32)>],
    mdat_data_offset: u32,
) -> Vec<u8> {
    const MOVIE_TIMESCALE: u32 = 1000;

    let movie_duration_ms: u32 = tracks
        .iter()
        .map(|t| {
            let total_ticks: u64 = t.samples.iter().map(|s| s.duration as u64).sum();
            let dur_ms = (total_ticks * u64::from(MOVIE_TIMESCALE)) / u64::from(t.timescale.max(1));
            dur_ms.saturating_add(t.initial_delay_ms)
        })
        .max()
        .unwrap_or(0)
        .min(u64::from(u32::MAX)) as u32;

    // `mvhd` v0
    let mut mvhd = Vec::with_capacity(96);
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    mvhd.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
    mvhd.extend_from_slice(&movie_duration_ms.to_be_bytes());
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd.extend_from_slice(&[0u8; 10]); // reserved
    // Identity 3x3 matrix
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        mvhd.extend_from_slice(&v.to_be_bytes());
    }
    mvhd.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd.extend_from_slice(&((tracks.len() as u32) + 1).to_be_bytes()); // next_track_ID
    let mvhd_box = mp4_full_box(b"mvhd", 0, 0, &mvhd);

    let mut moov_children = mvhd_box;
    for (idx, track) in tracks.iter().enumerate() {
        let trak_box = build_trak_box(
            (idx as u32) + 1,
            MOVIE_TIMESCALE,
            track,
            &track_chunks[idx],
            mdat_data_offset,
        );
        moov_children.extend_from_slice(&trak_box);
    }

    mp4_box(b"moov", &moov_children)
}

fn build_trak_box(
    track_id: u32,
    movie_timescale: u32,
    track: &MuxTrack,
    chunks: &[(usize, u32)],
    mdat_data_offset: u32,
) -> Vec<u8> {
    let total_ticks: u64 = track.samples.iter().map(|s| s.duration as u64).sum();
    let track_dur_media = total_ticks.min(u64::from(u32::MAX)) as u32;
    let track_dur_movie = ((total_ticks * u64::from(movie_timescale))
        / u64::from(track.timescale.max(1)))
    .min(u64::from(u32::MAX)) as u32;

    // `tkhd` v0 (flags = 0x03: enabled + in_movie)
    let mut tkhd = Vec::with_capacity(80);
    tkhd.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    tkhd.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    tkhd.extend_from_slice(&track_id.to_be_bytes());
    tkhd.extend_from_slice(&0u32.to_be_bytes()); // reserved
    tkhd.extend_from_slice(
        &track_dur_movie
            .saturating_add(track.initial_delay_ms as u32)
            .to_be_bytes(),
    );
    tkhd.extend_from_slice(&[0u8; 8]); // reserved
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // layer
    let alt_group: u16 = if track.handler == TrackHandler::Audio {
        1
    } else {
        0
    };
    tkhd.extend_from_slice(&alt_group.to_be_bytes());
    let vol: u16 = if track.handler == TrackHandler::Audio {
        0x0100
    } else {
        0
    };
    tkhd.extend_from_slice(&vol.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        tkhd.extend_from_slice(&v.to_be_bytes());
    }
    tkhd.extend_from_slice(&((track.width.min(0xFFFF)) << 16).to_be_bytes());
    tkhd.extend_from_slice(&((track.height.min(0xFFFF)) << 16).to_be_bytes());
    let tkhd_box = mp4_full_box(b"tkhd", 0, 0x03, &tkhd);

    // Optional `edts/elst` for initial A/V sync delay > 10ms
    let edts_box = if track.initial_delay_ms >= 10 {
        let mut elst = Vec::with_capacity(28);
        elst.extend_from_slice(&2u32.to_be_bytes()); // 2 entries: empty delay + full media
        // Entry 1: empty edit
        elst.extend_from_slice(&(track.initial_delay_ms as u32).to_be_bytes());
        elst.extend_from_slice(&(-1i32).to_be_bytes());
        elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        // Entry 2: media segment
        elst.extend_from_slice(&track_dur_movie.to_be_bytes());
        elst.extend_from_slice(&0i32.to_be_bytes());
        elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        Some(mp4_box(b"edts", &mp4_full_box(b"elst", 0, 0, &elst)))
    } else {
        None
    };

    // `mdhd` v0
    let mut mdhd = Vec::with_capacity(20);
    mdhd.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    mdhd.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    mdhd.extend_from_slice(&track.timescale.to_be_bytes());
    mdhd.extend_from_slice(&track_dur_media.to_be_bytes());
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes()); // language = "und"
    mdhd.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    let mdhd_box = mp4_full_box(b"mdhd", 0, 0, &mdhd);

    // `hdlr`
    let (hdlr_type, hdlr_name): (&[u8; 4], &[u8]) = match track.handler {
        TrackHandler::Video => (b"vide", b"VideoHandler\0"),
        TrackHandler::Audio => (b"soun", b"SoundHandler\0"),
    };
    let mut hdlr = Vec::with_capacity(20 + hdlr_name.len());
    hdlr.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    hdlr.extend_from_slice(hdlr_type);
    hdlr.extend_from_slice(&[0u8; 12]); // reserved
    hdlr.extend_from_slice(hdlr_name);
    let hdlr_box = mp4_full_box(b"hdlr", 0, 0, &hdlr);

    // `vmhd` / `smhd`
    let media_hdr_box = match track.handler {
        TrackHandler::Video => mp4_full_box(b"vmhd", 0, 1, &[0u8; 8]),
        TrackHandler::Audio => mp4_full_box(b"smhd", 0, 0, &[0u8; 4]),
    };

    // `dinf` -> `dref` -> `url ` (self-contained flag = 1)
    let url_box = mp4_full_box(b"url ", 0, 1, &[]);
    let mut dref = Vec::with_capacity(4 + url_box.len());
    dref.extend_from_slice(&1u32.to_be_bytes());
    dref.extend_from_slice(&url_box);
    let dinf_box = mp4_box(b"dinf", &mp4_full_box(b"dref", 0, 0, &dref));

    // `stsd`
    let mut stsd = Vec::with_capacity(4 + track.stsd_entry.len());
    stsd.extend_from_slice(&1u32.to_be_bytes());
    stsd.extend_from_slice(&track.stsd_entry);
    let stsd_box = mp4_full_box(b"stsd", 0, 0, &stsd);

    // `stts` (run-length encoded sample durations)
    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
    for s in &track.samples {
        if let Some(last) = stts_runs.last_mut()
            && last.1 == s.duration
        {
            last.0 += 1;
        } else {
            stts_runs.push((1, s.duration));
        }
    }
    let mut stts = Vec::with_capacity(4 + stts_runs.len() * 8);
    stts.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
    for (cnt, delta) in stts_runs {
        stts.extend_from_slice(&cnt.to_be_bytes());
        stts.extend_from_slice(&delta.to_be_bytes());
    }
    let stts_box = mp4_full_box(b"stts", 0, 0, &stts);

    // Optional `ctts` (composition time offsets for B-frames)
    let has_ctts = track.samples.iter().any(|s| s.ctts_offset != 0);
    let ctts_box = if has_ctts {
        let use_v1 = track.samples.iter().any(|s| s.ctts_offset < 0);
        let mut runs: Vec<(u32, i32)> = Vec::new();
        for s in &track.samples {
            if let Some(last) = runs.last_mut()
                && last.1 == s.ctts_offset
            {
                last.0 += 1;
            } else {
                runs.push((1, s.ctts_offset));
            }
        }
        let mut ctts = Vec::with_capacity(4 + runs.len() * 8);
        ctts.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for (cnt, off) in runs {
            ctts.extend_from_slice(&cnt.to_be_bytes());
            if use_v1 {
                ctts.extend_from_slice(&off.to_be_bytes());
            } else {
                ctts.extend_from_slice(&(off as u32).to_be_bytes());
            }
        }
        Some(mp4_full_box(b"ctts", u8::from(use_v1), 0, &ctts))
    } else {
        None
    };

    // Optional `stss` (video keyframes)
    let stss_box = if track.handler == TrackHandler::Video {
        let syncs: Vec<u32> = track
            .samples
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_sync)
            .map(|(i, _)| (i as u32) + 1)
            .collect();
        if !syncs.is_empty() && syncs.len() < track.samples.len() {
            let mut stss = Vec::with_capacity(4 + syncs.len() * 4);
            stss.extend_from_slice(&(syncs.len() as u32).to_be_bytes());
            for idx in syncs {
                stss.extend_from_slice(&idx.to_be_bytes());
            }
            Some(mp4_full_box(b"stss", 0, 0, &stss))
        } else {
            None
        }
    } else {
        None
    };

    // `stsc` (run-length encoded chunks -> samples_per_chunk)
    let mut stsc_runs: Vec<(u32, u32)> = Vec::new();
    for (ci, &(_, spc)) in chunks.iter().enumerate() {
        let first_chunk = (ci as u32) + 1;
        if stsc_runs
            .last()
            .is_none_or(|&(_, prev_spc)| prev_spc != spc)
        {
            stsc_runs.push((first_chunk, spc));
        }
    }
    let mut stsc = Vec::with_capacity(4 + stsc_runs.len() * 12);
    stsc.extend_from_slice(&(stsc_runs.len() as u32).to_be_bytes());
    for (first_chunk, spc) in stsc_runs {
        stsc.extend_from_slice(&first_chunk.to_be_bytes());
        stsc.extend_from_slice(&spc.to_be_bytes());
        stsc.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    }
    let stsc_box = mp4_full_box(b"stsc", 0, 0, &stsc);

    // `stsz`
    let mut stsz = Vec::with_capacity(8 + track.samples.len() * 4);
    stsz.extend_from_slice(&0u32.to_be_bytes()); // variable sample size
    stsz.extend_from_slice(&(track.samples.len() as u32).to_be_bytes());
    for s in &track.samples {
        stsz.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
    }
    let stsz_box = mp4_full_box(b"stsz", 0, 0, &stsz);

    // `stco`
    let mut stco = Vec::with_capacity(4 + chunks.len() * 4);
    stco.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
    for &(rel_off, _) in chunks {
        let abs_off = mdat_data_offset.saturating_add(rel_off as u32);
        stco.extend_from_slice(&abs_off.to_be_bytes());
    }
    let stco_box = mp4_full_box(b"stco", 0, 0, &stco);

    let mut stbl_children = Vec::new();
    stbl_children.extend_from_slice(&stsd_box);
    stbl_children.extend_from_slice(&stts_box);
    if let Some(ctts) = ctts_box {
        stbl_children.extend_from_slice(&ctts);
    }
    if let Some(stss) = stss_box {
        stbl_children.extend_from_slice(&stss);
    }
    stbl_children.extend_from_slice(&stsc_box);
    stbl_children.extend_from_slice(&stsz_box);
    stbl_children.extend_from_slice(&stco_box);
    let stbl_box = mp4_box(b"stbl", &stbl_children);

    let mut minf_children = Vec::new();
    minf_children.extend_from_slice(&media_hdr_box);
    minf_children.extend_from_slice(&dinf_box);
    minf_children.extend_from_slice(&stbl_box);
    let minf_box = mp4_box(b"minf", &minf_children);

    let mut mdia_children = Vec::new();
    mdia_children.extend_from_slice(&mdhd_box);
    mdia_children.extend_from_slice(&hdlr_box);
    mdia_children.extend_from_slice(&minf_box);
    let mdia_box = mp4_box(b"mdia", &mdia_children);

    let mut trak_children = Vec::new();
    trak_children.extend_from_slice(&tkhd_box);
    if let Some(edts) = edts_box {
        trak_children.extend_from_slice(&edts);
    }
    trak_children.extend_from_slice(&mdia_box);

    mp4_box(b"trak", &trak_children)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bluesky_master_and_media_playlists() {
        let master_url = Url::parse("https://video.bsky.app/watch/did/cid/playlist.m3u8").unwrap();
        let master_txt = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-STREAM-INF:PROGRAM-ID=0,BANDWIDTH=1031085,AVERAGE-BANDWIDTH=1014747,CODECS=\"avc1.4d401e,mp4a.40.2\",RESOLUTION=642x360
360p/video.m3u8?session_id=abc
#EXT-X-STREAM-INF:PROGRAM-ID=0,BANDWIDTH=3575159,AVERAGE-BANDWIDTH=3513671,CODECS=\"avc1.4d4020,mp4a.40.2\",RESOLUTION=1284x720
720p/video.m3u8?session_id=abc
";
        let parsed = parse_m3u8(master_txt, &master_url).unwrap();
        let ParsedPlaylist::Master(master) = parsed else {
            panic!("expected master playlist");
        };
        let ranked = rank_master_variants(&master);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].resolution, Some((1284, 720)));
        assert_eq!(
            ranked[0].uri.as_str(),
            "https://video.bsky.app/watch/did/cid/720p/video.m3u8?session_id=abc"
        );
        assert_eq!(ranked[1].resolution, Some((642, 360)));

        let media_txt = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-TARGETDURATION:6
#EXTINF:6.000,
video0.ts?session_id=&dur=6.000000
#EXTINF:5.633,
video1.ts?session_id=&dur=5.633333
#EXT-X-ENDLIST
";
        let parsed_media = parse_m3u8(media_txt, &ranked[0].uri).unwrap();
        let ParsedPlaylist::Media(pl) = parsed_media else {
            panic!("expected media playlist");
        };
        assert_eq!(pl.segments.len(), 2);
        assert!((pl.total_duration_secs - 11.633).abs() < 0.01);
        assert_eq!(
            pl.segments[0].uri.as_str(),
            "https://video.bsky.app/watch/did/cid/720p/video0.ts?session_id=&dur=6.000000"
        );
    }

    #[test]
    fn rejects_live_and_encrypted_hls_playlists() {
        let url = Url::parse("https://cdn.example.com/live/index.m3u8").unwrap();
        let live = "#EXTM3U\n#EXTINF:4.0,\nseg0.ts\n";
        assert!(parse_m3u8(live, &url).is_err());

        let drm = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://cdn.example.com/k\"\n#EXTINF:4.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
        assert!(parse_m3u8(drm, &url).is_err());
    }

    #[test]
    fn remuxes_synthetic_mpegts_h264_and_aac_into_faststart_mp4() {
        // Minimal valid Baseline H.264 SPS (320x240) + PPS + IDR slice + ADTS AAC frame in MPEG-TS
        let sps: &[u8] = &[
            0x67, 0x42, 0xC0, 0x15, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x62, 0xE4, 0x80,
        ];
        let pps: &[u8] = &[0x68, 0xCB, 0x8C, 0xB2];
        let idr: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x33, 0xFF];
        let non_idr: &[u8] = &[0x41, 0x9A, 0x24, 0x6C, 0x41];

        let mut frame1_annexb = Vec::new();
        for nal in [sps, pps, idr] {
            frame1_annexb.extend_from_slice(&[0, 0, 0, 1]);
            frame1_annexb.extend_from_slice(nal);
        }
        let mut frame2_annexb = Vec::new();
        frame2_annexb.extend_from_slice(&[0, 0, 0, 1]);
        frame2_annexb.extend_from_slice(non_idr);

        // Minimal 11-byte ADTS AAC-LC 48kHz stereo frame (7-byte header + 4-byte payload)
        let adts_frame: [u8; 11] = [
            0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x7F, 0xFC, 0x21, 0x10, 0x04, 0x60,
        ];

        let mut ts = Vec::new();
        ts.extend_from_slice(&build_test_pat(0x0100));
        ts.extend_from_slice(&build_test_pmt(0x0100, 0x0101, 0x0102));
        ts.extend_from_slice(&build_test_pes_ts(0x0101, 0xE0, 90_000, &frame1_annexb));
        ts.extend_from_slice(&build_test_pes_ts(0x0101, 0xE0, 93_000, &frame2_annexb));
        ts.extend_from_slice(&build_test_pes_ts(0x0102, 0xC0, 90_000, &adts_frame));

        let mp4 = remux_mpegts_segments_to_mp4(&[Bytes::from(ts)], &[], None)
            .expect("synthetic TS remux must succeed");

        assert_eq!(&mp4[4..8], b"ftyp");
        let moov_pos = mp4.windows(4).position(|w| w == b"moov").unwrap();
        let mdat_pos = mp4.windows(4).position(|w| w == b"mdat").unwrap();
        assert!(moov_pos < mdat_pos, "moov must precede mdat for faststart");

        let meta = crate::channels::telegram::parse_mp4_metadata(&mp4);
        assert_eq!(meta.width, Some(320));
        assert_eq!(meta.height, Some(240));
    }

    #[test]
    fn defragments_synthetic_cmaf_fmp4_into_faststart_mp4() {
        // Build a synthetic CMAF init segment (`ftyp` + `moov` with `mvex/trex` + 1 video `trak`)
        // and 1 media fragment (`moof/mfhd/traf/tfhd/trun` + `mdat`), then verify defragmentation.
        let sps: &[u8] = &[
            0x67, 0x42, 0xC0, 0x15, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x62, 0xE4, 0x80,
        ];
        let pps: &[u8] = &[0x68, 0xCB, 0x8C, 0xB2];
        let avc1_entry = build_avc1_stsd_entry(640, 360, &[sps.to_vec()], &[pps.to_vec()]).unwrap();

        let init_track = MuxTrack {
            handler: TrackHandler::Video,
            timescale: 30_000,
            width: 640,
            height: 360,
            initial_delay_ms: 0,
            stsd_entry: avc1_entry,
            samples: Vec::new(),
        };
        let empty_moov = build_moov_box(&[init_track], &[Vec::new()], 0);
        // Append a `mvex` -> `trex` box inside `moov`
        let mut trex_body = Vec::new();
        trex_body.extend_from_slice(&1u32.to_be_bytes()); // track_id = 1
        trex_body.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
        trex_body.extend_from_slice(&1000u32.to_be_bytes()); // default_sample_duration
        trex_body.extend_from_slice(&6u32.to_be_bytes()); // default_sample_size
        trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
        let mvex = mp4_box(b"mvex", &mp4_full_box(b"trex", 0, 0, &trex_body));
        let mut moov_inner = empty_moov[8..].to_vec();
        moov_inner.extend_from_slice(&mvex);
        let init_mp4 = mp4_box(b"moov", &moov_inner);

        // Fragment: `moof` (`tfhd` track 1, default_base_is_moof=0x020000 + `trun` 2 samples) + `mdat`
        let sample_a = [0x00, 0x00, 0x00, 0x02, 0x65, 0x88];
        let sample_b = [0x00, 0x00, 0x00, 0x02, 0x41, 0x9A];
        let mut mdat_body = Vec::new();
        mdat_body.extend_from_slice(&sample_a);
        mdat_body.extend_from_slice(&sample_b);

        let tfhd = mp4_full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
        // Pass 1: compute moof size with placeholder data_offset = 0
        let build_moof = |data_offset: i32| {
            let mut trun_body = Vec::new();
            trun_body.extend_from_slice(&2u32.to_be_bytes()); // sample_count = 2
            trun_body.extend_from_slice(&data_offset.to_be_bytes());
            let trun = mp4_full_box(b"trun", 0, 0x000001, &trun_body);
            let mut traf_inner = tfhd.clone();
            traf_inner.extend_from_slice(&trun);
            mp4_box(b"moof", &mp4_box(b"traf", &traf_inner))
        };
        let moof_len = build_moof(0).len();
        let moof = build_moof((moof_len + 8) as i32);
        let mdat = mp4_box(b"mdat", &mdat_body);
        let mut frag = moof;
        frag.extend_from_slice(&mdat);

        let tracks = parse_cmaf_tracks(&init_mp4, &[Bytes::from(frag)], MAX_HLS_TOTAL_SAMPLES)
            .expect("CMAF defragment must succeed");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].samples.len(), 2);
        let out_mp4 = write_faststart_mp4(&tracks).expect("mux defragmented CMAF");
        let meta = crate::channels::telegram::parse_mp4_metadata(&out_mp4);
        assert_eq!(meta.width, Some(640));
        assert_eq!(meta.height, Some(360));
    }

    fn build_minimal_cmaf_init() -> Vec<u8> {
        let sps: &[u8] = &[
            0x67, 0x42, 0xC0, 0x15, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x62, 0xE4, 0x80,
        ];
        let pps: &[u8] = &[0x68, 0xCB, 0x8C, 0xB2];
        let avc1_entry = build_avc1_stsd_entry(640, 360, &[sps.to_vec()], &[pps.to_vec()]).unwrap();
        let init_track = MuxTrack {
            handler: TrackHandler::Video,
            timescale: 30_000,
            width: 640,
            height: 360,
            initial_delay_ms: 0,
            stsd_entry: avc1_entry,
            samples: Vec::new(),
        };
        let empty_moov = build_moov_box(&[init_track], &[Vec::new()], 0);
        let mut trex_body = Vec::new();
        trex_body.extend_from_slice(&1u32.to_be_bytes());
        trex_body.extend_from_slice(&1u32.to_be_bytes());
        trex_body.extend_from_slice(&1000u32.to_be_bytes());
        trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_size = 0
        trex_body.extend_from_slice(&0u32.to_be_bytes());
        let mvex = mp4_box(b"mvex", &mp4_full_box(b"trex", 0, 0, &trex_body));
        let mut moov_inner = empty_moov[8..].to_vec();
        moov_inner.extend_from_slice(&mvex);
        mp4_box(b"moov", &moov_inner)
    }

    #[test]
    fn rejects_malformed_cmaf_trun_huge_sample_count_without_oom() {
        let init_mp4 = build_minimal_cmaf_init();
        // 64-byte adversarial fragment: sample_count = u32::MAX, size = 0 (no 0x200 flag, def_size = 0).
        let tfhd = mp4_full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
        let trun = mp4_full_box(b"trun", 0, 0, &u32::MAX.to_be_bytes());
        let mut traf_inner = tfhd;
        traf_inner.extend_from_slice(&trun);
        let frag = mp4_box(b"moof", &mp4_box(b"traf", &traf_inner));
        assert!(frag.len() <= 80, "adversarial payload must stay tiny");

        let err = parse_cmaf_tracks(&init_mp4, &[Bytes::from(frag)], MAX_HLS_TOTAL_SAMPLES)
            .expect_err("huge trun sample_count must fail fast without allocating");
        assert!(
            err.to_string().contains("sample_count") || err.to_string().contains("sample cap"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_malformed_cmaf_base_data_offset_wrap_without_panic() {
        let init_mp4 = build_minimal_cmaf_init();
        // Adversarial fragment with base_data_offset = u64::MAX - 10 and default_sample_size = 20:
        // must fail cleanly with Err rather than wrapping `data_pos + size` in release builds.
        let mut tfhd_body = Vec::new();
        tfhd_body.extend_from_slice(&1u32.to_be_bytes()); // track_id = 1
        tfhd_body.extend_from_slice(&(u64::MAX - 10).to_be_bytes()); // base_data_offset
        tfhd_body.extend_from_slice(&20u32.to_be_bytes()); // default_sample_size
        let tfhd = mp4_full_box(b"tfhd", 0, 0x00_0001 | 0x00_0010, &tfhd_body);
        let trun = mp4_full_box(b"trun", 0, 0, &1u32.to_be_bytes());
        let mut traf_inner = tfhd;
        traf_inner.extend_from_slice(&trun);
        let mut frag = mp4_box(b"moof", &mp4_box(b"traf", &traf_inner));
        frag.extend_from_slice(&mp4_box(b"mdat", &[0u8; 32]));

        let err = parse_cmaf_tracks(&init_mp4, &[Bytes::from(frag)], MAX_HLS_TOTAL_SAMPLES)
            .expect_err("huge base_data_offset must return Err instead of wrapping/panicking");
        assert!(
            err.to_string().contains("base_data_offset"),
            "unexpected error: {err}"
        );

        // Also test negative `data_offset` underflow and positive `data_offset` overflow.
        let tfhd2 = mp4_full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
        let mut trun_neg = Vec::new();
        trun_neg.extend_from_slice(&1u32.to_be_bytes());
        trun_neg.extend_from_slice(&(-100i32).to_be_bytes());
        let trun2 = mp4_full_box(b"trun", 0, 0x00_0001, &trun_neg);
        let mut traf2 = tfhd2;
        traf2.extend_from_slice(&trun2);
        let frag2 = mp4_box(b"moof", &mp4_box(b"traf", &traf2));
        assert!(
            parse_cmaf_tracks(&init_mp4, &[Bytes::from(frag2)], MAX_HLS_TOTAL_SAMPLES).is_err()
        );
    }

    #[test]
    fn rejects_empty_adts_frame_flood_exceeding_sample_cap() {
        // 7-byte empty ADTS AAC-LC 48kHz stereo frame (`frame_len == 7 == hdr_len`).
        let empty_adts: [u8; 7] = [0xFF, 0xF1, 0x4C, 0x80, 0x00, 0xFF, 0xFC];
        let mut flood = Vec::with_capacity(7 * 65);
        for _ in 0..65 {
            flood.extend_from_slice(&empty_adts);
        }
        let err = parse_adts_aac_stream(&flood, 64)
            .expect_err("ADTS flood exceeding max_frames cap must return Err");
        assert!(
            err.to_string().contains("sample cap"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_or_bounds_malformed_h264_sps_dimensions_without_overflow() {
        // Craft High-profile SPS (`profile_idc = 100`) with extreme exp-Golomb values
        // (`leading_zeros = 31` -> `u32::MAX`) that previously overflowed `(mbs + 1) * 16` and `read_se`.
        let mut huge_sps = vec![0x67, 100, 0x00, 0x28];
        // Write a sequence of 31 zero bits + 1 + 31 one bits (exp-Golomb max) repeatedly.
        huge_sps.extend_from_slice(&[
            0x00, 0x00, 0x00, 0x01, 0xFF, 0xFF, 0xFF, 0xFE, 0x00, 0x00, 0x00, 0x01, 0xFF, 0xFF,
            0xFF, 0xFE, 0x00, 0x00, 0x00, 0x01, 0xFF, 0xFF, 0xFF, 0xFE,
        ]);
        if let Some((w, h)) = parse_h264_sps_dimensions(&huge_sps) {
            assert!((1..=MAX_VIDEO_DIMENSION).contains(&w));
            assert!((1..=MAX_VIDEO_DIMENSION).contains(&h));
        }

        // Baseline SPS (`profile_idc = 66`) with pic_width_in_mbs_minus1 = 5000 (80,016 px > 16,384).
        // sps_id=0 (1), log2_max_frame_num=0 (1), poc_type=0 (1), log2_max_poc=0 (1),
        // max_num_ref=0 (1), gaps=0 (0), width_mbs_m1=5000 (000000000000 1 001110001001 = 25 bits)...
        // Build via bit packer so test is deterministic and readable.
        let mut bits: Vec<u8> = Vec::new();
        let push_ue = |bits: &mut Vec<u8>, v: u32| {
            let code = u64::from(v) + 1;
            let len = 64 - code.leading_zeros() as usize;
            for _ in 0..(len - 1) {
                bits.push(0);
            }
            for shift in (0..len).rev() {
                bits.push(((code >> shift) & 1) as u8);
            }
        };
        push_ue(&mut bits, 0); // sps_id
        push_ue(&mut bits, 0); // log2_max_frame_num_minus4
        push_ue(&mut bits, 0); // pic_order_cnt_type
        push_ue(&mut bits, 0); // log2_max_pic_order_cnt_lsb_minus4
        push_ue(&mut bits, 1); // max_num_ref_frames
        bits.push(0); // gaps_in_frame_num
        push_ue(&mut bits, 5000); // pic_width_in_mbs_minus1 -> 80,016px (> MAX_VIDEO_DIMENSION)
        push_ue(&mut bits, 44); // pic_height_in_map_units_minus1 -> 720px
        bits.push(1); // frame_mbs_only_flag
        bits.push(1); // direct_8x8_inference
        bits.push(0); // frame_cropping_flag

        let mut oversize_sps = vec![0x67, 0x42, 0xC0, 0x1E];
        for chunk in bits.chunks(8) {
            let mut b = 0u8;
            for (i, &bit) in chunk.iter().enumerate() {
                b |= bit << (7 - i);
            }
            oversize_sps.push(b);
        }
        assert_eq!(
            parse_h264_sps_dimensions(&oversize_sps),
            None,
            "oversized SPS width (>16384) must be rejected instead of truncating to u16"
        );
    }

    #[tokio::test]
    #[ignore = "requires live network access to video.bsky.app"]
    async fn live_bluesky_hls_smoke() {
        let fetcher = crate::channels::telegram::DefaultMediaStreamFetcher::new()
            .with_allow_private_for_tests(true);
        let url = "https://video.bsky.app/watch/did%3Aplc%3Aw7xh2b3bg33q44qf3lazrjft/bafkreig2nfiwrrycwclwdp4roitzpnd5cnzuywv32au7tipphhothzsrhu/playlist.m3u8";
        let remuxed = fetch_and_remux_hls_to_mp4(
            &fetcher,
            url,
            crate::channels::telegram::MAX_MEDIA_BYTES,
            false,
        )
        .await
        .expect("live Bluesky HLS remux must succeed");

        println!(
            "Remuxed {} bytes, meta={:?}, variant_res={:?}",
            remuxed.mp4_bytes.len(),
            remuxed.video_meta,
            remuxed.variant_resolution
        );
        assert_eq!(&remuxed.mp4_bytes[4..8], b"ftyp");
        assert!(remuxed.video_meta.width.is_some());
        assert!(remuxed.video_meta.height.is_some());
        assert!(remuxed.video_meta.duration_secs.unwrap_or(0) >= 10);

        if let Ok(out_path) = std::env::var("BSKY_SMOKE_OUT") {
            if let Some(parent) = std::path::Path::new(&out_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&out_path, &remuxed.mp4_bytes).expect("write smoke mp4");
        }
    }

    fn build_test_pat(pmt_pid: u16) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40; // PUSI=1, PID=0
        pkt[2] = 0x00;
        pkt[3] = 0x10; // payload only
        pkt[4] = 0x00; // pointer_field
        let sec = [
            0x00,
            0xB0,
            0x0D,
            0x00,
            0x01,
            0xC1,
            0x00,
            0x00,
            0x00,
            0x01,
            0xE0 | ((pmt_pid >> 8) as u8 & 0x1F),
            (pmt_pid & 0xFF) as u8,
            0,
            0,
            0,
            0, // CRC placeholder
        ];
        pkt[5..5 + sec.len()].copy_from_slice(&sec);
        pkt
    }

    fn build_test_pmt(pmt_pid: u16, vid_pid: u16, aud_pid: u16) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40 | ((pmt_pid >> 8) as u8 & 0x1F);
        pkt[2] = (pmt_pid & 0xFF) as u8;
        pkt[3] = 0x10;
        pkt[4] = 0x00;
        let sec = [
            0x02,
            0xB0,
            0x17,
            0x00,
            0x01,
            0xC1,
            0x00,
            0x00,
            0xE1,
            0x01,
            0xF0,
            0x00,
            // Video H.264 (0x1B)
            0x1B,
            0xE0 | ((vid_pid >> 8) as u8 & 0x1F),
            (vid_pid & 0xFF) as u8,
            0xF0,
            0x00,
            // Audio ADTS AAC (0x0F)
            0x0F,
            0xE0 | ((aud_pid >> 8) as u8 & 0x1F),
            (aud_pid & 0xFF) as u8,
            0xF0,
            0x00,
            0,
            0,
            0,
            0,
        ];
        pkt[5..5 + sec.len()].copy_from_slice(&sec);
        pkt
    }

    fn build_test_pes_ts(pid: u16, stream_id: u8, pts: u64, payload: &[u8]) -> [u8; 188] {
        let mut pes = Vec::new();
        pes.extend_from_slice(&[0x00, 0x00, 0x01, stream_id]);
        pes.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
        pes.push(0x80);
        pes.push(0x80); // PTS only
        pes.push(5); // header data len
        pes.push(0x21 | (((pts >> 30) as u8 & 0x07) << 1));
        pes.push(((pts >> 22) & 0xFF) as u8);
        pes.push(0x01 | (((pts >> 15) as u8 & 0x7F) << 1));
        pes.push(((pts >> 7) & 0xFF) as u8);
        pes.push(0x01 | ((pts as u8 & 0x7F) << 1));
        pes.extend_from_slice(payload);

        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        let pad = 184usize.saturating_sub(pes.len());
        if pad > 0 {
            pkt[3] = 0x30; // adaptation + payload
            pkt[4] = (pad - 1) as u8;
            if pad >= 2 {
                pkt[5] = 0x00;
            }
            pkt[4 + pad..4 + pad + pes.len()].copy_from_slice(&pes);
        } else {
            pkt[3] = 0x10;
            pkt[4..4 + pes.len()].copy_from_slice(&pes);
        }
        pkt
    }

    struct MockHlsFetcher {
        responses: HashMap<String, Bytes>,
        requested_urls: std::sync::Mutex<Vec<String>>,
    }

    impl MockHlsFetcher {
        fn new(entries: impl IntoIterator<Item = (&'static str, Bytes)>) -> Self {
            Self {
                responses: entries
                    .into_iter()
                    .map(|(url, bytes)| (url.to_owned(), bytes))
                    .collect(),
                requested_urls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn requested_urls(&self) -> Vec<String> {
            self.requested_urls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl MediaStreamFetcher for MockHlsFetcher {
        async fn fetch_media(
            &self,
            url: &str,
            max_bytes: usize,
            _use_proxy: bool,
        ) -> AppResult<crate::channels::telegram::FetchedMedia> {
            self.requested_urls.lock().unwrap().push(url.to_owned());
            let Some(bytes) = self.responses.get(url) else {
                return Err(AppError::Validation(format!("unexpected mock URL: {url}")));
            };
            if bytes.len() > max_bytes {
                return Err(AppError::Validation(format!(
                    "mock payload for {url} exceeded max_bytes ({max_bytes})"
                )));
            }
            Ok(crate::channels::telegram::FetchedMedia {
                bytes: bytes.clone(),
                content_type: None,
                filename: "mock".to_owned(),
            })
        }
    }

    fn build_synthetic_mpegts_segment() -> Bytes {
        let sps: &[u8] = &[
            0x67, 0x42, 0xC0, 0x15, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x62, 0xE4, 0x80,
        ];
        let pps: &[u8] = &[0x68, 0xCB, 0x8C, 0xB2];
        let idr: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x33, 0xFF];
        let non_idr: &[u8] = &[0x41, 0x9A, 0x24, 0x6C, 0x41];

        let mut frame1_annexb = Vec::new();
        for nal in [sps, pps, idr] {
            frame1_annexb.extend_from_slice(&[0, 0, 0, 1]);
            frame1_annexb.extend_from_slice(nal);
        }
        let mut frame2_annexb = Vec::new();
        frame2_annexb.extend_from_slice(&[0, 0, 0, 1]);
        frame2_annexb.extend_from_slice(non_idr);

        let adts_frame: [u8; 11] = [
            0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x7F, 0xFC, 0x21, 0x10, 0x04, 0x60,
        ];

        let mut ts = Vec::new();
        ts.extend_from_slice(&build_test_pat(0x0100));
        ts.extend_from_slice(&build_test_pmt(0x0100, 0x0101, 0x0102));
        ts.extend_from_slice(&build_test_pes_ts(0x0101, 0xE0, 90_000, &frame1_annexb));
        ts.extend_from_slice(&build_test_pes_ts(0x0101, 0xE0, 93_000, &frame2_annexb));
        ts.extend_from_slice(&build_test_pes_ts(0x0102, 0xC0, 90_000, &adts_frame));
        Bytes::from(ts)
    }

    fn build_synthetic_cmaf_video_init_and_frag() -> (Bytes, Bytes) {
        let sps: &[u8] = &[
            0x67, 0x42, 0xC0, 0x15, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x62, 0xE4, 0x80,
        ];
        let pps: &[u8] = &[0x68, 0xCB, 0x8C, 0xB2];
        let avc1_entry = build_avc1_stsd_entry(640, 360, &[sps.to_vec()], &[pps.to_vec()]).unwrap();

        let init_track = MuxTrack {
            handler: TrackHandler::Video,
            timescale: 30_000,
            width: 640,
            height: 360,
            initial_delay_ms: 0,
            stsd_entry: avc1_entry,
            samples: Vec::new(),
        };
        let empty_moov = build_moov_box(&[init_track], &[Vec::new()], 0);
        let mut trex_body = Vec::new();
        trex_body.extend_from_slice(&1u32.to_be_bytes());
        trex_body.extend_from_slice(&1u32.to_be_bytes());
        trex_body.extend_from_slice(&1000u32.to_be_bytes());
        trex_body.extend_from_slice(&6u32.to_be_bytes());
        trex_body.extend_from_slice(&0u32.to_be_bytes());
        let mvex = mp4_box(b"mvex", &mp4_full_box(b"trex", 0, 0, &trex_body));
        let mut moov_inner = empty_moov[8..].to_vec();
        moov_inner.extend_from_slice(&mvex);
        let init_mp4 = mp4_box(b"moov", &moov_inner);

        let sample_a = [0x00, 0x00, 0x00, 0x02, 0x65, 0x88];
        let sample_b = [0x00, 0x00, 0x00, 0x02, 0x41, 0x9A];
        let mut mdat_body = Vec::new();
        mdat_body.extend_from_slice(&sample_a);
        mdat_body.extend_from_slice(&sample_b);

        let tfhd = mp4_full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
        let build_moof = |data_offset: i32| {
            let mut trun_body = Vec::new();
            trun_body.extend_from_slice(&2u32.to_be_bytes());
            trun_body.extend_from_slice(&data_offset.to_be_bytes());
            let trun = mp4_full_box(b"trun", 0, 0x000001, &trun_body);
            let mut traf_inner = tfhd.clone();
            traf_inner.extend_from_slice(&trun);
            mp4_box(b"moof", &mp4_box(b"traf", &traf_inner))
        };
        let moof_len = build_moof(0).len();
        let moof = build_moof((moof_len + 8) as i32);
        let mdat = mp4_box(b"mdat", &mdat_body);
        let mut frag = moof;
        frag.extend_from_slice(&mdat);
        (Bytes::from(init_mp4), Bytes::from(frag))
    }

    fn build_synthetic_cmaf_audio_init_and_frag() -> (Bytes, Bytes) {
        // AAC-LC 48kHz stereo AudioSpecificConfig: 0x11, 0x90
        let mp4a_entry = build_mp4a_stsd_entry(48_000, 2, &[0x11, 0x90]);
        let init_track = MuxTrack {
            handler: TrackHandler::Audio,
            timescale: 48_000,
            width: 0,
            height: 0,
            initial_delay_ms: 0,
            stsd_entry: mp4a_entry,
            samples: Vec::new(),
        };
        let empty_moov = build_moov_box(&[init_track], &[Vec::new()], 0);
        let mut trex_body = Vec::new();
        trex_body.extend_from_slice(&1u32.to_be_bytes());
        trex_body.extend_from_slice(&1u32.to_be_bytes());
        trex_body.extend_from_slice(&1024u32.to_be_bytes());
        trex_body.extend_from_slice(&4u32.to_be_bytes());
        trex_body.extend_from_slice(&0u32.to_be_bytes());
        let mvex = mp4_box(b"mvex", &mp4_full_box(b"trex", 0, 0, &trex_body));
        let mut moov_inner = empty_moov[8..].to_vec();
        moov_inner.extend_from_slice(&mvex);
        let init_mp4 = mp4_box(b"moov", &moov_inner);

        let sample = [0x21u8, 0x10, 0x04, 0x60];
        let tfhd = mp4_full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
        let build_moof = |data_offset: i32| {
            let mut trun_body = Vec::new();
            trun_body.extend_from_slice(&1u32.to_be_bytes());
            trun_body.extend_from_slice(&data_offset.to_be_bytes());
            let trun = mp4_full_box(b"trun", 0, 0x000001, &trun_body);
            let mut traf_inner = tfhd.clone();
            traf_inner.extend_from_slice(&trun);
            mp4_box(b"moof", &mp4_box(b"traf", &traf_inner))
        };
        let moof_len = build_moof(0).len();
        let moof = build_moof((moof_len + 8) as i32);
        let mdat = mp4_box(b"mdat", &sample);
        let mut frag = moof;
        frag.extend_from_slice(&mdat);
        (Bytes::from(init_mp4), Bytes::from(frag))
    }

    #[tokio::test]
    async fn fetches_and_remuxes_mpegts_hls_playlist_to_mp4() {
        let playlist = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:4
#EXTINF:2.0,
seg0.ts
#EXT-X-ENDLIST
";
        let fetcher = MockHlsFetcher::new([
            (
                "https://cdn.example.com/ts/index.m3u8",
                Bytes::from_static(playlist.as_bytes()),
            ),
            (
                "https://cdn.example.com/ts/seg0.ts",
                build_synthetic_mpegts_segment(),
            ),
        ]);

        let remuxed = fetch_and_remux_hls_to_mp4(
            &fetcher,
            "https://cdn.example.com/ts/index.m3u8",
            4 * 1024 * 1024,
            false,
        )
        .await
        .expect("async MPEG-TS HLS fetch and remux must succeed");

        assert_eq!(&remuxed.mp4_bytes[4..8], b"ftyp");
        let moov_pos = remuxed
            .mp4_bytes
            .windows(4)
            .position(|w| w == b"moov")
            .unwrap();
        let mdat_pos = remuxed
            .mp4_bytes
            .windows(4)
            .position(|w| w == b"mdat")
            .unwrap();
        assert!(moov_pos < mdat_pos, "moov must precede mdat for faststart");
        assert_eq!(remuxed.video_meta.width, Some(320));
        assert_eq!(remuxed.video_meta.height, Some(240));
    }

    #[tokio::test]
    async fn fetches_and_remuxes_cmaf_hls_playlist_to_mp4() {
        let (init_mp4, frag) = build_synthetic_cmaf_video_init_and_frag();
        let playlist = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:2.0,
frag0.m4s
#EXT-X-ENDLIST
";
        let fetcher = MockHlsFetcher::new([
            (
                "https://cdn.example.com/cmaf/index.m3u8",
                Bytes::from_static(playlist.as_bytes()),
            ),
            ("https://cdn.example.com/cmaf/init.mp4", init_mp4),
            ("https://cdn.example.com/cmaf/frag0.m4s", frag),
        ]);

        let remuxed = fetch_and_remux_hls_to_mp4(
            &fetcher,
            "https://cdn.example.com/cmaf/index.m3u8",
            4 * 1024 * 1024,
            false,
        )
        .await
        .expect("async CMAF HLS fetch and remux must succeed");

        assert_eq!(&remuxed.mp4_bytes[4..8], b"ftyp");
        let moov_pos = remuxed
            .mp4_bytes
            .windows(4)
            .position(|w| w == b"moov")
            .unwrap();
        let mdat_pos = remuxed
            .mp4_bytes
            .windows(4)
            .position(|w| w == b"mdat")
            .unwrap();
        assert!(moov_pos < mdat_pos, "moov must precede mdat for faststart");
        assert_eq!(remuxed.video_meta.width, Some(640));
        assert_eq!(remuxed.video_meta.height, Some(360));
    }

    #[tokio::test]
    async fn fetches_and_remuxes_cmaf_hls_with_separate_audio_playlist() {
        let (v_init, v_frag) = build_synthetic_cmaf_video_init_and_frag();
        let (a_init, a_frag) = build_synthetic_cmaf_audio_init_and_frag();
        let master = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"audio/index.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=1200000,CODECS=\"avc1.42c015,mp4a.40.2\",RESOLUTION=640x360,AUDIO=\"aud\"
video/index.m3u8
";
        let video_pl = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:2.0,
frag0.m4s
#EXT-X-ENDLIST
";
        let audio_pl = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:2.0,
frag0.m4s
#EXT-X-ENDLIST
";
        let fetcher = MockHlsFetcher::new([
            (
                "https://cdn.example.com/cmaf_sep/master.m3u8",
                Bytes::from_static(master.as_bytes()),
            ),
            (
                "https://cdn.example.com/cmaf_sep/video/index.m3u8",
                Bytes::from_static(video_pl.as_bytes()),
            ),
            ("https://cdn.example.com/cmaf_sep/video/init.mp4", v_init),
            ("https://cdn.example.com/cmaf_sep/video/frag0.m4s", v_frag),
            (
                "https://cdn.example.com/cmaf_sep/audio/index.m3u8",
                Bytes::from_static(audio_pl.as_bytes()),
            ),
            ("https://cdn.example.com/cmaf_sep/audio/init.mp4", a_init),
            ("https://cdn.example.com/cmaf_sep/audio/frag0.m4s", a_frag),
        ]);

        let remuxed = fetch_and_remux_hls_to_mp4(
            &fetcher,
            "https://cdn.example.com/cmaf_sep/master.m3u8",
            4 * 1024 * 1024,
            false,
        )
        .await
        .expect("async CMAF HLS with separate audio must succeed");

        assert_eq!(&remuxed.mp4_bytes[4..8], b"ftyp");
        assert_eq!(remuxed.video_meta.width, Some(640));
        assert_eq!(remuxed.video_meta.height, Some(360));
        let requested = fetcher.requested_urls();
        assert!(
            requested
                .iter()
                .any(|u| u == "https://cdn.example.com/cmaf_sep/audio/init.mp4"),
            "separate CMAF audio init map must be fetched asynchronously"
        );
        assert!(
            requested
                .iter()
                .any(|u| u == "https://cdn.example.com/cmaf_sep/audio/frag0.m4s"),
            "separate CMAF audio fragment must be fetched asynchronously"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn offloads_hls_remux_without_blocking_current_thread_runtime() {
        let runtime_thread = std::thread::current().id();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<std::thread::ThreadId>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let remux_task = tokio::spawn(async move {
            run_hls_remux_blocking(move || {
                let _ = started_tx.send(std::thread::current().id());
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .map_err(|err| {
                        AppError::Internal(anyhow::anyhow!(
                            "concurrent async task failed to make progress: {err}"
                        ))
                    })?;
                Ok(42usize)
            })
            .await
        });

        let blocking_thread = started_rx
            .await
            .expect("blocking remux worker must start while runtime thread stays responsive");
        assert_ne!(
            blocking_thread, runtime_thread,
            "HLS remux work must execute on Tokio's blocking thread pool"
        );

        let progressed = Arc::new(AtomicUsize::new(0));
        let progressed_clone = Arc::clone(&progressed);
        let concurrent_task = tokio::spawn(async move {
            for _ in 0..5 {
                progressed_clone.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        });

        concurrent_task
            .await
            .expect("concurrent async task must complete while remux worker is busy");
        assert_eq!(progressed.load(Ordering::Relaxed), 5);

        release_tx
            .send(())
            .expect("release signal must reach blocking remux worker");
        let value = remux_task
            .await
            .expect("remux task join must succeed")
            .expect("remux helper must return Ok");
        assert_eq!(value, 42);
    }
}
