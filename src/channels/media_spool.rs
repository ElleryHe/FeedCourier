//! Hybrid memory/disk streaming payload buffer and seek-based MP4 box reader for large
//! Telegram media transfers (up to `2000 MiB` on self-hosted `telegram-bot-api --local`).
//!
//! Payloads `<= 16 MiB` remain purely in memory (`Bytes`) for zero-disk latency on standard
//! feeds; payloads exceeding `16 MiB` spill automatically into an RAII temporary file under
//! `{DATA_DIR}/tmp_media/` (`0600` permissions on Unix) and stream directly into HTTP
//! `multipart/form-data` uploads via `ReaderStream` in `64 KiB` chunks with `O(1)` RAM.

use std::fmt;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::{Bytes, BytesMut};
use reqwest::Body;
use reqwest::multipart::Part;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

use crate::error::{AppError, AppResult};

/// Payloads at or below `16 MiB` stay in memory (`Bytes`); larger payloads spill to disk.
pub const IN_MEMORY_SPOOL_THRESHOLD: usize = 16 * 1024 * 1024;

/// Maximum leading bytes retained in memory when spilling to disk (for O(1) magic-byte & header
/// inspection without re-reading the spooled file).
pub const MAX_HEAD_SNIFF_BYTES: usize = 64 * 1024;

/// Chunk size (`64 KiB`) used when streaming a spooled file into an outbound multipart upload.
const MULTIPART_STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum `moov` box payload size (`16 MiB`) read from a disk-spooled MP4 file during metadata
/// inspection (guards against malformed multi-GB `moov` boxes).
pub const MAX_MOOV_BOX_READ_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum top-level ISO-BMFF boxes scanned while seeking for `moov`.
const MAX_TOP_LEVEL_MP4_BOXES: usize = 128;

/// Process-wide ceiling (`4 GiB`) on cumulative bytes concurrently held in temporary media spool
/// files across all active delivery tasks.
pub const MAX_ACTIVE_SPOOL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Prefix used for all temporary media spool files so startup cleanup removes only our artifacts.
const SPOOL_FILE_PREFIX: &str = "tg-media-";
const SPOOL_FILE_SUFFIX: &str = ".part";

/// Global byte counter tracking live spooled bytes across all active [`TempSpoolFile`] handles.
static ACTIVE_SPOOL_BYTES: AtomicU64 = AtomicU64::new(0);

/// Default temporary media spool directory inside `DATA_DIR`.
pub fn default_media_spool_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("tmp_media")
}

/// Remove any orphaned `tg-media-*.part` spool files left behind by an unclean process exit.
pub fn cleanup_stale_media_spool_dir(data_dir: &Path) -> usize {
    let dir = default_media_spool_dir(data_dir);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with(SPOOL_FILE_PREFIX)
            && name.ends_with(SPOOL_FILE_SUFFIX)
            && path.is_file()
            && std::fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

fn reserve_spool_bytes(delta: u64, budget: u64) -> AppResult<()> {
    if delta == 0 {
        return Ok(());
    }
    let mut current = ACTIVE_SPOOL_BYTES.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_add(delta);
        if next > budget {
            return Err(AppError::Upstream(format!(
                "temporary media spool budget exceeded ({current} + {delta} > {budget} bytes); retrying once active large transfers finish"
            )));
        }
        match ACTIVE_SPOOL_BYTES.compare_exchange_weak(
            current,
            next,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(()),
            Err(observed) => current = observed,
        }
    }
}

fn release_spool_bytes(delta: u64) {
    if delta == 0 {
        return;
    }
    let mut current = ACTIVE_SPOOL_BYTES.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_sub(delta);
        match ACTIVE_SPOOL_BYTES.compare_exchange_weak(
            current,
            next,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

/// RAII temporary file guard that deletes the spooled `.part` file and refunds global spool-byte
/// accounting as soon as the last [`Arc<TempSpoolFile>`] handle drops.
pub struct TempSpoolFile {
    path: PathBuf,
    tracked_bytes: AtomicU64,
}

impl fmt::Debug for TempSpoolFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TempSpoolFile")
            .field("path", &self.path)
            .field("tracked_bytes", &self.tracked_bytes.load(Ordering::Relaxed))
            .finish()
    }
}

