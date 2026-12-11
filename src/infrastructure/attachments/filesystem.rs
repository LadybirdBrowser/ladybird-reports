use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::{
    domain::{
        AttachmentId, AttachmentManifest, AttachmentMediaType, AttachmentReference, IngestionLimits, ReportId, UploadId,
    },
    error::{AppError, Result},
};

#[derive(Clone)]
pub struct FileAttachmentStore {
    root: PathBuf,
    png_validation_memory: std::sync::Arc<Semaphore>,
}

pub struct StagingUpload {
    root: PathBuf,
    upload_id: UploadId,
    remove_on_drop: bool,
    png_validation_memory: std::sync::Arc<Semaphore>,
}

const PNG_VALIDATION_MEMORY_UNIT: usize = 1024 * 1024;
// A weighted semaphore limits the aggregate output reservation across all blocking PNG decoders in this process. With
// the 64 MiB hard per-image cap, no more than two maximum-sized decodes can run at once.
const PNG_VALIDATION_MEMORY_BUDGET: usize = 128 * 1024 * 1024;

/// Text attachments are stored gzip-compressed and read back uncompressed. Stored files that predate this are plain
/// text, which can be told apart: valid UTF-8 never starts with these bytes.
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
/// The most an attachment may hold uncompressed, as the database allows.
const MAXIMUM_ATTACHMENT_BYTES: u64 = 64 * 1024 * 1024;

pub struct AttachmentWriter {
    file: tokio::fs::File,
    path: PathBuf,
    maximum_bytes: u64,
    bytes_written: u64,
    digest: Sha256,
}

impl FileAttachmentStore {
    pub async fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();

        tokio::fs::create_dir_all(root.join("staging")).await?;
        tokio::fs::create_dir_all(root.join("reports")).await?;

