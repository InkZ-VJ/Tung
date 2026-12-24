//! An in-memory stand-in for the parts of the S3 API the app calls. It does
//! not check signatures.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;

#[derive(Clone)]
pub struct Stored {
    pub data: Bytes,
    pub etag: String,
    pub content_type: String,
}

#[derive(Default)]
pub struct Inner {
    /// The one bucket's content.
    pub objects: BTreeMap<String, Stored>,
    pub parts: HashMap<String, BTreeMap<u32, Bytes>>,
    pub versioned: bool,
    /// Do the next change, but answer 503.
    pub lose_next_answer: bool,
    /// Refuse the next request as if the key had run out.
    pub expire: bool,
    /// Answer 501 to conditions on changes, as simpler servers do.
    pub no_conditions: bool,
    counter: u64,
}

#[derive(Clone, Default)]
pub struct Fake(pub Arc<Mutex<Inner>>);

impl Fake {
    pub fn put(&self, name: &str, data: impl Into<Bytes>) {
        self.0.lock().unwrap().store(name, "", data.into(), "");
    }

    pub fn get(&self, name: &str) -> Option<Stored> {
        self.0.lock().unwrap().objects.get(name).cloned()
    }

    /// Serves the bucket at the returned address plus `/bkt`.
    pub async fn serve(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/bkt/", any(bucket))
            .route("/bkt/{*key}", any(object))
            .fallback(|| async { fail(404, "NoSuchBucket", "The specified bucket does not exist") })
            .layer(DefaultBodyLimit::disable())
            .with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }
}

impl Inner {
    fn store(&mut self, name: &str, content_type: &str, data: Bytes, suffix: &str) {
        let mut hash = DefaultHasher::new();
        data.hash(&mut hash);
        let object = Stored {
            etag: format!("\"{:032x}{suffix}\"", hash.finish()),
            content_type: content_type.into(),
            data,
        };
        self.objects.insert(name.into(), object);
    }
}

fn fail(status: u16, code: &str, message: &str) -> Response {
    let body = format!("<Error><Code>{code}</Code><Message>{message}</Message></Error>");
    (StatusCode::from_u16(status).unwrap(), body).into_response()
}

fn encode(name: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'.')
        .remove(b'-');
    percent_encoding::utf8_percent_encode(name, SET)
        .to_string()
        .replace("%20", "+")
}

type Params = Query<HashMap<String, String>>;

async fn bucket(State(fake): State<Fake>, Query(q): Params) -> Response {
    let mut inner = fake.0.lock().unwrap();
    if std::mem::take(&mut inner.expire) {
        return fail(400, "ExpiredToken", "The provided token has expired.");
    }
    if q.contains_key("versioning") {
        let state = if inner.versioned {
            "<Status>Enabled</Status>"
        } else {
            ""
        };
        return format!("<VersioningConfiguration>{state}</VersioningConfiguration>")
            .into_response();
    }
    let prefix = &q["prefix"];
    let mut entries: BTreeSet<(String, bool)> = BTreeSet::new();
    for name in inner.objects.keys() {
        let Some(rest) = name.strip_prefix(prefix.as_str()) else {
            continue;
        };
        match (q.get("delimiter"), rest.find('/')) {
            (Some(_), Some(at)) => entries.insert((format!("{prefix}{}", &rest[..=at]), true)),
            _ => entries.insert((name.clone(), false)),
        };
    }
    let start: usize = q
        .get("continuation-token")
        .map_or(0, |t| t.parse().unwrap());
    let max: usize = q["max-keys"].parse().unwrap();
    let more = start + max < entries.len();
    let mut body = format!("<IsTruncated>{more}</IsTruncated><EncodingType>url</EncodingType>");
    if more {
        let next = start + max;
        body += &format!("<NextContinuationToken>{next}</NextContinuationToken>");
    }
    for (name, folder) in entries.iter().skip(start).take(max) {
        let key = encode(name);
        body += &if *folder {
            format!("<CommonPrefixes><Prefix>{key}</Prefix></CommonPrefixes>")
        } else {
            let o = &inner.objects[name];
            format!(
                "<Contents><Key>{key}</Key><LastModified>2026-12-22T06:00:00.000Z</LastModified>\
                 <ETag>{}</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
                o.etag.replace('"', "&quot;"),
                o.data.len()
            )
        };
    }
    format!("<ListBucketResult>{body}</ListBucketResult>").into_response()
}

async fn object(
    State(fake): State<Fake>,
    Path(name): Path<String>,
    Query(q): Params,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let header = |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_owned());
    assert!(header("authorization").is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256")));
    let mut inner = fake.0.lock().unwrap();
    let there = inner.objects.get(&name).cloned();
    let upload = q.get("uploadId");
    let condition = header("if-none-match").or_else(|| header("if-match"));
    let changes = !matches!(method, Method::GET | Method::HEAD);
    if changes && condition.is_some() && inner.no_conditions {
        return fail(501, "NotImplemented", "Not implemented");
    }
    let wrong = match &there {
        Some(o) => {
            header("if-none-match").is_some() || header("if-match").is_some_and(|e| e != o.etag)
        }
        None => false,
    };
    if wrong {
        return fail(412, "PreconditionFailed", "A pre-condition did not hold");
    }
    let answer = match (method, upload) {
        (Method::GET | Method::HEAD, _) => {
            let Some(o) = there else {
                return fail(404, "NoSuchKey", "The specified key does not exist.");
            };
            let data = match header("range") {
                Some(range) => {
                    let to: usize = range.rsplit('-').next().unwrap().parse().unwrap();
                    o.data.slice(..(to + 1).min(o.data.len()))
                }
                None => o.data,
            };
            return ([("etag", o.etag)], data).into_response();
        }
        (Method::POST, None) => {
            assert!(q.contains_key("uploads"));
            inner.counter += 1;
            let id = format!("up/{}+", inner.counter);
            inner.parts.insert(id.clone(), BTreeMap::new());
            format!("<R><Bucket>bkt</Bucket><UploadId>{id}</UploadId></R>").into_response()
        }
        (Method::PUT, Some(id)) => {
            let number: u32 = q["partNumber"].parse().unwrap();
            inner.parts.get_mut(id).unwrap().insert(number, body);
            [("etag", format!("\"part{number}\""))].into_response()
        }
        (Method::POST, Some(id)) => {
            let Some(parts) = inner.parts.remove(id) else {
                return fail(404, "NoSuchUpload", "The specified upload does not exist.");
            };
            let list = String::from_utf8(body.to_vec()).unwrap();
            assert_eq!(list.matches("<Part>").count(), parts.len());
            let suffix = format!("-{}", parts.len());
            let data: Vec<u8> = parts.into_values().flatten().collect();
            inner.store(&name, "", data.into(), &suffix);
            "<CompleteMultipartUploadResult/>".into_response()
        }
        (Method::DELETE, Some(id)) => {
            inner.parts.remove(id);
            StatusCode::NO_CONTENT.into_response()
        }
        (Method::PUT, None) => {
            let content_type = header("content-type").unwrap();
            inner.store(&name, &content_type, body, "");
            StatusCode::OK.into_response()
        }
        (Method::DELETE, None) => {
            inner.objects.remove(&name);
            StatusCode::NO_CONTENT.into_response()
        }
        other => panic!("unexpected {other:?}"),
    };
    if changes && std::mem::take(&mut inner.lose_next_answer) {
        return fail(503, "SlowDown", "Please reduce your request rate.");
    }
    answer
}