impl TempSpoolFile {
    /// Absolute path of the temporary file on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn record_written(&self, delta: u64) {
        self.tracked_bytes.fetch_add(delta, Ordering::Relaxed);
    }
}

impl Drop for TempSpoolFile {
    fn drop(&mut self) {
        let tracked = self.tracked_bytes.swap(0, Ordering::AcqRel);
        release_spool_bytes(tracked);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Downloaded media payload backed either by RAM (`<= 16 MiB`) or an RAII disk spool file
/// (`> 16 MiB`, up to `2000 MiB`).
#[derive(Debug, Clone)]
pub enum MediaPayload {
    Memory(Bytes),
    Spooled {
        file: Arc<TempSpoolFile>,
        len: u64,
        head_sniff: Bytes,
    },
}

impl MediaPayload {
    /// Total payload length in bytes.
    pub fn len(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            Self::Spooled { len, .. } => *len,
        }
    }

    /// Returns `true` when the payload contains zero bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` when backed by a temporary disk spool file.
    pub fn is_spooled(&self) -> bool {
        matches!(self, Self::Spooled { .. })
    }

    /// Leading bytes (full buffer for `Memory`, first `<= 64 KiB` for `Spooled`) for fast
    /// container sniffing without disk I/O.
    pub fn head_bytes(&self) -> &[u8] {
        match self {
            Self::Memory(bytes) => bytes.as_ref(),
            Self::Spooled { head_sniff, .. } => head_sniff.as_ref(),
        }
    }

    /// Borrow in-memory bytes directly when not spooled.
    pub fn as_memory(&self) -> Option<&Bytes> {
        match self {
            Self::Memory(bytes) => Some(bytes),
            Self::Spooled { .. } => None,
        }
    }

    /// Path of the backing temp file when spooled on disk.
    pub fn spooled_path(&self) -> Option<&Path> {
        match self {
            Self::Memory(_) => None,
            Self::Spooled { file, .. } => Some(file.path()),
        }
    }

    /// Materialize the payload into memory if its length does not exceed `max_bytes`.
    pub async fn into_bytes_bounded(self, max_bytes: usize) -> AppResult<Bytes> {
        match self {
            Self::Memory(bytes) => {
                if bytes.len() > max_bytes {
                    return Err(AppError::Upstream(format!(
                        "media payload ({} bytes) exceeds in-memory processing limit ({max_bytes} bytes)",
                        bytes.len()
                    )));
                }
                Ok(bytes)
            }
            Self::Spooled { file, len, .. } => {
                if len > max_bytes as u64 {
                    return Err(AppError::Upstream(format!(
                        "spooled media payload ({len} bytes) exceeds in-memory processing limit ({max_bytes} bytes)"
                    )));
                }
                let data = tokio::fs::read(file.path()).await.map_err(|err| {
                    AppError::Upstream(format!(
                        "failed to read spooled media file '{}': {err}",
                        file.path().display()
                    ))
                })?;
                Ok(Bytes::from(data))
            }
        }
    }

    /// Build a `reqwest::multipart::Part` streaming directly from disk in `64 KiB` chunks when
    /// spooled, or zero-copy from `Bytes` when in memory.
    pub async fn to_multipart_part(&self, filename: &str, mime_type: &str) -> Result<Part, String> {
        let base_part = match self {
            Self::Memory(bytes) => Part::bytes(bytes.to_vec()),
            Self::Spooled { file, len, .. } => {
                let fh = tokio::fs::File::open(file.path()).await.map_err(|err| {
                    format!(
                        "failed to open spooled media file '{}' for multipart upload: {err}",
                        file.path().display()
                    )
                })?;
                let stream = ReaderStream::with_capacity(fh, MULTIPART_STREAM_CHUNK_BYTES);
                Part::stream_with_length(Body::wrap_stream(stream), *len)
            }
        };

        let mut part = base_part.file_name(filename.to_owned());
        if !mime_type.trim().is_empty() {
            part = part
                .mime_str(mime_type)
                .map_err(|err| format!("invalid multipart MIME '{mime_type}': {err}"))?;
        }
        Ok(part)
    }
}

/// Incremental builder that buffers small streams in RAM and transparently spills streams larger
/// than `in_memory_threshold` into an RAII temporary file under `spool_dir`.
pub struct MediaPayloadBuilder {
    spool_dir: PathBuf,
    max_bytes: u64,
    in_memory_threshold: usize,
    spool_budget: u64,
    total_len: u64,
    memory_buf: BytesMut,
    head_sniff: BytesMut,
    // Field order matters: `writer` drops BEFORE `spool_file` so the file descriptor closes
    // prior to `std::fs::remove_file` in `TempSpoolFile::drop`.
    writer: Option<tokio::fs::File>,
    spool_file: Option<Arc<TempSpoolFile>>,
}

impl MediaPayloadBuilder {
    /// Create a new builder capped at `max_bytes`, spilling to `spool_dir` beyond `16 MiB`.
    pub fn new(spool_dir: PathBuf, max_bytes: u64) -> Self {
        Self {
            spool_dir,
            max_bytes,
            in_memory_threshold: IN_MEMORY_SPOOL_THRESHOLD,
            spool_budget: MAX_ACTIVE_SPOOL_BYTES,
            total_len: 0,
            memory_buf: BytesMut::new(),
            head_sniff: BytesMut::new(),
            writer: None,
            spool_file: None,
        }
    }

