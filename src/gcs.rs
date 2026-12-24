//! A small client for the parts of the Cloud Storage JSON API the app uses.

use std::path::Path;

use base64::Engine;
use bytes::Bytes;
use reqwest::{Method, RequestBuilder, Response, StatusCode, header};
use serde::Deserialize;
use tokio::io::AsyncReadExt;

use crate::auth::{self, Auth};
use crate::storage::*;

/// Resumable chunks must be a multiple of 256 KiB.
const CHUNK: usize = 8 * 1024 * 1024;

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
        let http = http();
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
        read_preview(response, object).await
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
        read_thumbnail(response).await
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
        if prepare(dest, overwrite).await? == Outcome::Exists {
            return Ok(Outcome::Exists);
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
        // The server decompresses gzip-encoded objects on the way out, so the
        // stored size and checksum describe different bytes.
        let verify = |written, crc| {
            if object.content_encoding == "gzip" {
                return Ok(());
            }
            verify_size(object.size, written)?;
            verify_crc(object.crc32c.as_deref(), crc)
        };
        save(response, dest, overwrite, progress, verify).await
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
        objects: Vec<Object>,
        progress: impl FnMut(usize),
    ) -> DeleteReport {
        delete_each(objects, progress, async |object| {
            let url = self.object_url(bucket, &object.name);
            let request = || {
                self.http
                    .delete(&url)
                    .query(&[("ifGenerationMatch", object.generation)])
            };
            self.send(request).await.map(|_| ())
        })
        .await
    }
}

enum UploadState {
    Complete(Object),
    /// Total bytes stored so far.
    Received(u64),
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
