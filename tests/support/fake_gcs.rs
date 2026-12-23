//! An in-memory stand-in for the parts of the GCS JSON API the app calls.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use base64::Engine;
use serde_json::{Value, json};

type Params = Query<HashMap<String, String>>;

#[derive(Clone)]
pub struct Stored {
    pub data: Bytes,
    pub generation: u64,
    pub content_type: String,
    pub updated: String,
}

struct Session {
    bucket: String,
    name: String,
    content_type: String,
    only_new: bool,
    data: Vec<u8>,
}

#[derive(Default)]
pub struct Inner {
    pub buckets: BTreeMap<String, Value>,
    pub objects: BTreeMap<(String, String), Stored>,
    sessions: HashMap<u64, Session>,
    counter: u64,
    /// Keep half of the next chunk, then answer 503.
    pub break_next_chunk: bool,
    /// Flip a byte in the next download.
    pub corrupt_next_download: bool,
    /// Answer this many requests with 503 first.
    pub unavailable: u32,
}

#[derive(Clone, Default)]
pub struct Fake(pub Arc<Mutex<Inner>>);

impl Fake {
    pub fn bucket(&self, name: &str, extra: Value) {
        let mut b =
            json!({"name": name, "location": "ASIA-SOUTHEAST1", "storageClass": "STANDARD"});
        b.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.0.lock().unwrap().buckets.insert(name.into(), b);
    }

    pub fn put(&self, bucket: &str, name: &str, content_type: &str, data: impl Into<Bytes>) {
        let mut inner = self.0.lock().unwrap();
        inner.store(bucket, name, content_type, data.into());
    }

    pub fn get(&self, bucket: &str, name: &str) -> Option<Stored> {
        let key = (bucket.to_owned(), name.to_owned());
        self.0.lock().unwrap().objects.get(&key).cloned()
    }

    /// Starts serving and returns the base URL.
    pub async fn serve(&self, address: &str) -> String {
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/storage/v1/b/{bucket}", get(get_bucket))
            .route("/storage/v1/b/{bucket}/o", get(list_objects))
            .route(
                "/storage/v1/b/{bucket}/o/{object}",
                get(download).delete(delete),
            )
            .route("/upload/storage/v1/b/{bucket}/o", post(start_upload))
            .route("/session/{id}", put(chunk))
            .layer(DefaultBodyLimit::disable())
            .with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }
}

impl Inner {
    fn store(&mut self, bucket: &str, name: &str, content_type: &str, data: Bytes) {
        self.counter += 1;
        let minute = self.counter % 60;
        self.objects.insert(
            (bucket.into(), name.into()),
            Stored {
                data,
                generation: 1_700_000_000_000_000 + self.counter,
                content_type: content_type.into(),
                updated: format!("2026-12-22T06:{minute:02}:00.000Z"),
            },
        );
    }

    fn describe(&self, bucket: &str, name: &str) -> Value {
        let o = &self.objects[&(bucket.to_owned(), name.to_owned())];
        let crc = crc32c::crc32c(&o.data).to_be_bytes();
        json!({
            "name": name,
            "size": o.data.len().to_string(),
            "generation": o.generation.to_string(),
            "updated": o.updated,
            "contentType": o.content_type,
            "storageClass": "STANDARD",
            "crc32c": base64::prelude::BASE64_STANDARD.encode(crc),
        })
    }
}

fn fail(status: u16, message: &str) -> Response {
    let body = json!({"error": {"code": status, "message": message}});
    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
}

async fn get_bucket(State(fake): State<Fake>, Path(name): Path<String>) -> Response {
    match fake.0.lock().unwrap().buckets.get(&name) {
        Some(b) => axum::Json(b.clone()).into_response(),
        None => fail(404, "The specified bucket does not exist."),
    }
}