        Ok(Self {
            root,
            png_validation_memory: std::sync::Arc::new(Semaphore::new(
                PNG_VALIDATION_MEMORY_BUDGET / PNG_VALIDATION_MEMORY_UNIT,
            )),
        })
    }

    pub fn available_space(&self) -> Result<u64> {
        Ok(fs2::available_space(&self.root)?)
    }

    pub async fn begin_staging(&self, upload_id: UploadId) -> Result<StagingUpload> {
        let path = self.staging_path(upload_id);

        match tokio::fs::create_dir(&path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(AppError::Conflict("Upload staging area already exists"));
            }
            Err(error) => return Err(error.into()),
        }

        Ok(StagingUpload {
            root: self.root.clone(),
            upload_id,
            remove_on_drop: true,
            png_validation_memory: self.png_validation_memory.clone(),
        })
    }

    pub async fn finalize(&self, upload_id: UploadId, report_id: ReportId) -> Result<()> {
        let staging_path = self.staging_path(upload_id);
        let report_path = self.report_directory(report_id);

        // TODO: Stop looking in the legacy directory along with `relocate_legacy_reports`. It is looked in first, as
        // reports only ever move from there to where they are stored now.
        if tokio::fs::try_exists(self.legacy_report_directory(report_id)).await?
            || tokio::fs::try_exists(&report_path).await?
        {
            // An interrupted request may retry after the atomic rename. The final directory is authoritative when the
            // staging directory is absent, and the retry makes sure that the rename lasts.
            if tokio::fs::try_exists(&staging_path).await? {
                return Err(AppError::Conflict("Report attachment directory already exists"));
            }

            return self.sync_report_move(report_id).await;
        }

        tokio::fs::create_dir_all(report_path.parent().expect("a report directory is in a day directory")).await?;
        tokio::fs::rename(staging_path, report_path).await?;
        self.sync_report_move(report_id).await
    }

    /// Makes the move of a report's directory out of staging last: it syncs the staging directory it left and
    /// `reports`, which holds it if it is stored the old way, and then, if it is stored by day, each directory from its
    /// day up, as another upload may have made one of them without syncing it yet.
    ///
    /// A report that the admin service moves from `reports` to its day after it is looked for here was in `reports`
    /// when that was synced, and the admin service syncs where it moves it to before where it moved it from.
    async fn sync_report_move(&self, report_id: ReportId) -> Result<()> {
        let reports = self.root.join("reports");
        sync_directory(self.root.join("staging")).await?;
        sync_directory(reports.clone()).await?;

        if tokio::fs::try_exists(self.report_directory(report_id)).await? {
            sync_day_directories(&reports, [report_day(report_id)]).await?;
        }

        Ok(())
    }

    /// The contents of an attachment, uncompressed whether or not it is stored compressed.
    pub async fn read(&self, storage_key: &str) -> Result<Vec<u8>> {
        let paths = self.paths_for_storage_key(storage_key)?;
        tokio::task::spawn_blocking(move || paths.attempt(read_uncompressed))
            .await
            .map_err(AppError::internal)?
    }

    /// Compresses an attachment that is stored as plain text, for those stored before text was compressed. Returns
    /// whether it did; an attachment that is compressed already, or gone, is left alone.
    pub async fn compress_stored_text(&self, storage_key: &str) -> Result<bool> {
        let paths = self.paths_for_storage_key(storage_key)?;
        let result = tokio::task::spawn_blocking(move || paths.attempt(compress_in_place))
            .await
            .map_err(AppError::internal)?;

        match result {
            Err(AppError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            result => result,
        }
    }

    pub async fn remove_staging(&self, upload_id: UploadId) -> Result<()> {
        let path = self.staging_path(upload_id);

        if tokio::fs::try_exists(&path).await? {
            tokio::fs::remove_dir_all(path).await?;
        }

        Ok(())
    }

    pub async fn remove_report(&self, report_id: ReportId) -> Result<()> {
        // TODO: Stop removing the legacy directory along with `relocate_legacy_reports`. It is removed first, as
        // reports only ever move from there to where they are stored now: a report that moves while it is removed is
        // then removed from where it went.
        for path in [
            self.legacy_report_directory(report_id),
            self.report_directory(report_id),
        ] {
            match tokio::fs::remove_dir_all(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }

        Ok(())
    }

    /// Moves the report directories stored directly in `reports`, as they were before they were grouped by day, to
    /// where they are stored now. A report that cannot be moved stays where it is, and is found there.
    ///
    /// TODO: Remove this, its call, and the legacy fallbacks it names once no public API stores reports the old way
    /// and `reports` holds no report directory of its own any more: the admin service then logs that it found none.
    pub async fn relocate_legacy_reports(&self) -> Result<Relocation> {
        let reports = self.root.join("reports");

        // Listed first, so that the directory is not changed while it is read.
        let mut legacy = Vec::new();
        let mut directory = tokio::fs::read_dir(&reports).await?;
        while let Some(entry) = directory.next_entry().await? {
            let Some(report_id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<ReportId>().ok())
            else {
                continue;
            };

            if entry.file_type().await?.is_dir() {
                legacy.push(report_id);
            }
        }

        let mut relocation = Relocation::default();
        let mut days = HashSet::new();
        for report_id in legacy {
            let source = self.legacy_report_directory(report_id);
            let destination = self.report_directory(report_id);

            let moved = async {
                if tokio::fs::try_exists(&destination).await? {
                    return Ok(false);
                }

                tokio::fs::create_dir_all(destination.parent().expect("a report directory is in a day directory"))
                    .await?;
                days.insert(report_day(report_id));
                tokio::fs::rename(&source, &destination).await?;
                Ok::<_, std::io::Error>(true)
            }
            .await;

            match moved {
                Ok(true) => relocation.moved += 1,
                Ok(false) => {
                    tracing::warn!(
                        event = "attachments.legacy_report_kept",
                        %report_id,
                        "A report directory exists both where it is stored now and where it was stored before"
                    );
                    relocation.kept += 1;
                }
                // Removed since it was listed.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(event = "attachments.legacy_report_move_failed", %report_id, ?error);
                    relocation.failed += 1;
                }
            }
        }

        // Also after a failure, for the reports that did move.
        sync_day_directories(&reports, days).await?;

        Ok(relocation)
    }

    pub async fn stale_staging_uploads(&self, older_than: std::time::SystemTime) -> Result<Vec<UploadId>> {
        let mut stale = Vec::new();
        let mut directory = tokio::fs::read_dir(self.root.join("staging")).await?;

        while let Some(entry) = directory.next_entry().await? {
            if !entry.file_type().await?.is_dir() {
                continue;
            }

            let Some(upload_id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<UploadId>().ok())
            else {
                continue;
            };

            let modified = entry.metadata().await?.modified()?;
            if modified <= older_than {
                stale.push(upload_id);
            }
        }

        Ok(stale)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn staging_path(&self, upload_id: UploadId) -> PathBuf {
        self.root.join("staging").join(upload_id.to_string())
    }

    /// Where a report's attachments are stored: `reports/<yyyy>/<mm>/<dd>/<report-id>`, grouped by the UTC day of the
    /// timestamp in its identifier, so that no directory holds more than a day's reports.
    pub fn report_directory(&self, report_id: ReportId) -> PathBuf {
        self.root
            .join("reports")
            .join(report_day(report_id))
            .join(report_id.to_string())
    }

    /// Where a report's attachments were stored before they were grouped by day.
    fn legacy_report_directory(&self, report_id: ReportId) -> PathBuf {
        self.root.join("reports").join(report_id.to_string())
    }

    /// The file a storage key names. Keys have the form `reports/<report-id>/<attachment-id>`, as they did when that
    /// was also where the file was, and the store decides where that is now.
    fn paths_for_storage_key(&self, storage_key: &str) -> Result<AttachmentPaths> {
        let mut components = storage_key.split('/');

        let prefix = components.next();
        let report_id = components.next().and_then(|value| value.parse::<ReportId>().ok());
        let attachment_id = components.next().and_then(|value| value.parse::<AttachmentId>().ok());

        let (Some("reports"), Some(report_id), Some(attachment_id), None) =
            (prefix, report_id, attachment_id, components.next())
        else {
            return Err(AppError::Internal(anyhow::anyhow!("invalid attachment storage key")));
        };

        let file_name = attachment_id.to_string();
        Ok(AttachmentPaths {
            legacy: self.legacy_report_directory(report_id).join(&file_name),
            current: self.report_directory(report_id).join(file_name),
        })
    }
}

/// What moving the legacy report directories did.
#[derive(Debug, Default, PartialEq)]
pub struct Relocation {
    pub moved: usize,
    /// Those that were also where reports are stored now, and were left for someone to look at.
    pub kept: usize,
    pub failed: usize,
}

/// Where an attachment was stored before reports were grouped by day, and where it is stored now.
///
/// TODO: Replace this with the current path along with `FileAttachmentStore::relocate_legacy_reports`.
struct AttachmentPaths {
    legacy: PathBuf,
    current: PathBuf,
}

impl AttachmentPaths {
    /// Performs an operation on the attachment where it was stored before, or else where it is stored now. Reports
    /// only ever move from the one to the other, so one that moves in between is still found, and a file missing
    /// from both is gone.
    fn attempt<T>(&self, operation: impl Fn(&Path) -> Result<T>) -> Result<T> {
        match operation(&self.legacy) {
            Err(AppError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => operation(&self.current),
            result => result,
        }
    }
}

/// The UTC day a report arrived, as `<yyyy>/<mm>/<dd>`, from the millisecond timestamp in the first 48 bits of its
/// UUIDv7 identifier.
fn report_day(report_id: ReportId) -> String {
    let bytes = report_id.0.as_bytes();
    let milliseconds = bytes[..6]
        .iter()
        .fold(0_i64, |milliseconds, byte| (milliseconds << 8) | i64::from(*byte));

    // Any 48-bit timestamp is within the range of dates.
    chrono::DateTime::from_timestamp_millis(milliseconds)
        .unwrap_or_default()
        .format("%Y/%m/%d")
        .to_string()
}

impl StagingUpload {
    pub async fn create_writer(&self, attachment_id: AttachmentId, maximum_bytes: u64) -> Result<AttachmentWriter> {
        let path = self.path(attachment_id);
        let file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await?;

        Ok(AttachmentWriter {
            file,
            path,
            maximum_bytes,
            bytes_written: 0,
            digest: Sha256::new(),
        })
    }

    pub async fn validate(
        &self,
        attachments: &[AttachmentManifest],
        attachment_ids: &HashMap<AttachmentReference, AttachmentId>,
        limits: &IngestionLimits,
    ) -> Result<()> {
        let mut validated_ids = HashSet::new();

        for attachment in attachments {
            let attachment_id = attachment_ids[&attachment.id];
            validate_attachment_file(&self.path(attachment_id), attachment, limits, self.validation_memory()).await?;
            validated_ids.insert(attachment_id);
        }

        let mut directory = tokio::fs::read_dir(self.directory()).await?;

        while let Some(entry) = directory.next_entry().await? {
            let file_name = entry.file_name();
            let file_name = file_name
                .to_str()
                .ok_or(AppError::InvalidRequest("Invalid attachment file name"))?;
            let attachment_id = file_name
                .parse::<AttachmentId>()
                .map_err(|_| AppError::InvalidRequest("Unexpected staged attachment"))?;

            if !validated_ids.contains(&attachment_id) {
                return Err(AppError::InvalidRequest("Unexpected staged attachment"));
            }
        }

        sync_directory(self.directory()).await
    }

    fn directory(&self) -> PathBuf {
        self.root.join("staging").join(self.upload_id.to_string())
    }

    fn path(&self, attachment_id: AttachmentId) -> PathBuf {
        self.directory().join(attachment_id.to_string())
    }

    fn validation_memory(&self) -> std::sync::Arc<Semaphore> {
        self.png_validation_memory.clone()
    }

    pub fn mark_referenced(&mut self) {
        self.remove_on_drop = false;
    }
}

impl Drop for StagingUpload {
    fn drop(&mut self) {
        if !self.remove_on_drop {
            return;
        }

        let path = self.directory();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = tokio::fs::remove_dir_all(&path).await
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(?error, ?path, "Could not remove dropped upload staging");
                }
            });
        }
    }
}