    /// Override the memory-to-disk spill threshold (primarily for fast deterministic unit tests).
    pub fn with_in_memory_threshold(mut self, threshold: usize) -> Self {
        self.in_memory_threshold = threshold;
        self
    }

    /// Override the global spool byte budget check (for deterministic unit tests).
    #[cfg(test)]
    pub fn with_spool_budget(mut self, budget: u64) -> Self {
        self.spool_budget = budget;
        self
    }

    /// Append a downloaded chunk, enforcing `max_bytes` and spilling to disk transparently when
    /// cumulative size crosses `in_memory_threshold`.
    pub async fn push_chunk(&mut self, chunk: &[u8]) -> AppResult<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let next_total = self.total_len.saturating_add(chunk.len() as u64);
        if next_total > self.max_bytes {
            return Err(AppError::Upstream(format!(
                "streamed response body exceeded maximum allowed size ({} bytes)",
                self.max_bytes
            )));
        }

        if self.writer.is_none() && next_total <= self.in_memory_threshold as u64 {
            self.memory_buf.extend_from_slice(chunk);
            self.total_len = next_total;
            return Ok(());
        }

        if self.writer.is_none() {
            self.spill_memory_to_disk(chunk.len() as u64).await?;
        } else {
            reserve_spool_bytes(chunk.len() as u64, self.spool_budget)?;
        }

        if let Some(writer) = self.writer.as_mut() {
            if let Err(err) = writer.write_all(chunk).await {
                release_spool_bytes(chunk.len() as u64);
                return Err(AppError::Upstream(format!(
                    "failed writing chunk to media spool file: {err}"
                )));
            }
            if let Some(spool_file) = self.spool_file.as_ref() {
                spool_file.record_written(chunk.len() as u64);
            }
        }

        if self.head_sniff.len() < MAX_HEAD_SNIFF_BYTES {
            let take = (MAX_HEAD_SNIFF_BYTES - self.head_sniff.len()).min(chunk.len());
            self.head_sniff.extend_from_slice(&chunk[..take]);
        }

        self.total_len = next_total;
        Ok(())
    }

    async fn spill_memory_to_disk(&mut self, incoming_chunk_len: u64) -> AppResult<()> {
        let initial_bytes = self.memory_buf.len() as u64;
        let to_reserve = initial_bytes.saturating_add(incoming_chunk_len);
        reserve_spool_bytes(to_reserve, self.spool_budget)?;

        if let Err(err) = tokio::fs::create_dir_all(&self.spool_dir).await {
            release_spool_bytes(to_reserve);
            return Err(AppError::Upstream(format!(
                "failed to create media spool directory '{}': {err}",
                self.spool_dir.display()
            )));
        }

        let suffix: u128 = rand::random();
        let file_path = self.spool_dir.join(format!(
            "{SPOOL_FILE_PREFIX}{suffix:032x}{SPOOL_FILE_SUFFIX}"
        ));

        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            opts.mode(0o600);
        }

