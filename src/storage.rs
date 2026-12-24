//! What every storage provider has in common, and the choice between them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::{StreamExt, TryStreamExt};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Response, StatusCode};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::auth::chain;
use crate::{gcs, s3};

pub const PAGE_SIZE: u32 = 500;
pub const PREVIEW_BYTES: usize = 64 * 1024;
/// Larger images are not fetched just to be shown.
pub const IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub(crate) const THUMBNAIL: u32 = 640;
pub(crate) const ATTEMPTS: u32 = 4;
const DELETE_CONCURRENCY: usize = 16;

pub(crate) const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub(crate) fn encode(s: &str) -> String {
    utf8_percent_encode(s, SEGMENT).to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// There is no usable sign-in or access key.
    Auth(String),
    /// The AWS sign-in of this profile has ended and can be renewed.
    AwsLogin(String),
    Api {
        status: u16,
        message: String,
    },
    Network(String),
    Io(String),
    Corrupt(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Auth(m) => write!(f, "{m}"),
            Error::AwsLogin(profile) => write!(
                f,
                "The AWS sign-in of profile “{profile}” has expired. Run: aws sso login --profile {profile}"
            ),
            Error::Api { status, message } => write!(f, "{message} (HTTP {status})"),
            Error::Network(m) => write!(f, "Network error: {m}"),
            Error::Io(m) => write!(f, "{m}"),
            Error::Corrupt(m) => write!(f, "Integrity check failed: {m}"),
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        // The URL can be a resumable session URI, which is a credential.
        Error::Network(chain(&e.without_url()))
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bucket {
    pub name: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub storage_class: String,
    pub versioning: Option<Versioning>,
    pub soft_delete_policy: Option<SoftDelete>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Versioning {
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SoftDelete {
    #[serde(default, deserialize_with = "number")]
    pub retention_duration_seconds: u64,
}

impl Object {
    pub fn has_thumbnail(&self) -> bool {
        const TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
        TYPES.contains(&self.content_type.as_str()) && (1..=IMAGE_BYTES).contains(&self.size)
    }

    /// Whether both are the same upload of the same file.
    pub fn same_version(&self, other: &Object) -> bool {
        self.name == other.name && self.generation == other.generation && self.etag == other.etag
    }
}

impl Bucket {
    pub fn soft_delete_days(&self) -> Option<u64> {
        let secs = self.soft_delete_policy.as_ref()?.retention_duration_seconds;
        (secs > 0).then(|| secs.div_ceil(86_400))
    }

    pub fn versioned(&self) -> bool {
        self.versioning.as_ref().is_some_and(|v| v.enabled)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Object {
    pub name: String,
    #[serde(default, deserialize_with = "number")]
    pub size: u64,
    #[serde(default, deserialize_with = "number")]
    pub generation: u64,
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub content_encoding: String,
    #[serde(default)]
    pub storage_class: String,
    pub crc32c: Option<String>,
    /// S3 only, where it plays the part of `generation`.
    #[serde(skip)]
    pub etag: String,
}

/// The API sends 64-bit integers as JSON strings.
fn number<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Text(String),
        Number(u64),
    }
    match Raw::deserialize(d)? {
        Raw::Text(s) => s.parse().map_err(serde::de::Error::custom),
        Raw::Number(n) => Ok(n),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    #[serde(default)]
    pub prefixes: Vec<String>,
    #[serde(default, rename = "items")]
    pub objects: Vec<Object>,
    pub next_page_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Preview {
    Text { text: String, truncated: bool },
    Binary,
}

#[derive(Debug, Clone)]
pub struct Thumbnail {
    pub pixels: rune::Pixels,
    /// Pixel size of the original.
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// The destination already exists and overwriting was not allowed.
    Exists,
}

#[derive(Debug, Clone, Default)]
pub struct DeleteReport {
    pub deleted: usize,
    pub failed: Vec<(String, String)>,
}

/// One bucket, wherever it is.
#[derive(Clone)]
pub enum Client {
    Gcs(gcs::Client, String),
    S3(s3::Client),
}

impl Client {
    pub async fn bucket(&self) -> Result<Bucket> {
        match self {
            Client::Gcs(c, bucket) => c.bucket(bucket).await,
            Client::S3(c) => c.bucket().await,
        }
    }

    /// One page of a listing: a folder and the names of those inside it.
    pub async fn list(&self, prefix: &str, token: Option<&str>) -> Result<Listing> {
        match self {
            Client::Gcs(c, bucket) => c.list(bucket, prefix, token, false).await,
            Client::S3(c) => c.list(prefix, token, false).await,
        }
    }

    /// One page of only the folders directly below `prefix`. The server still
    /// walks past the files, so a page can be empty and have a successor.
    pub async fn list_folders(&self, prefix: &str, token: Option<&str>) -> Result<Listing> {
        match self {
            Client::Gcs(c, bucket) => c.list_folders(bucket, prefix, token).await,
            Client::S3(c) => c.list_folders(prefix, token).await,
        }
    }

    pub async fn list_all(&self, prefix: &str) -> Result<Vec<Object>> {
        match self {
            Client::Gcs(c, bucket) => c.list_all(bucket, prefix).await,
            Client::S3(c) => c.list_all(prefix).await,
        }
    }

    pub async fn preview(&self, object: &Object) -> Result<Preview> {
        match self {
            Client::Gcs(c, bucket) => c.preview(bucket, object).await,
            Client::S3(c) => c.preview(object).await,
        }
    }

    pub async fn thumbnail(&self, object: &Object) -> Result<Thumbnail> {
        match self {
            Client::Gcs(c, bucket) => c.thumbnail(bucket, object).await,
            Client::S3(c) => c.thumbnail(object).await,
        }
    }

    pub async fn download(
        &self,
        object: &Object,
        dest: &Path,
        overwrite: bool,
        progress: impl Fn(u64),
    ) -> Result<Outcome> {
        match self {
            Client::Gcs(c, bucket) => c.download(bucket, object, dest, overwrite, progress).await,
            Client::S3(c) => c.download(object, dest, overwrite, progress).await,
        }
    }

    pub async fn upload(
        &self,
        name: &str,
        source: &Path,
        overwrite: bool,
        progress: impl Fn(u64),
    ) -> Result<Outcome> {
        match self {
            Client::Gcs(c, bucket) => c.upload(bucket, name, source, overwrite, progress).await,
            Client::S3(c) => c.upload(name, source, overwrite, progress).await,
        }
    }

    /// Deletes exactly the versions given; an object replaced since it was
    /// listed is left alone and reported.
    pub async fn delete(&self, objects: Vec<Object>, progress: impl FnMut(usize)) -> DeleteReport {
        match self {
            Client::Gcs(c, bucket) => c.delete(bucket, objects, progress).await,
            Client::S3(c) => c.delete(objects, progress).await,
        }
    }
}

// Shared by the providers

pub(crate) fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        // GCS uses 308 for "resume incomplete", and S3 requests are signed for one host.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("bucket-gui/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("HTTP client")
}

pub(crate) fn transient(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || (status.is_server_error() && status != StatusCode::NOT_IMPLEMENTED)
}

pub(crate) fn retryable(e: &Error) -> bool {
    match e {
        Error::Network(_) => true,
        Error::Api { status, .. } => StatusCode::from_u16(*status).is_ok_and(transient),
        _ => false,
    }
}

pub(crate) async fn backoff(attempt: u32) {
    tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
}

/// Reads the start of a file for the text preview.
pub(crate) async fn read_preview(response: Response, object: &Object) -> Result<Preview> {
    let mut data = Vec::new();
    let mut stream = response.bytes_stream();
    // The range is ignored for gzip objects decompressed by the server.
    while data.len() <= PREVIEW_BYTES
        && let Some(chunk) = stream.try_next().await?
    {
        data.extend_from_slice(&chunk);
    }
    let truncated = data.len() > PREVIEW_BYTES
        || (object.content_encoding != "gzip" && object.size > data.len() as u64);
    data.truncate(PREVIEW_BYTES);
    Ok(decode_preview(&data, truncated))
}

/// Decodes an image and scales it down for display.
pub(crate) async fn read_thumbnail(response: Response) -> Result<Thumbnail> {
    let mut data = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.try_next().await? {
        data.extend_from_slice(&chunk);
        if data.len() as u64 > IMAGE_BYTES {
            return Err(Error::Io("the image is too large to preview".into()));
        }
    }
    tokio::task::spawn_blocking(move || decode_image(&data))
        .await
        .map_err(|e| Error::Io(e.to_string()))?
        .map_err(|e| Error::Io(e.to_string()))
}

/// Whether a download may go to `dest`, whose folder is created.
pub(crate) async fn prepare(dest: &Path, overwrite: bool) -> Result<Outcome> {
    if !overwrite && tokio::fs::try_exists(dest).await? {
        return Ok(Outcome::Exists);
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    Ok(Outcome::Done)
}

/// Streams a file to `dest` through a temporary file next to it. `verify` gets
/// the size and crc32c of what arrived, before anything is put in place.
pub(crate) async fn save(
    response: Response,
    dest: &Path,
    overwrite: bool,
    progress: impl Fn(u64),
    verify: impl FnOnce(u64, u32) -> Result<()>,
) -> Result<Outcome> {
    let temp = TempFile::beside(dest);
    let mut file = tokio::fs::File::create_new(&temp.0).await?;
    let mut written = 0u64;
    let mut crc = 0u32;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.try_next().await? {
        file.write_all(&chunk).await?;
        crc = crc32c::crc32c_append(crc, &chunk);
        written += chunk.len() as u64;
        progress(written);
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    verify(written, crc)?;
    if !overwrite && tokio::fs::try_exists(dest).await? {
        return Ok(Outcome::Exists);
    }
    tokio::fs::rename(&temp.0, dest).await?;
    Ok(Outcome::Done)
}

pub(crate) fn verify_size(expected: u64, written: u64) -> Result<()> {
    if written == expected {
        Ok(())
    } else {
        Err(Error::Corrupt(format!("got {written} of {expected} bytes")))
    }
}

/// Runs `delete` for many objects at a time and collects the outcome.
pub(crate) async fn delete_each<F: Future<Output = Result<()>>>(
    objects: Vec<Object>,
    mut progress: impl FnMut(usize),
    delete: impl Fn(Object) -> F,
) -> DeleteReport {
    let mut report = DeleteReport::default();
    let mut results = futures::stream::iter(objects.into_iter().map(|object| {
        let name = object.name.clone();
        let work = delete(object);
        async move { (name, work.await) }
    }))
    .buffer_unordered(DELETE_CONCURRENCY);
    while let Some((name, result)) = results.next().await {
        match result {
            // 404: already gone, possibly through a retried request.
            Ok(()) | Err(Error::Api { status: 404, .. }) => report.deleted += 1,
            Err(Error::Api { status: 412, .. }) => report
                .failed
                .push((name, "changed since it was listed; kept".into())),
            Err(e) => report.failed.push((name, e.to_string())),
        }
        progress(report.deleted + report.failed.len());
    }
    report
}

fn decode_image(data: &[u8]) -> image::ImageResult<Thumbnail> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    reader.limits(limits);
    let full = reader.decode()?;
    let (width, height) = (full.width(), full.height());
    let small = if width.max(height) > THUMBNAIL {
        full.thumbnail(THUMBNAIL, THUMBNAIL)
    } else {
        full
    }
    .into_rgba8();
    let pixels = rune::Pixels::from_rgba(small.width(), small.height(), small.into_raw());
    Ok(Thumbnail {
        pixels,
        width,
        height,
    })
}

pub(crate) fn decode_preview(data: &[u8], truncated: bool) -> Preview {
    let text = match std::str::from_utf8(data) {
        Ok(text) => text,
        // The cut may have landed inside a multi-byte character.
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&data[..e.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return Preview::Binary,
    };
    if text.contains('\0') {
        return Preview::Binary;
    }
    Preview::Text {
        text: text.to_owned(),
        truncated,
    }
}

/// Removes itself unless it was renamed into place, also on cancellation.
pub(crate) struct TempFile(pub(crate) PathBuf);

impl TempFile {
    pub(crate) fn beside(dest: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        // Not derived from the name, which may already be at the length limit.
        dest.with_file_name(format!(".bucket-gui-{}-{n}.part", std::process::id()))
            .into()
    }
}

impl From<PathBuf> for TempFile {
    fn from(path: PathBuf) -> Self {
        Self(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) fn content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "log" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "wasm" => "application/wasm",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_object_names_as_one_segment() {
        assert_eq!(encode("a/b c?#%.txt"), "a%2Fb%20c%3F%23%25.txt");
    }

    #[test]
    fn preview_handles_split_characters_and_binary() {
        let thai = "ไทย".as_bytes();
        assert_eq!(
            decode_preview(&thai[..4], true),
            Preview::Text {
                text: "ไ".into(),
                truncated: true
            }
        );
        assert_eq!(decode_preview(&thai[..4], false), Preview::Binary);
        assert_eq!(decode_preview(b"a\0b", false), Preview::Binary);
    }
}