impl AttachmentWriter {
    pub async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let new_size = self
            .bytes_written
            .checked_add(bytes.len() as u64)
            .ok_or(AppError::PayloadTooLarge)?;

        if new_size > self.maximum_bytes {
            return Err(AppError::PayloadTooLarge);
        }

        self.file.write_all(bytes).await?;
        self.digest.update(bytes);
        self.bytes_written = new_size;

        Ok(())
    }

    pub async fn finish(mut self, expected_size: u64, expected_digest: &str) -> Result<()> {
        self.file.flush().await?;
        self.file.sync_all().await?;

        let actual_digest = hex::encode(self.digest.finalize());

        if self.bytes_written != expected_size || actual_digest != expected_digest {
            let _ = tokio::fs::remove_file(&self.path).await;
            return Err(AppError::InvalidRequest(
                "Attachment size or digest does not match its manifest",
            ));
        }

        Ok(())
    }
}

async fn validate_attachment_file(
    path: &Path,
    attachment: &AttachmentManifest,
    limits: &IngestionLimits,
    validation_memory: std::sync::Arc<Semaphore>,
) -> Result<()> {
    let path = path.to_owned();
    let attachment = attachment.clone();
    let limits = limits.clone();

    let memory_permits = limits.png_decoded_bytes.div_ceil(PNG_VALIDATION_MEMORY_UNIT) as u32;
    let _memory = match attachment.media_type {
        AttachmentMediaType::Png => Some(
            validation_memory
                .acquire_many_owned(memory_permits)
                .await
                .map_err(|_| AppError::Unavailable)?,
        ),
        AttachmentMediaType::PlainText => None,
    };

    tokio::task::spawn_blocking(move || match attachment.media_type {
        // Text is stored compressed once it is known to be valid.
        AttachmentMediaType::PlainText => {
            validate_utf8_text(&path, limits.attachment_bytes)?;
            compress_in_place(&path).map(drop)
        }
        AttachmentMediaType::Png => validate_png(&path, limits.png_pixels, limits.png_decoded_bytes),
    })
    .await
    .map_err(AppError::internal)?
}

