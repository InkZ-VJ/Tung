//! A small client for one bucket on Amazon S3 or a server with the same API.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use percent_encoding::percent_decode_str;
use reqwest::{Method, Response, StatusCode, Url, header};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

use crate::aws::{self, Profiles, Signing};
use crate::connections::Connection;
use crate::storage::*;

/// Files up to this size are sent in one request, larger ones in parts of it.
const PART: u64 = 8 * 1024 * 1024;
const MAX_PARTS: u64 = 10_000;
/// Used to look up where an Amazon bucket is, and by most other servers.
const DEFAULT_REGION: &str = "us-east-1";

/// What the clients of all buckets share.
#[derive(Clone)]
pub struct Service {
    http: reqwest::Client,
    pub profiles: Profiles,
    /// Regions of Amazon buckets, once looked up.
    regions: Arc<Mutex<HashMap<String, String>>>,
}

impl Service {
    pub fn new(profiles: Profiles) -> Self {
        Self {
            http: http(),
            profiles,
            regions: Arc::default(),
        }
    }

    pub fn client(&self, connection: &Connection) -> Client {
        Client {
            service: self.clone(),
            bucket: connection.bucket.clone(),
            endpoint: connection.endpoint.clone(),
            region: connection.region.clone(),
            profile: connection.profile().to_owned(),
        }
    }
}

#[derive(Clone)]
pub struct Client {
    service: Service,
    bucket: String,
    /// `None` for Amazon S3.
    endpoint: Option<String>,
    region: Option<String>,
    profile: String,
}