        let mut file = match opts.open(&file_path).await {
            Ok(f) => f,
            Err(err) => {
                release_spool_bytes(to_reserve);
                return Err(AppError::Upstream(format!(
                    "failed to open temporary media spool file '{}': {err}",
                    file_path.display()
                )));
            }
        };

        let guard = Arc::new(TempSpoolFile {
            path: file_path,
            tracked_bytes: AtomicU64::new(0),
        });

        let head_len = self.memory_buf.len().min(MAX_HEAD_SNIFF_BYTES);
        self.head_sniff
            .extend_from_slice(&self.memory_buf[..head_len]);

        if !self.memory_buf.is_empty() {
            if let Err(err) = file.write_all(&self.memory_buf).await {
                // Refund everything we reserved; `guard` drops cleanly and unlinks the file.
                release_spool_bytes(to_reserve);
                drop(file);
                drop(guard);
                return Err(AppError::Upstream(format!(
                    "failed flushing buffered bytes to media spool file: {err}"
                )));
            }
            guard.record_written(initial_bytes);
            self.memory_buf = BytesMut::new();
        }

        self.writer = Some(file);
        self.spool_file = Some(guard);
        Ok(())
    }

    /// Finalize the stream into a [`MediaPayload`].
    pub async fn finish(mut self) -> AppResult<MediaPayload> {
        if let Some(mut writer) = self.writer.take() {
            writer
                .flush()
                .await
                .map_err(|err| AppError::Upstream(format!("failed flushing spool file: {err}")))?;
            drop(writer);
            let file = self
                .spool_file
                .take()
                .expect("spool_file must exist whenever writer exists");
            Ok(MediaPayload::Spooled {
                file,
                len: self.total_len,
                head_sniff: self.head_sniff.freeze(),
            })
        } else {
            Ok(MediaPayload::Memory(self.memory_buf.freeze()))
        }
    }
}