fn read_uncompressed(path: &Path) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path)?;
    if !bytes.starts_with(&GZIP_MAGIC) {
        return Ok(bytes);
    }

    // The limit is for the sake of a damaged file, which could otherwise claim to hold far more than it was given.
    let mut uncompressed = Vec::new();
    GzDecoder::new(bytes.as_slice())
        .take(MAXIMUM_ATTACHMENT_BYTES + 1)
        .read_to_end(&mut uncompressed)?;
    if uncompressed.len() as u64 > MAXIMUM_ATTACHMENT_BYTES {
        return Err(AppError::Internal(anyhow::anyhow!(
            "stored attachment is larger than an attachment may be"
        )));
    }

    Ok(uncompressed)
}

/// Replaces a plain text file with its gzip-compressed contents, through a file beside it that is renamed over it so
/// a reader sees one or the other. Returns whether the file was plain text.
fn compress_in_place(path: &Path) -> Result<bool> {
    let bytes = std::fs::read(path)?;
    if bytes.starts_with(&GZIP_MAGIC) {
        return Ok(false);
    }

    // Its own file, as another process may compress the same attachment at the same time, and must not write into or
    // empty this one.
    let mut temporary_name = path.as_os_str().to_owned();
    temporary_name.push(format!(".compressing-{}", uuid::Uuid::now_v7()));
    let temporary = PathBuf::from(temporary_name);

    let compressed = (|| -> std::io::Result<()> {
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        let mut encoder = GzEncoder::new(std::io::BufWriter::new(file), Compression::default());
        encoder.write_all(&bytes)?;
        let file = encoder.finish()?.into_inner().map_err(|error| error.into_error())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();

    if let Err(error) = compressed {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }

    Ok(true)
}

fn validate_utf8_text(path: &Path, maximum_bytes: usize) -> Result<()> {
    let bytes = std::fs::read(path)?;

    if bytes.len() > maximum_bytes || std::str::from_utf8(&bytes).is_err() {
        return Err(AppError::InvalidRequest("Text attachment is not valid bounded UTF-8"));
    }

    Ok(())
}

fn validate_png(path: &Path, maximum_pixels: u64, maximum_decoded_bytes: usize) -> Result<()> {
    let file = std::fs::File::open(path)?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));

    decoder.set_limits(png::Limits {
        bytes: maximum_decoded_bytes,
    });

    let mut reader = decoder
        .read_info()
        .map_err(|_| AppError::InvalidRequest("Invalid PNG attachment"))?;

    let info = reader.info();
    let pixels = u64::from(info.width)
        .checked_mul(u64::from(info.height))
        .ok_or(AppError::InvalidRequest("PNG dimensions are too large"))?;

    if info.width == 0 || info.height == 0 || pixels > maximum_pixels || info.animation_control.is_some() {
        return Err(AppError::InvalidRequest(
            "PNG dimensions or animation are not supported",
        ));
    }

    let buffer_size = reader
        .output_buffer_size()
        .ok_or(AppError::InvalidRequest("PNG output is too large"))?;

    if buffer_size > maximum_decoded_bytes {
        return Err(AppError::InvalidRequest("PNG output is too large"));
    }

    let mut output = vec![0; buffer_size];
    reader
        .next_frame(&mut output)
        .map_err(|_| AppError::InvalidRequest("Invalid PNG pixel data"))?;
    reader
        .finish()
        .map_err(|_| AppError::InvalidRequest("Invalid PNG ending"))?;

    Ok(())
}