#[derive(Default)]
struct Request<'a> {
    method: Method,
    /// Empty for the bucket itself.
    key: &'a str,
    query: Vec<(&'a str, String)>,
    headers: Vec<(header::HeaderName, String)>,
    body: Bytes,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct ListResult {
    is_truncated: bool,
    next_continuation_token: Option<String>,
    encoding_type: Option<String>,
    contents: Vec<Item>,
    common_prefixes: Vec<CommonPrefix>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Item {
    key: String,
    size: u64,
    last_modified: String,
    #[serde(rename = "ETag")]
    etag: String,
    storage_class: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CommonPrefix {
    prefix: String,
}

impl Client {
    /// The bucket's address, and the path below its host.
    fn address(&self, region: &str) -> (String, String) {
        match &self.endpoint {
            Some(endpoint) => {
                let end = endpoint.find("://").map_or(0, |at| at + 3);
                let at = endpoint[end..]
                    .find('/')
                    .map_or(endpoint.len(), |at| end + at);
                let (host, base) = endpoint.split_at(at);
                (host.to_owned(), format!("{base}/{}", self.bucket))
            }
            None => {
                let tld = if region.starts_with("cn-") { ".cn" } else { "" };
                // The certificate covers only names without dots.
                if self.bucket.contains(['.', '_']) {
                    let host = format!("https://s3.{region}.amazonaws.com{tld}");
                    (host, format!("/{}", self.bucket))
                } else {
                    let bucket = &self.bucket;
                    let host = format!("https://{bucket}.s3.{region}.amazonaws.com{tld}");
                    (host, String::new())
                }
            }
        }
    }

    async fn region(&self) -> Result<String> {
        if let Some(region) = &self.region {
            return Ok(region.clone());
        }
        if self.endpoint.is_some() {
            return Ok(DEFAULT_REGION.into());
        }
        let mut regions = self.service.regions.lock().await;
        if let Some(region) = regions.get(&self.bucket) {
            return Ok(region.clone());
        }
        let url = format!("https://s3.{DEFAULT_REGION}.amazonaws.com/{}", self.bucket);
        let region = look_up_region(&self.service.http, &url).await?;
        regions.insert(self.bucket.clone(), region.clone());
        Ok(region)
    }

    /// Sends a request, retrying transient failures. Every request the app
    /// makes can be repeated.
    async fn send(&self, request: Request<'_>) -> Result<Response> {
        // URLs can't carry these, and must not end up at another file.
        if request
            .key
            .split('/')
            .any(|part| part == "." || part == "..")
        {
            return Err(Error::Io(
                "names with a “.” or “..” folder are not supported on S3".into(),
            ));
        }
        let region = self.region().await?;
        let (origin, base) = self.address(&region);
        let path: Vec<String> = request.key.split('/').map(encode).collect();
        let path = format!("{base}/{}", path.join("/"));
        let mut query: Vec<String> = request
            .query
            .iter()
            .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
            .collect();
        query.sort();
        let query = query.join("&");
        let mark = if query.is_empty() { "" } else { "?" };
        let url = Url::parse(&format!("{origin}{path}{mark}{query}"))
            .map_err(|e| Error::Io(format!("bad endpoint: {e}")))?;
        let mut host = url.host_str().unwrap_or_default().to_owned();
        if let Some(port) = url.port() {
            host.push_str(&format!(":{port}"));
        }

        let mut attempt = 1;
        loop {
            let keys = self.service.profiles.keys(&self.profile).await?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let signed = aws::sign(
                &keys,
                &Signing {
                    method: request.method.as_str(),
                    host: &host,
                    path: url.path(),
                    query: &query,
                    region: &region,
                    now,
                    body: &request.body,
                },
            );
            let mut builder = self
                .service
                .http
                .request(request.method.clone(), url.clone());
            for (name, value) in signed {
                builder = builder.header(name, value);
            }
            for (name, value) in &request.headers {
                builder = builder.header(name, value);
            }
            if !matches!(request.method, Method::GET | Method::HEAD) {
                builder = builder.header(header::CONTENT_LENGTH, request.body.len());
            }
            let sent = builder.body(request.body.clone()).send().await;
            let result = match sent {
                Ok(response) => check(response).await,
                Err(e) => Err((e.into(), String::new())),
            };
            let (error, code) = match result {
                Ok(response) => return Ok(response),
                Err(e) => e,
            };
            // Temporary keys can end before the cache lets go of them.
            let stale = matches!(code.as_str(), "ExpiredToken" | "ExpiredTokenException");
            if stale {
                self.service.profiles.invalidate(&self.profile).await;
            }
            if attempt < ATTEMPTS && (retryable(&error) || (stale && attempt == 1)) {
                backoff(attempt).await;
                attempt += 1;
                continue;
            }
            return Err(error);
        }
    }

    async fn head(&self, key: &str) -> Result<Response> {
        self.send(Request {
            method: Method::HEAD,
            key,
            ..Default::default()
        })
        .await
    }

    pub async fn bucket(&self) -> Result<Bucket> {
        #[derive(Deserialize)]
        struct Status {
            #[serde(rename = "Status")]
            status: Option<String>,
        }
        let response = self
            .send(Request {
                query: vec![("versioning", String::new())],
                ..Default::default()
            })
            .await?;
        let state: Status = xml(&response.text().await?)?;
        Ok(Bucket {
            name: self.bucket.clone(),
            location: self.region().await?,
            storage_class: String::new(),
            versioning: Some(Versioning {
                enabled: state.status.as_deref() == Some("Enabled"),
            }),
            soft_delete_policy: None,
        })
    }

    /// See [`Client::list`](crate::storage::Client::list). With `recursive`,
    /// everything below `prefix`.
    pub async fn list(
        &self,
        prefix: &str,
        token: Option<&str>,
        recursive: bool,
    ) -> Result<Listing> {
        let max = if recursive { 1000 } else { PAGE_SIZE };
        self.page(prefix, token, max, recursive).await
    }

    async fn page(
        &self,
        prefix: &str,
        token: Option<&str>,
        max: u32,
        recursive: bool,
    ) -> Result<Listing> {
        let mut query = vec![
            ("list-type", "2".to_owned()),
            ("encoding-type", "url".to_owned()),
            ("max-keys", max.to_string()),
            ("prefix", prefix.to_owned()),
        ];
        if !recursive {
            query.push(("delimiter", "/".to_owned()));
        }
        if let Some(token) = token {
            query.push(("continuation-token", token.to_owned()));
        }
        let response = self
            .send(Request {
                query,
                ..Default::default()
            })
            .await?;
        let page: ListResult = xml(&response.text().await?)?;
        if page.is_truncated && page.next_continuation_token.is_none() {
            return Err(Error::Network(
                "this server does not support listing in pages (ListObjectsV2)".into(),
            ));
        }
        let encoded = page.encoding_type.as_deref() == Some("url");
        let name = |text: String| {
            if encoded {
                percent_decode_str(&text.replace('+', " "))
                    .decode_utf8_lossy()
                    .into_owned()
            } else {
                text
            }
        };
        let object = |item: Item| {
            let name = name(item.key);
            Object {
                size: item.size,
                generation: 0,
                updated: item.last_modified,
                // Listings don't have it, so go by the file name.
                content_type: content_type(Path::new(&name)).into(),
                content_encoding: String::new(),
                storage_class: item.storage_class,
                crc32c: None,
                etag: item.etag,
                name,
            }
        };
        let prefixes = page.common_prefixes.into_iter();
        Ok(Listing {
            prefixes: prefixes.map(|p| name(p.prefix)).collect(),
            objects: page.contents.into_iter().map(object).collect(),
            next_page_token: page.next_continuation_token.filter(|_| page.is_truncated),
        })
    }

    pub async fn list_folders(&self, prefix: &str, token: Option<&str>) -> Result<Listing> {
        let mut page = self.page(prefix, token, 1000, false).await?;
        page.objects.clear();
        Ok(page)
    }

    pub async fn list_all(&self, prefix: &str) -> Result<Vec<Object>> {
        let mut all = Vec::new();
        let mut token = None;
        loop {
            let page = self.list(prefix, token.as_deref(), true).await?;
            all.extend(page.objects);
            token = page.next_page_token;
            if token.is_none() {
                return Ok(all);
            }
        }
    }

    /// Fetches exactly the listed version of an object.
    async fn get(&self, object: &Object, range: Option<String>) -> Result<Response> {
        let mut headers = Vec::new();
        if !object.etag.is_empty() {
            headers.push((header::IF_MATCH, object.etag.clone()));
        }
        if let Some(range) = range {
            headers.push((header::RANGE, range));
        }
        let result = self
            .send(Request {
                key: &object.name,
                headers,
                ..Default::default()
            })
            .await;
        match result {
            Err(Error::Api { status: 412, .. }) => Err(Error::Io(
                "the file changed since it was listed; refresh and try again".into(),
            )),
            other => other,
        }
    }

    pub async fn preview(&self, object: &Object) -> Result<Preview> {
        if object.size == 0 {
            return Ok(Preview::Text {
                text: String::new(),
                truncated: false,
            });
        }
        let range = format!("bytes=0-{}", PREVIEW_BYTES - 1);
        read_preview(self.get(object, Some(range)).await?, object).await
    }

    pub async fn thumbnail(&self, object: &Object) -> Result<Thumbnail> {
        read_thumbnail(self.get(object, None).await?).await
    }

    pub async fn download(
        &self,
        object: &Object,
        dest: &Path,
        overwrite: bool,
        progress: impl Fn(u64),
    ) -> Result<Outcome> {
        if prepare(dest, overwrite).await? == Outcome::Exists {
            return Ok(Outcome::Exists);
        }
        let response = self.get(object, None).await?;
        let verify = |written, _| verify_size(object.size, written);
        save(response, dest, overwrite, progress, verify).await
    }

    /// Uploads a file, in parts when it is large. Every request carries the
    /// SHA-256 of its body, which the server checks.
    pub async fn upload(
        &self,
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
        // Saves sending the whole file, and covers servers that ignore the
        // condition below.
        if !overwrite {
            match self.head(name).await {
                Ok(_) => return Ok(Outcome::Exists),
                Err(Error::Api { status: 404, .. }) => {}
                // Amazon says this for missing files too when listing is not
                // allowed, and does honour the condition.
                Err(Error::Api { status: 403, .. }) if self.endpoint.is_none() => {}
                Err(e) => return Err(e),
            }
        }
        let kind = (header::CONTENT_TYPE, content_type(source).to_owned());

        if size <= PART {
            let body = read_part(&mut file, size).await?;
            let put = |mut headers: Vec<_>| {
                headers.push(kind.clone());
                self.send(Request {
                    method: Method::PUT,
                    key: name,
                    headers,
                    body: body.clone(),
                    ..Default::default()
                })
            };
            let outcome = self.guarded(overwrite, put).await?;
            progress(size);
            return Ok(outcome);
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Started {
            upload_id: String,
        }
        let started = self
            .send(Request {
                method: Method::POST,
                key: name,
                query: vec![("uploads", String::new())],
                headers: vec![kind],
                ..Default::default()
            })
            .await?;
        let started: Started = xml(&started.text().await?)?;
        let mut parts = Parts {
            client: self.clone(),
            key: name.to_owned(),
            id: started.upload_id,
            open: true,
        };
        let mib = 1024 * 1024;
        let part_size = PART.max(size.div_ceil(MAX_PARTS).div_ceil(mib) * mib);
        let mut offset = 0;
        let mut list = String::new();
        let mut count = 0;
        while offset < size {
            count += 1;
            let body = read_part(&mut file, part_size.min(size - offset)).await?;
            offset += body.len() as u64;
            let sent = self
                .send(Request {
                    method: Method::PUT,
                    key: name,
                    query: vec![
                        ("partNumber", count.to_string()),
                        ("uploadId", parts.id.clone()),
                    ],
                    body,
                    ..Default::default()
                })
                .await?;
            let etag = etag(&sent)
                .ok_or_else(|| Error::Network("the server did not confirm a part".into()))?;
            // An ETag is hex in quotes; the quotes are fine in XML text.
            list.push_str(&format!(
                "<Part><PartNumber>{count}</PartNumber><ETag>{etag}</ETag></Part>"
            ));
            progress(offset);
        }
        let body: Bytes =
            format!("<CompleteMultipartUpload>{list}</CompleteMultipartUpload>").into();
        let complete = async |headers| {
            let response = self
                .send(Request {
                    method: Method::POST,
                    key: name,
                    query: vec![("uploadId", parts.id.clone())],
                    headers,
                    body: body.clone(),
                })
                .await?;
            // Errors can still arrive after a success status.
            let text = response.text().await?;
            match failure(&text) {
                Some((_, message)) => Err(Error::Api {
                    status: 500,
                    message,
                }),
                None => Ok(()),
            }
        };
        let outcome = match self.guarded(overwrite, complete).await {
            // The upload is gone when a first try did succeed but its answer
            // was lost.
            Err(Error::Api { status: 404, .. }) if self.landed(name, size, count).await => {
                Outcome::Done
            }
            other => other?,
        };
        parts.open = outcome == Outcome::Exists;
        Ok(outcome)
    }

    /// Runs a request that creates an object. Without `overwrite` the server
    /// is asked to refuse replacing an existing one, so there is no
    /// check-then-write race.
    async fn guarded<T, F: Future<Output = Result<T>>>(
        &self,
        overwrite: bool,
        create: impl Fn(Vec<(header::HeaderName, String)>) -> F,
    ) -> Result<Outcome> {
        if !overwrite {
            match create(vec![(header::IF_NONE_MATCH, "*".to_owned())]).await {
                Err(Error::Api { status: 412, .. }) => return Ok(Outcome::Exists),
                // Not every compatible server knows conditions. The check
                // before the upload has to do there.
                Err(Error::Api { status: 501, .. }) if self.endpoint.is_some() => {}
                other => return other.map(|_| Outcome::Done),
            }
        }
        create(Vec::new()).await.map(|_| Outcome::Done)
    }

    /// Whether the object is what a finished upload in `parts` looks like.
    async fn landed(&self, name: &str, size: u64, parts: u64) -> bool {
        self.head(name).await.is_ok_and(|r| {
            let length = r.headers().get(header::CONTENT_LENGTH);
            let length = length.and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
            length == Some(size)
                && etag(&r).is_some_and(|e| e.trim_matches('"').ends_with(&format!("-{parts}")))
        })
    }

    pub async fn delete(&self, objects: Vec<Object>, progress: impl FnMut(usize)) -> DeleteReport {
        delete_each(objects, progress, |object| self.delete_one(object)).await
    }

    async fn delete_one(&self, object: Object) -> Result<()> {
        // Compatible servers may ignore the condition, so look first as well.
        if self.endpoint.is_some() && !object.etag.is_empty() {
            let now = etag(&self.head(&object.name).await?);
            if now.is_some_and(|now| now.trim_matches('"') != object.etag.trim_matches('"')) {
                return Err(Error::Api {
                    status: 412,
                    message: String::new(),
                });
            }
        }
        let delete = |headers| {
            self.send(Request {
                method: Method::DELETE,
                key: &object.name,
                headers,
                ..Default::default()
            })
        };
        if !object.etag.is_empty() {
            match delete(vec![(header::IF_MATCH, object.etag.clone())]).await {
                Err(Error::Api { status: 501, .. }) if self.endpoint.is_some() => {}
                other => return other.map(|_| ()),
            }
        }
        delete(Vec::new()).await.map(|_| ())
    }
}

/// An upload in parts. Parts of one that is not finished cost money until they
/// are removed, so do that also when the upload is cancelled.
struct Parts {
    client: Client,
    key: String,
    id: String,
    open: bool,
}

impl Drop for Parts {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (client, key) = (self.client.clone(), std::mem::take(&mut self.key));
            let id = std::mem::take(&mut self.id);
            runtime.spawn(async move {
                let _ = client
                    .send(Request {
                        method: Method::DELETE,
                        key: &key,
                        query: vec![("uploadId", id)],
                        ..Default::default()
                    })
                    .await;
            });
        }
    }
}

/// Amazon names a bucket's region to anyone, whether they may open it or not.
async fn look_up_region(http: &reqwest::Client, url: &str) -> Result<String> {
    let mut attempt = 1;
    let response = loop {
        match http.head(url).send().await {
            Ok(r) if !transient(r.status()) => break r,
            Err(e) if attempt >= ATTEMPTS => return Err(e.into()),
            Ok(r) if attempt >= ATTEMPTS => break r,
            _ => {}
        }
        backoff(attempt).await;
        attempt += 1;
    };
    let region = response.headers().get("x-amz-bucket-region");
    match region.and_then(|v| v.to_str().ok()) {
        Some(region) => Ok(region.to_owned()),
        None if response.status() == StatusCode::NOT_FOUND => Err(Error::Api {
            status: 404,
            message: "The specified bucket does not exist".into(),
        }),
        None => Err(Error::Network(
            "could not find the bucket's region; enter it in the bucket settings".into(),
        )),
    }
}

async fn read_part(file: &mut tokio::fs::File, size: u64) -> Result<Bytes> {
    let mut data = vec![0; size as usize];
    file.read_exact(&mut data)
        .await
        .map_err(|_| Error::Io("the file changed while uploading".into()))?;
    Ok(data.into())
}

fn etag(response: &Response) -> Option<String> {
    let value = response.headers().get(header::ETAG)?;
    Some(value.to_str().ok()?.to_owned())
}

fn xml<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    quick_xml::de::from_str(text)
        .map_err(|e| Error::Network(format!("this server's answer could not be read: {e}")))
}

/// Code and message of an error document.
fn failure(text: &str) -> Option<(String, String)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Body {
        code: String,
        #[serde(default)]
        message: String,
    }
    if !text.contains("<Error") {
        return None;
    }
    let body: Body = quick_xml::de::from_str(text).ok()?;
    let message = if body.message.is_empty() {
        body.code.clone()
    } else {
        body.message
    };
    Some((body.code, message))
}