/// Walk top-level ISO-BMFF (`MP4` / `MOV` / `M4V`) boxes on disk using `Seek` (skipping `mdat`
/// payloads completely) and return the raw `moov` box payload (up to `16 MiB`) for metadata
/// extraction without loading multi-GB videos into RAM.
pub async fn read_mp4_moov_payload_from_file(path: &Path) -> Option<Vec<u8>> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let file_len = file.metadata().await.ok()?.len();
    let mut offset: u64 = 0;

    for _ in 0..MAX_TOP_LEVEL_MP4_BOXES {
        if offset.checked_add(8)? > file_len {
            return None;
        }
        file.seek(SeekFrom::Start(offset)).await.ok()?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr).await.ok()?;
        let size32 = u32::from_be_bytes(hdr[0..4].try_into().ok()?);
        let box_type: [u8; 4] = hdr[4..8].try_into().ok()?;

        let (header_len, total_size) = if size32 == 1 {
            if offset.checked_add(16)? > file_len {
                return None;
            }
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext).await.ok()?;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return None;
            }
            (16u64, size64)
        } else if size32 == 0 {
            (8u64, file_len.checked_sub(offset)?)
        } else if size32 >= 8 {
            (8u64, u64::from(size32))
        } else {
            return None;
        };

        let box_end = offset.checked_add(total_size)?;
        if box_end > file_len || box_end <= offset {
            return None;
        }

        if &box_type == b"moov" {
            let payload_len = total_size.checked_sub(header_len)?;
            if payload_len == 0 || payload_len > MAX_MOOV_BOX_READ_BYTES {
                return None;
            }
            let mut buf = vec![0u8; usize::try_from(payload_len).ok()?];
            file.read_exact(&mut buf).await.ok()?;
            return Some(buf);
        }

        offset = box_end;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn media_payload_builder_keeps_small_in_memory_and_spills_large_with_cleanup() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "fc-media-spool-test-{:016x}",
            rand::random::<u64>()
        ));

        // 1. Small payload stays purely in memory.
        let mut small_builder =
            MediaPayloadBuilder::new(tmp_dir.clone(), 1024 * 1024).with_in_memory_threshold(4096);
        small_builder.push_chunk(b"hello world").await.unwrap();
        let small = small_builder.finish().await.unwrap();
        assert!(!small.is_spooled());
        assert_eq!(small.len(), 11);
        assert_eq!(small.head_bytes(), b"hello world");

        // 2. Payload exceeding threshold spills to disk, builds streaming multipart Part, and cleans up on Drop.
        let mut large_builder =
            MediaPayloadBuilder::new(tmp_dir.clone(), 1024 * 1024).with_in_memory_threshold(1024);
        let chunk_a = vec![b'A'; 700];
        let chunk_b = vec![b'B'; 900];
        large_builder.push_chunk(&chunk_a).await.unwrap();
        large_builder.push_chunk(&chunk_b).await.unwrap();
        let large = large_builder.finish().await.unwrap();
        assert!(large.is_spooled());
        assert_eq!(large.len(), 1600);
        assert_eq!(&large.head_bytes()[..4], b"AAAA");
        let path = large.spooled_path().unwrap().to_path_buf();
        assert!(path.exists());

        let _part = large
            .to_multipart_part("sample.bin", "application/octet-stream")
            .await
            .expect("streaming multipart part");

        let materialized = large.into_bytes_bounded(2048).await.unwrap();
        assert_eq!(materialized.len(), 1600);
        assert_eq!(&materialized[..700], &chunk_a[..]);
        assert_eq!(&materialized[700..], &chunk_b[..]);
        // `large` was moved into `into_bytes_bounded` and dropped -> temp file deleted!
        assert!(
            !path.exists(),
            "spooled temp file must be removed automatically on Drop"
        );

        // 3. Exceeding max_bytes aborts and removes partial spool file cleanly.
        let mut overflow_builder =
            MediaPayloadBuilder::new(tmp_dir.clone(), 1500).with_in_memory_threshold(512);
        overflow_builder.push_chunk(&[1u8; 1000]).await.unwrap();
        let err = overflow_builder
            .push_chunk(&[2u8; 600])
            .await
            .expect_err("must reject overflow");
        assert!(err.to_string().contains("exceeded maximum allowed size"));
        drop(overflow_builder);

        let leftovers: Vec<_> = std::fs::read_dir(&tmp_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert!(
            leftovers.is_empty(),
            "no leftover .part files allowed after overflow drop: {leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn read_mp4_moov_payload_from_file_skips_mdat_and_finds_trailing_moov() {
        let tmp_dir =
            std::env::temp_dir().join(format!("fc-mp4-seek-test-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let path = tmp_dir.join("trailing_moov.mp4");

        // Assemble ftyp (20 bytes) + large mdat (256 KiB) + trailing moov (24 bytes).
        let mut data = Vec::new();
        // ftyp box
        data.extend_from_slice(&20u32.to_be_bytes());
        data.extend_from_slice(b"ftyp");
        data.extend_from_slice(b"isom\0\0\x02\0isom");
        // mdat box with 64-bit extended size (header=16, payload=256 KiB)
        let mdat_payload_len = 256 * 1024u64;
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(b"mdat");
        data.extend_from_slice(&(16 + mdat_payload_len).to_be_bytes());
        data.resize(data.len() + mdat_payload_len as usize, 0x55);
        // trailing moov box
        let moov_body = b"synthetic-moov-body!";
        data.extend_from_slice(&((8 + moov_body.len()) as u32).to_be_bytes());
        data.extend_from_slice(b"moov");
        data.extend_from_slice(moov_body);

        tokio::fs::write(&path, &data).await.unwrap();

        let extracted = read_mp4_moov_payload_from_file(&path)
            .await
            .expect("must extract trailing moov via seek");
        assert_eq!(extracted.as_slice(), moov_body);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn media_payload_builder_enforces_global_spool_budget_gracefully() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "fc-spool-budget-test-{:016x}",
            rand::random::<u64>()
        ));
        let mut builder = MediaPayloadBuilder::new(tmp_dir.clone(), 4096)
            .with_in_memory_threshold(64)
            .with_spool_budget(128);
        let err = builder
            .push_chunk(&[9u8; 256])
            .await
            .expect_err("must reject when exceeding spool budget");
        assert!(err.to_string().contains("spool budget exceeded"));
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