async fn list_objects(
    State(fake): State<Fake>,
    Path(bucket): Path<String>,
    Query(q): Params,
) -> Response {
    let mut inner = fake.0.lock().unwrap();
    if inner.unavailable > 0 {
        inner.unavailable -= 1;
        return fail(503, "try later");
    }
    if bucket == "forbidden" {
        return fail(403, "po@p does not have storage.objects.list access.");
    }
    if !inner.buckets.contains_key(&bucket) {
        return fail(404, "The specified bucket does not exist.");
    }
    let prefix = q.get("prefix").map_or("", String::as_str);
    let mut entries: BTreeSet<(String, bool)> = BTreeSet::new();
    for (b, name) in inner.objects.keys() {
        let Some(rest) = name.strip_prefix(prefix).filter(|_| *b == bucket) else {
            continue;
        };
        match (q.get("delimiter"), rest.find('/')) {
            (Some(_), Some(at)) => entries.insert((format!("{prefix}{}", &rest[..=at]), true)),
            _ => entries.insert((name.clone(), false)),
        };
    }
    let start: usize = q.get("pageToken").map_or(0, |t| t.parse().unwrap());
    let max: usize = q["maxResults"].parse().unwrap();
    let total = entries.len();
    let page: Vec<_> = entries.into_iter().skip(start).take(max).collect();
    let prefixes: Vec<_> = page.iter().filter(|e| e.1).map(|e| &e.0).collect();
    let items: Vec<_> = page
        .iter()
        .filter(|e| !e.1)
        .map(|e| inner.describe(&bucket, &e.0))
        .collect();
    let mut body = json!({"prefixes": prefixes, "items": items});
    if q.get("fields").is_some_and(|f| !f.contains("items")) {
        body.as_object_mut().unwrap().remove("items");
    }
    if start + max < total {
        body["nextPageToken"] = json!((start + max).to_string());
    }
    axum::Json(body).into_response()
}

async fn download(
    State(fake): State<Fake>,
    Path((bucket, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let mut inner = fake.0.lock().unwrap();
    let Some(object) = inner.objects.get(&(bucket, name)).cloned() else {
        return fail(404, "No such object");
    };
    if let Some(range) = headers.get("range") {
        let range = range.to_str().unwrap().trim_start_matches("bytes=");
        let (from, to) = range.split_once('-').unwrap();
        let from: usize = from.parse().unwrap();
        let to = (to.parse::<usize>().unwrap() + 1).min(object.data.len());
        return (StatusCode::PARTIAL_CONTENT, object.data.slice(from..to)).into_response();
    }
    let mut data = object.data.to_vec();
    if std::mem::take(&mut inner.corrupt_next_download) {
        data[0] ^= 1;
    }
    data.into_response()
}

async fn delete(
    State(fake): State<Fake>,
    Path(key): Path<(String, String)>,
    Query(q): Params,
) -> Response {
    let mut inner = fake.0.lock().unwrap();
    let Some(object) = inner.objects.get(&key) else {
        return fail(404, "No such object");
    };
    if q["ifGenerationMatch"] != object.generation.to_string() {
        return fail(
            412,
            "At least one of the pre-conditions you specified did not hold.",
        );
    }
    inner.objects.remove(&key);
    StatusCode::NO_CONTENT.into_response()
}

async fn start_upload(
    State(fake): State<Fake>,
    Path(bucket): Path<String>,
    Query(q): Params,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let mut inner = fake.0.lock().unwrap();
    inner.counter += 1;
    let id = inner.counter;
    inner.sessions.insert(
        id,
        Session {
            bucket,
            name: q["name"].clone(),
            content_type: body["contentType"].as_str().unwrap().into(),
            only_new: q.get("ifGenerationMatch").is_some_and(|g| g == "0"),
            data: Vec::new(),
        },
    );
    let host = headers["host"].to_str().unwrap();
    [("location", format!("http://{host}/session/{id}"))].into_response()
}

async fn chunk(
    State(fake): State<Fake>,
    Path(id): Path<u64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut inner = fake.0.lock().unwrap();
    let broken = !body.is_empty() && std::mem::take(&mut inner.break_next_chunk);
    let range = headers["content-range"].to_str().unwrap();
    let (range, total) = range.trim_start_matches("bytes ").split_once('/').unwrap();
    let total: usize = total.parse().unwrap();
    let session = inner.sessions.get_mut(&id).unwrap();
    if let Some((from, _)) = range.split_once('-') {
        assert_eq!(from.parse::<usize>().unwrap(), session.data.len());
        let keep = if broken { body.len() / 2 } else { body.len() };
        session.data.extend_from_slice(&body[..keep]);
    }
    if broken {
        return fail(503, "backend error");
    }
    if session.data.len() < total {
        let mut response = StatusCode::PERMANENT_REDIRECT.into_response();
        if !session.data.is_empty() {
            let range = format!("bytes=0-{}", session.data.len() - 1);
            response
                .headers_mut()
                .insert("range", range.parse().unwrap());
        }
        return response;
    }
    let s = inner.sessions.remove(&id).unwrap();
    let key = (s.bucket.clone(), s.name.clone());
    if s.only_new && inner.objects.contains_key(&key) {
        return fail(
            412,
            "At least one of the pre-conditions you specified did not hold.",
        );
    }
    inner.store(&s.bucket, &s.name, &s.content_type, s.data.into());
    axum::Json(inner.describe(&s.bucket, &s.name)).into_response()
}