/// Passes successes on; otherwise the error with its S3 code.
async fn check(response: Response) -> std::result::Result<Response, (Error, String)> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let text = response.text().await.unwrap_or_default();
    let (code, message) = failure(&text).unwrap_or_else(|| {
        let reason = status.canonical_reason().unwrap_or("Request failed");
        (String::new(), reason.to_owned())
    });
    let status = status.as_u16();
    Err((Error::Api { status, message }, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(bucket: &str, endpoint: Option<&str>) -> Client {
        Client {
            service: Service::new(Profiles::new()),
            bucket: bucket.into(),
            endpoint: endpoint.map(Into::into),
            region: None,
            profile: "default".into(),
        }
    }

    #[test]
    fn addresses() {
        let address = |bucket, endpoint, region| client(bucket, endpoint).address(region);
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            address("assets", None, "ap-southeast-1"),
            pair("https://assets.s3.ap-southeast-1.amazonaws.com", "")
        );
        assert_eq!(
            address("a.b", None, "eu-west-1"),
            pair("https://s3.eu-west-1.amazonaws.com", "/a.b")
        );
        assert_eq!(
            address("assets", Some("http://localhost:9000"), "x"),
            pair("http://localhost:9000", "/assets")
        );
        assert_eq!(
            address("assets", Some("https://a.co/storage/v1/s3"), "x"),
            pair("https://a.co", "/storage/v1/s3/assets")
        );
    }

    #[test]
    fn reads_error_documents() {
        let text = "<?xml version=\"1.0\"?><Error><Code>NoSuchKey</Code>\
                    <Message>Gone</Message><Key>a</Key></Error>";
        assert_eq!(failure(text), Some(("NoSuchKey".into(), "Gone".into())));
        assert_eq!(failure("<CompleteMultipartUploadResult/>"), None);
    }
}