/// Syncs the directories of the given days, `<yyyy>/<mm>/<dd>` in `reports`, and every directory above them up to
/// `reports` itself, deepest first, so that each entry lasts once the directory holding it does.
async fn sync_day_directories(reports: &Path, days: impl IntoIterator<Item = String>) -> Result<()> {
    let mut directories = std::collections::BTreeSet::new();
    for day in days {
        let mut directory = PathBuf::from(day);
        loop {
            directories.insert(directory.clone());
            if !directory.pop() || directory.as_os_str().is_empty() {
                break;
            }
        }
    }

    let mut directories: Vec<_> = directories
        .into_iter()
        .map(|directory| reports.join(directory))
        .collect();
    directories.sort_by_key(|directory| std::cmp::Reverse(directory.components().count()));
    directories.push(reports.to_owned());

    // Each one is synced even if another could not be, and the first failure is returned.
    let mut first_failure = None;
    for directory in directories {
        if let Err(error) = sync_directory(directory.clone()).await {
            tracing::warn!(event = "attachments.directory_sync_failed", ?directory, ?error);
            first_failure.get_or_insert(error);
        }
    }

    first_failure.map_or(Ok(()), Err)
}

async fn sync_directory(path: PathBuf) -> Result<()> {
    tokio::task::spawn_blocking(move || std::fs::File::open(path)?.sync_all())
        .await
        .map_err(AppError::internal)??;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn text_attachments_must_be_utf8_and_bounded() {
        let mut file = tempfile::NamedTempFile::new().expect("create temporary attachment");
        file.write_all(b"symbolicated stack").expect("write attachment");

        assert!(validate_utf8_text(file.path(), 64).is_ok());
        assert!(validate_utf8_text(file.path(), 4).is_err());

        file.as_file_mut().set_len(0).expect("truncate attachment");
        file.write_all(&[0xff, 0xfe]).expect("write invalid UTF-8");
        assert!(validate_utf8_text(file.path(), 64).is_err());
    }

    #[test]
    fn arbitrary_image_bytes_are_not_accepted_as_png() {
        let mut file = tempfile::NamedTempFile::new().expect("create temporary attachment");
        file.write_all(b"not a PNG").expect("write attachment");

        assert!(validate_png(file.path(), 100, 1024).is_err());
    }

    #[test]
    fn png_output_must_fit_the_decoded_byte_budget() {
        let mut file = tempfile::NamedTempFile::new().expect("create temporary attachment");
        {
            let mut encoder = png::Encoder::new(file.as_file_mut(), 2_048, 2_048);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Sixteen);
            let _writer = encoder.write_header().expect("write PNG header");
        }
        file.flush().expect("flush PNG header");

        // The header describes a 32 MiB frame, so validation must reject it before allocating the output buffer or
        // reading compressed pixels.
        assert!(validate_png(file.path(), 5_000_000, 1024 * 1024).is_err());
    }

    /// An attachment file in a store, where the store looks for it.
    async fn stored_file(directory: &Path, contents: &[u8]) -> (FileAttachmentStore, String, PathBuf) {
        let store = FileAttachmentStore::open(directory)
            .await
            .expect("open attachment store");
        let report_id = ReportId::new();
        let attachment_id = AttachmentId::new();
        let key = format!("reports/{report_id}/{attachment_id}");
        let path = store.report_directory(report_id).join(attachment_id.to_string());
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .expect("create report directory");
        tokio::fs::write(&path, contents).await.expect("write attachment");

        (store, key, path)
    }

    fn diagnostics() -> Vec<u8> {
        "Layout tree:\n  BlockContainer <body> at [0,0] [0+0+0 1104 0+0+0]\n"
            .repeat(2_000)
            .into_bytes()
    }

    #[tokio::test]
    async fn text_that_is_stored_plain_is_read_back_and_compressed_once() {
        let directory = tempfile::tempdir().expect("create attachment root");
        let text = diagnostics();
        let (store, key, path) = stored_file(directory.path(), &text).await;

        // Stored before text was compressed: it reads as it is.
        assert_eq!(store.read(&key).await.expect("read plain text"), text);

        assert!(store.compress_stored_text(&key).await.expect("compress"));
        let stored = tokio::fs::read(&path).await.expect("read stored file");
        assert!(stored.starts_with(&GZIP_MAGIC));
        assert!(stored.len() < text.len() / 10, "{} of {}", stored.len(), text.len());
        assert_eq!(store.read(&key).await.expect("read compressed text"), text);

        // Nothing left to do, and nothing left behind.
        assert!(!store.compress_stored_text(&key).await.expect("compress again"));
        assert_eq!(tokio::fs::read(&path).await.expect("read again"), stored);
        let mut siblings = tokio::fs::read_dir(path.parent().unwrap()).await.unwrap();
        assert!(siblings.next_entry().await.unwrap().is_some());
        assert!(siblings.next_entry().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_attachment_that_is_gone_is_not_compressed() {
        let directory = tempfile::tempdir().expect("create attachment root");
        let (store, key, path) = stored_file(directory.path(), b"text").await;
        tokio::fs::remove_file(&path).await.expect("remove attachment");

        assert!(!store.compress_stored_text(&key).await.expect("compress missing"));
    }

    #[tokio::test]
    async fn validated_text_is_stored_compressed_and_images_are_left_alone() {
        let directory = tempfile::tempdir().expect("create attachment root");
        let text = diagnostics();
        let (store, key, path) = stored_file(directory.path(), &text).await;
        let manifest = |media_type: &str, size: usize| -> AttachmentManifest {
            serde_json::from_value(serde_json::json!({
                "id": "diagnostics",
                "name": "diagnostics.txt",
                "media_type": media_type,
                "size": size,
                "sha256": "0".repeat(64),
            }))
            .expect("attachment manifest")
        };
        let limits = IngestionLimits::default();
        let memory = std::sync::Arc::new(Semaphore::new(1_024));

        validate_attachment_file(&path, &manifest("text/plain", text.len()), &limits, memory.clone())
            .await
            .expect("validate text");
        let stored = tokio::fs::read(&path).await.expect("read stored file");
        assert!(stored.starts_with(&GZIP_MAGIC));
        assert_eq!(store.read(&key).await.expect("read text"), text);

        // Text that is not valid is rejected before anything is changed.
        tokio::fs::write(&path, [0xff, 0xfe]).await.expect("write invalid text");
        assert!(
            validate_attachment_file(&path, &manifest("text/plain", 2), &limits, memory.clone())
                .await
                .is_err()
        );
        assert_eq!(tokio::fs::read(&path).await.expect("read invalid text"), [0xff, 0xfe]);

        // An image is not text, so it stays as it was uploaded.
        let image = b"\x89PNG not really".to_vec();
        tokio::fs::write(&path, &image).await.expect("write image");
        let _ = validate_attachment_file(&path, &manifest("image/png", image.len()), &limits, memory).await;
        assert_eq!(tokio::fs::read(&path).await.expect("read image"), image);
    }

    #[tokio::test]
    async fn a_stored_file_that_claims_too_much_is_not_read() {
        let directory = tempfile::tempdir().expect("create attachment root");
        let (store, key, path) = stored_file(directory.path(), b"x").await;
        let bomb = {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            let chunk = vec![b'a'; 1024 * 1024];
            for _ in 0..=64 {
                encoder.write_all(&chunk).expect("compress chunk");
            }
            encoder.finish().expect("finish compression")
        };
        tokio::fs::write(&path, bomb).await.expect("write bomb");

        assert!(store.read(&key).await.is_err());
    }

    fn report_id_at(seconds: u64) -> ReportId {
        ReportId(uuid::Uuid::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            seconds,
            0,
        )))
    }

    #[test]
    fn reports_are_grouped_by_the_utc_day_they_arrived() {
        // 2026-12-11 at 23:59:59 and a second later.
        assert_eq!(report_day(report_id_at(1_797_033_599)), "2026/12/11");
        assert_eq!(report_day(report_id_at(1_797_033_600)), "2026/12/12");
        assert_eq!(report_day(report_id_at(0)), "1970/01/01");

        let store = FileAttachmentStore {
            root: PathBuf::from("/attachments"),
            png_validation_memory: std::sync::Arc::new(Semaphore::new(1)),
        };
        let report_id = report_id_at(1_797_033_599);
        assert_eq!(
            store.report_directory(report_id),
            PathBuf::from(format!("/attachments/reports/2026/12/11/{report_id}"))
        );
    }

    #[tokio::test]
    async fn finalized_reports_are_stored_by_day_and_removed_from_there() {
        let directory = tempfile::tempdir().expect("create attachment root");
        let store = FileAttachmentStore::open(directory.path())
            .await
            .expect("open attachment store");
        let upload_id = UploadId::new();
        let report_id = ReportId::new();
        let attachment_id = AttachmentId::new();

        let mut staging = store.begin_staging(upload_id).await.expect("create staging upload");
        tokio::fs::write(staging.path(attachment_id), b"image")
            .await
            .expect("write staged attachment");
        staging.mark_referenced();
        store.finalize(upload_id, report_id).await.expect("finalize");
        // A retry after the rename finds the report where it went.
        store.finalize(upload_id, report_id).await.expect("finalize again");

        let key = format!("reports/{report_id}/{attachment_id}");
        assert!(
            store
                .report_directory(report_id)
                .join(attachment_id.to_string())
                .is_file()
        );
        assert_eq!(store.read(&key).await.expect("read attachment"), b"image");

        store.remove_report(report_id).await.expect("remove report");
        assert!(!store.report_directory(report_id).exists());
    }

    #[tokio::test]
    async fn legacy_report_directories_are_relocated_and_found_until_they_are() {
        let directory = tempfile::tempdir().expect("create attachment root");
        let store = FileAttachmentStore::open(directory.path())
            .await
            .expect("open attachment store");
        let reports = directory.path().join("reports");
        let earlier = report_id_at(1_797_033_599);
        let later = report_id_at(1_797_033_600);
        let attachment_id = AttachmentId::new();

        for report_id in [earlier, later] {
            let legacy = reports.join(report_id.to_string());
            tokio::fs::create_dir(&legacy).await.expect("create legacy report");
            tokio::fs::write(legacy.join(attachment_id.to_string()), report_id.to_string())
                .await
                .expect("write legacy attachment");
        }
        // Only report directories are moved.
        tokio::fs::write(reports.join(ReportId::new().to_string()), b"")
            .await
            .expect("write stray file");

        let key = |report_id: ReportId| format!("reports/{report_id}/{attachment_id}");
        assert_eq!(
            store.read(&key(earlier)).await.expect("read legacy"),
            earlier.to_string().as_bytes()
        );

        assert_eq!(
            store.relocate_legacy_reports().await.expect("relocate"),
            Relocation {
                moved: 2,
                kept: 0,
                failed: 0
            }
        );
        for report_id in [earlier, later] {
            assert!(!reports.join(report_id.to_string()).exists());
            assert!(store.report_directory(report_id).is_dir());
            assert_eq!(
                store.read(&key(report_id)).await.expect("read relocated"),
                report_id.to_string().as_bytes()
            );
        }
        assert!(reports.join("2026/12/11").join(earlier.to_string()).is_dir());
        assert!(reports.join("2026/12/12").join(later.to_string()).is_dir());

        assert_eq!(
            store.relocate_legacy_reports().await.expect("relocate again"),
            Relocation::default()
        );

        // A report that an older public API stored after the move is still found and removed.
        let straggler = ReportId::new();
        let legacy = reports.join(straggler.to_string());
        tokio::fs::create_dir(&legacy).await.expect("create straggler");
        tokio::fs::write(legacy.join(attachment_id.to_string()), b"late")
            .await
            .expect("write straggler");
        assert_eq!(store.read(&key(straggler)).await.expect("read straggler"), b"late");
        store.remove_report(straggler).await.expect("remove straggler");
        assert!(!legacy.exists());

        // One that is in both places is left for someone to look at, and the one it was is still the one that is read.
        let both = ReportId::new();
        for directory in [reports.join(both.to_string()), store.report_directory(both)] {
            tokio::fs::create_dir_all(&directory).await.expect("create report");
            tokio::fs::write(directory.join(attachment_id.to_string()), directory.to_str().unwrap())
                .await
                .expect("write attachment");
        }
        assert_eq!(
            store.relocate_legacy_reports().await.expect("relocate both"),
            Relocation {
                moved: 0,
                kept: 1,
                failed: 0
            }
        );
        assert_eq!(
            store.read(&key(both)).await.expect("read kept"),
            reports.join(both.to_string()).to_str().unwrap().as_bytes()
        );
        store.remove_report(both).await.expect("remove both");
        assert!(!reports.join(both.to_string()).exists());
        assert!(!store.report_directory(both).exists());
    }

    #[test]
    fn an_attachment_that_moves_while_it_is_looked_for_is_found() {
        let directory = tempfile::tempdir().expect("create attachment root");
        let paths = AttachmentPaths {
            legacy: directory.path().join("legacy/attachment"),
            current: directory.path().join("current/attachment"),
        };
        std::fs::create_dir(directory.path().join("legacy")).expect("create legacy report");
        std::fs::write(&paths.legacy, b"moving").expect("write attachment");

        // The report moves just before the file is opened where it was.
        let contents = paths
            .attempt(|path| {
                if path == paths.legacy {
                    std::fs::rename(directory.path().join("legacy"), directory.path().join("current"))?;
                }
                Ok(std::fs::read(path)?)
            })
            .expect("read moved attachment");
        assert_eq!(contents, b"moving");
    }

    #[tokio::test]
    async fn a_report_that_an_older_public_api_stored_is_finalized_already() {
        let directory = tempfile::tempdir().expect("create attachment root");
        let store = FileAttachmentStore::open(directory.path())
            .await
            .expect("open attachment store");
        let report_id = ReportId::new();
        tokio::fs::create_dir(directory.path().join("reports").join(report_id.to_string()))
            .await
            .expect("create legacy report");

        store
            .finalize(UploadId::new(), report_id)
            .await
            .expect("finalize a report that is stored");
        assert!(!store.report_directory(report_id).exists());
    }

    #[tokio::test]
    async fn dropped_staging_uploads_are_removed() {
        let directory = tempfile::tempdir().expect("create attachment root");
        let store = FileAttachmentStore::open(directory.path())
            .await
            .expect("open attachment store");
        let upload_id = UploadId::new();
        let staging_path = directory.path().join("staging").join(upload_id.to_string());

        let staging = store.begin_staging(upload_id).await.expect("create staging upload");
        assert!(tokio::fs::try_exists(&staging_path).await.unwrap());
        drop(staging);

        for _ in 0..20 {
            if !tokio::fs::try_exists(&staging_path).await.unwrap() {
                return;
            }
            tokio::task::yield_now().await;
        }

        panic!("dropped staging directory still exists");
    }
}
