//! A small client for the parts of the Cloud Storage JSON API the app uses.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Method, RequestBuilder, Response, StatusCode, header};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::auth::{self, Auth};

pub const PAGE_SIZE: u32 = 500;
pub const PREVIEW_BYTES: usize = 64 * 1024;
/// Larger images are not fetched just to be shown.
pub const IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const THUMBNAIL: u32 = 640;
/// Resumable chunks must be a multiple of 256 KiB.
const CHUNK: usize = 8 * 1024 * 1024;
const ATTEMPTS: u32 = 4;
const DELETE_CONCURRENCY: usize = 16;

pub(crate) const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn encode(s: &str) -> String {
    utf8_percent_encode(s, SEGMENT).to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// There is no usable Google sign-in.
    Auth(String),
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
        Error::Network(auth::chain(&e.without_url()))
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
    pub handle: iced::widget::image::Handle,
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

const OBJECT_FIELDS: &str =
    "name,size,generation,updated,contentType,contentEncoding,storageClass,crc32c";

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    auth: Auth,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    /// Uses the gcloud login, or the emulator when one is configured.
    pub fn new() -> Self {
        match auth::emulator_host() {
            Some(base) => Self::with_base(Auth::none(), base),
            None => Self::with_base(Auth::gcloud(), "https://storage.googleapis.com".into()),
        }
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    pub fn with_base(auth: Auth, base: String) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            // 308 means "resume incomplete" here, not a redirect.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("bucket-gui/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("HTTP client");
        Self { http, base, auth }
    }

    fn object_url(&self, bucket: &str, object: &str) -> String {
        format!(
            "{}/storage/v1/b/{}/o/{}",
            self.base,
            encode(bucket),
            encode(object)
        )
    }

    /// Sends an idempotent request, retrying transient failures.
    async fn send(&self, build: impl Fn() -> RequestBuilder) -> Result<Response> {
        let mut attempt = 1;
        loop {
            let headers = self.auth.headers().await.map_err(Error::Auth)?;
            let result = build().headers(headers).send().await;
            let retry = match &result {
                Ok(r) if r.status() == StatusCode::UNAUTHORIZED => {
                    self.auth.invalidate().await;
                    attempt == 1
                }
                Ok(r) => transient(r.status()),
                Err(_) => true,
            };
            if retry && attempt < ATTEMPTS {
                backoff(attempt).await;
                attempt += 1;
                continue;
            }
            return check(result?).await;
        }
    }

    pub async fn bucket(&self, name: &str) -> Result<Bucket> {
        let url = format!("{}/storage/v1/b/{}", self.base, encode(name));
        Ok(self.send(|| self.http.get(&url)).await?.json().await?)
    }

    /// One page of a listing. With `recursive`, everything below `prefix`;
    /// otherwise one level, with deeper names grouped into `prefixes`.
    pub async fn list(
        &self,
        bucket: &str,
        prefix: &str,
        token: Option<&str>,
        recursive: bool,
    ) -> Result<Listing> {
        let url = format!("{}/storage/v1/b/{}/o", self.base, encode(bucket));
        let fields = format!("nextPageToken,prefixes,items({OBJECT_FIELDS})");
        let max = if recursive { 1000 } else { PAGE_SIZE }.to_string();
        let mut query = vec![
            ("prefix", prefix),
            ("maxResults", &max),
            ("fields", &fields),
        ];
        if !recursive {
            query.push(("delimiter", "/"));
        }
        if let Some(t) = token {
            query.push(("pageToken", t));
        }
        Ok(self
            .send(|| self.http.get(&url).query(&query))
            .await?
            .json()
            .await?)
    }

    /// One page of only the folders directly below `prefix`. The server still
    /// walks past the files, so a page can be empty and have a successor.
    pub async fn list_folders(
        &self,
        bucket: &str,
        prefix: &str,
        token: Option<&str>,
    ) -> Result<Listing> {
        let url = format!("{}/storage/v1/b/{}/o", self.base, encode(bucket));
        let mut query = vec![
            ("prefix", prefix),
            ("delimiter", "/"),
            ("maxResults", "1000"),
            ("fields", "nextPageToken,prefixes"),
        ];
        if let Some(t) = token {
            query.push(("pageToken", t));
        }
        let response = self.send(|| self.http.get(&url).query(&query)).await?;
        let mut page: Listing = response.json().await?;
        page.objects.clear();
        Ok(page)
    }

    pub async fn list_all(&self, bucket: &str, prefix: &str) -> Result<Vec<Object>> {
        let mut all = Vec::new();
        let mut token = None;
        loop {
            let page = self.list(bucket, prefix, token.as_deref(), true).await?;
            all.extend(page.objects);
            token = page.next_page_token;
            if token.is_none() {
                return Ok(all);
            }
        }
    }

    pub async fn preview(&self, bucket: &str, object: &Object) -> Result<Preview> {
        if object.size == 0 {
            return Ok(Preview::Text {
                text: String::new(),
                truncated: false,
            });
        }
        let response = self
            .send(|| {
                self.http
                    .get(self.object_url(bucket, &object.name))
                    .query(&[("alt", "media")])
                    .header(header::RANGE, format!("bytes=0-{}", PREVIEW_BYTES - 1))
            })
            .await?;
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
    pub async fn thumbnail(&self, bucket: &str, object: &Object) -> Result<Thumbnail> {
        let response = self
            .send(|| {
                self.http
                    .get(self.object_url(bucket, &object.name))
                    .query(&[("alt", "media")])
            })
            .await?;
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

    /// Streams an object to `dest` through a temporary file next to it.
    pub async fn download(
        &self,
        bucket: &str,
        object: &Object,
        dest: &Path,
        overwrite: bool,
        progress: impl Fn(u64),
    ) -> Result<Outcome> {
        if !overwrite && tokio::fs::try_exists(dest).await? {
            return Ok(Outcome::Exists);
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let response = self
            .send(|| {
                self.http
                    .get(self.object_url(bucket, &object.name))
                    .query(&[
                        ("alt", "media"),
                        ("generation", &object.generation.to_string()),
                    ])
            })
            .await?;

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

        // The server decompresses gzip-encoded objects on the way out, so the
        // stored size and checksum describe different bytes.
        if object.content_encoding != "gzip" {
            if written != object.size {
                return Err(Error::Corrupt(format!(
                    "got {written} of {} bytes",
                    object.size
                )));
            }
            verify_crc(object.crc32c.as_deref(), crc)?;
        }
        if !overwrite && tokio::fs::try_exists(dest).await? {
            return Ok(Outcome::Exists);
        }
        tokio::fs::rename(&temp.0, dest).await?;
        Ok(Outcome::Done)
    }

    /// Resumable upload. Without `overwrite` the server refuses to replace an
    /// existing object, so there is no check-then-write race.
    pub async fn upload(
        &self,
        bucket: &str,
        name: &str,
        source: &Path,
        overwrite: bool,
        progress: impl Fn(u64),
    ) -> Result<Outcome> {
        let mut file = tokio::fs::File::open(source).await?;
        let meta = file.metadata().await?;
        if !meta.is_file() {
            return Err(Error::Io("not a regular file".into()));
        }
        let size = meta.len();

        let url = format!("{}/upload/storage/v1/b/{}/o", self.base, encode(bucket));
        let mut query = vec![("uploadType", "resumable"), ("name", name)];
        if !overwrite {
            query.push(("ifGenerationMatch", "0"));
        }
        let body = serde_json::json!({ "contentType": content_type(source) });
        let started = self
            .send(|| {
                self.http
                    .post(&url)
                    .query(&query)
                    .header("X-Upload-Content-Length", size)
                    .json(&body)
            })
            .await;
        let session = match started {
            Err(Error::Api { status: 412, .. }) => return Ok(Outcome::Exists),
            other => other?
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
                .ok_or_else(|| Error::Network("no upload session returned".into()))?,
        };

        let mut offset = 0u64; // bytes the server has confirmed
        let mut crc = 0u32; // checksum of those bytes
        let mut buffer = Bytes::new(); // bytes from `offset` on, not yet confirmed
        let mut attempt = 1;
        loop {
            if buffer.is_empty() && offset < size {
                let mut chunk = vec![0; CHUNK.min((size - offset) as usize)];
                file.read_exact(&mut chunk)
                    .await
                    .map_err(|_| Error::Io("the file changed while uploading".into()))?;
                buffer = chunk.into();
            }
            let sent = self.put_chunk(&session, buffer.clone(), offset, size).await;
            let state = match sent {
                Ok(state) => state,
                Err(e) if attempt < ATTEMPTS && retryable(&e) => {
                    backoff(attempt).await;
                    attempt += 1;
                    // Ask how much arrived before sending anything again.
                    match self.upload_status(&session, size).await {
                        Ok(state) => state,
                        Err(e) if retryable(&e) => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(Error::Api { status: 412, .. }) => return Ok(Outcome::Exists),
                Err(e) => return Err(e),
            };
            match state {
                UploadState::Complete(object) => {
                    let crc = crc32c::crc32c_append(crc, &buffer);
                    verify_crc(object.crc32c.as_deref(), crc)?;
                    progress(size);
                    return Ok(Outcome::Done);
                }
                UploadState::Received(total) => {
                    let accepted = total
                        .checked_sub(offset)
                        .filter(|n| *n <= buffer.len() as u64)
                        .ok_or_else(|| Error::Network("upload session lost data".into()))?;
                    if accepted > 0 {
                        attempt = 1;
                    } else if attempt >= ATTEMPTS {
                        return Err(Error::Network("the upload is not making progress".into()));
                    } else {
                        attempt += 1;
                    }
                    let confirmed = buffer.split_to(accepted as usize);
                    crc = crc32c::crc32c_append(crc, &confirmed);
                    offset = total;
                    progress(offset);
                }
            }
        }
    }

    async fn put_chunk(
        &self,
        session: &str,
        chunk: Bytes,
        offset: u64,
        size: u64,
    ) -> Result<UploadState> {
        let range = if chunk.is_empty() {
            format!("bytes */{size}")
        } else {
            format!("bytes {offset}-{}/{size}", offset + chunk.len() as u64 - 1)
        };
        // The session URI carries its own authorisation.
        let response = self
            .http
            .request(Method::PUT, session)
            .header(header::CONTENT_LENGTH, chunk.len())
            .header(header::CONTENT_RANGE, range)
            .body(chunk)
            .send()
            .await?;
        if response.status() == StatusCode::PERMANENT_REDIRECT {
            let received = response
                .headers()
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('-').next()?.parse::<u64>().ok())
                .map_or(0, |last| last + 1);
            return Ok(UploadState::Received(received));
        }
        Ok(UploadState::Complete(check(response).await?.json().await?))
    }

    async fn upload_status(&self, session: &str, size: u64) -> Result<UploadState> {
        self.put_chunk(session, Bytes::new(), 0, size).await
    }

    /// Deletes exactly the generations given; an object replaced since it was
    /// listed is left alone and reported.
    pub async fn delete(
        &self,
        bucket: &str,
        objects: Vec<(String, u64)>,
        mut progress: impl FnMut(usize),
    ) -> DeleteReport {
        let mut report = DeleteReport::default();
        let mut results =
            futures::stream::iter(objects.into_iter().map(|(name, generation)| async move {
                let result = self
                    .send(|| {
                        self.http
                            .delete(self.object_url(bucket, &name))
                            .query(&[("ifGenerationMatch", generation)])
                    })
                    .await;
                (name, result)
            }))
            .buffer_unordered(DELETE_CONCURRENCY);
        while let Some((name, result)) = results.next().await {
            match result {
                // 404: already gone, possibly through a retried request.
                Ok(_) | Err(Error::Api { status: 404, .. }) => report.deleted += 1,
                Err(Error::Api { status: 412, .. }) => report
                    .failed
                    .push((name, "changed since it was listed; kept".into())),
                Err(e) => report.failed.push((name, e.to_string())),
            }
            progress(report.deleted + report.failed.len());
        }
        report
    }
}

enum UploadState {
    Complete(Object),
    /// Total bytes stored so far.
    Received(u64),
}

fn transient(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
}

fn retryable(e: &Error) -> bool {
    match e {
        Error::Network(_) => true,
        Error::Api { status, .. } => StatusCode::from_u16(*status).is_ok_and(transient),
        _ => false,
    }
}

async fn backoff(attempt: u32) {
    tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
}

async fn check(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    #[derive(Deserialize)]
    struct Body {
        error: Inner,
    }
    #[derive(Deserialize)]
    struct Inner {
        message: String,
    }
    let text = response.text().await.unwrap_or_default();
    let message = match serde_json::from_str::<Body>(&text) {
        Ok(body) => body.error.message,
        Err(_) if text.trim().is_empty() || text.contains('<') => status
            .canonical_reason()
            .unwrap_or("Request failed")
            .to_owned(),
        Err(_) => text.trim().chars().take(300).collect(),
    };
    Err(Error::Api {
        status: status.as_u16(),
        message,
    })
}

fn verify_crc(expected: Option<&str>, actual: u32) -> Result<()> {
    let actual = base64::prelude::BASE64_STANDARD.encode(actual.to_be_bytes());
    match expected {
        Some(e) if e != actual => Err(Error::Corrupt(format!(
            "crc32c is {actual}, the server has {e}"
        ))),
        _ => Ok(()),
    }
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
    let handle =
        iced::widget::image::Handle::from_rgba(small.width(), small.height(), small.into_raw());
    Ok(Thumbnail {
        handle,
        width,
        height,
    })
}

fn decode_preview(data: &[u8], truncated: bool) -> Preview {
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
struct TempFile(PathBuf);

impl TempFile {
    fn beside(dest: &Path) -> Self {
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

fn content_type(path: &Path) -> &'static str {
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
