//! The S3 client against the fake server. To check a real one as well, give it
//! an AWS profile and a bucket for test files:
//!
//!     S3_TEST_ENDPOINT=http://localhost:9000 S3_TEST_BUCKET=test S3_TEST_PROFILE=minio \
//!       cargo test --test s3 real_server

#[path = "support/fake_s3.rs"]
mod fake_s3;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use bucket_gui::aws::Profiles;
use bucket_gui::connections::{Connection, Provider};
use bucket_gui::s3::{Client, Service};
use bucket_gui::storage::{Error, Object, Outcome, Preview};
use fake_s3::Fake;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("bucket-gui-s3-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, data).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn setup(dir: &Dir) -> (Fake, Client) {
    let fake = Fake::default();
    let base = fake.serve().await;
    (fake, client(dir, "bkt", base))
}

fn client(dir: &Dir, bucket: &str, endpoint: String) -> Client {
    let keys = "[default]\naws_access_key_id = a\naws_secret_access_key = b\n";
    let credentials = dir.file("credentials", keys);
    let profiles = Profiles::with_files(dir.0.join("config"), credentials, "no-aws".into());
    let connection = Connection {
        provider: Provider::S3,
        bucket: bucket.into(),
        endpoint: Some(endpoint),
        ..Default::default()
    };
    Service::new(profiles).client(&connection)
}

async fn find(client: &Client, name: &str) -> Object {
    let all = client.list_all(name).await.unwrap();
    all.into_iter().find(|o| o.name == name).expect(name)
}

fn pattern(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i * 7 + i / 251) as u8).collect()
}

/// What every server has to get right.
async fn check_server(client: &Client, prefix: &str) {
    let dir = Dir::new();
    let small = dir.file("in.json", "{\"a\": 1}");
    let dest = dir.0.join("out");
    let quiet = |_| {};

    // Names that are easily mangled on the way there or back.
    for name in ["a b/ไทย #1?.json", "x%2Fy+z&q=1~", "q'(1)*!$,;:@.txt"] {
        let name = format!("{prefix}{name}");
        let sent = client.upload(&name, &small, false, quiet).await;
        assert_eq!(sent, Ok(Outcome::Done), "{name}");
        let object = find(client, &name).await;
        assert_eq!(object.size, 8);
        let got = client.download(&object, &dest, true, quiet).await;
        assert_eq!(got, Ok(Outcome::Done), "{name}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"{\"a\": 1}");
        let again = client.upload(&name, &small, false, quiet).await;
        assert_eq!(again, Ok(Outcome::Exists), "{name}");
    }

    // Files with folders between them.
    let page = client.list(prefix, None, false).await.unwrap();
    assert_eq!(page.prefixes, [format!("{prefix}a b/")]);
    assert_eq!(page.objects.len(), 2);
    let page = client.list_folders(prefix, None).await.unwrap();
    assert!(page.prefixes.len() == 1 && page.objects.is_empty());

    // Sent in parts.
    let data = pattern(20 * 1024 * 1024 + 5);
    let large = dir.file("large.bin", &data);
    let name = format!("{prefix}large.bin");
    let seen = AtomicU64::new(0);
    let progress = |n| seen.store(n, Ordering::Relaxed);
    let sent = client.upload(&name, &large, false, progress).await;
    assert_eq!(sent, Ok(Outcome::Done));
    assert_eq!(seen.load(Ordering::Relaxed), data.len() as u64);
    let first = find(client, &name).await;
    let got = client.download(&first, &dest, true, quiet).await;
    assert_eq!(got, Ok(Outcome::Done));
    assert!(std::fs::read(&dest).unwrap() == data);

    // Replacing, after which the old listing is out of date.
    let text = dir.file("in.txt", "สวัสดี".repeat(10_000));
    let sent = client.upload(&name, &text, true, quiet).await;
    assert_eq!(sent, Ok(Outcome::Done));
    let second = find(client, &name).await;
    assert!(!first.same_version(&second));
    let stale = client.download(&first, &dest, true, quiet).await;
    assert!(matches!(stale, Err(Error::Io(m)) if m.contains("changed")));
    match client.preview(&second).await.unwrap() {
        Preview::Text { text, truncated } => assert!(truncated && text.starts_with("สวัสดี")),
        other => panic!("{other:?}"),
    }
    let report = client.delete(vec![first], |_| {}).await;
    assert_eq!((report.deleted, report.failed.len()), (0, 1));

    let empty = dir.file("empty", "");
    let name = format!("{prefix}empty");
    let sent = client.upload(&name, &empty, false, quiet).await;
    assert_eq!(sent, Ok(Outcome::Done));

    let all = client.list_all(prefix).await.unwrap();
    assert_eq!(all.len(), 5);
    let report = client.delete(all, |_| {}).await;
    assert_eq!((report.deleted, report.failed.len()), (5, 0), "{report:?}");
    assert!(client.list_all(prefix).await.unwrap().is_empty());
}

#[tokio::test]
async fn fake_server() {
    let dir = Dir::new();
    let (fake, client) = setup(&dir).await;
    check_server(&client, "").await;
    let page = dir.file("a.html", "<p>");
    client.upload("a", &page, true, |_| {}).await.unwrap();
    let stored = fake.get("a").unwrap();
    assert_eq!(stored.content_type, "text/html; charset=utf-8");
    fake.0.lock().unwrap().no_conditions = true;
    check_server(&client, "deep/").await;
    assert!(fake.0.lock().unwrap().parts.is_empty());
}

#[tokio::test]
async fn real_server() {
    let Ok(endpoint) = std::env::var("S3_TEST_ENDPOINT") else {
        return;
    };
    let connection = Connection {
        provider: Provider::S3,
        bucket: std::env::var("S3_TEST_BUCKET").unwrap(),
        endpoint: Some(endpoint),
        profile: std::env::var("S3_TEST_PROFILE").ok(),
        ..Default::default()
    };
    let client = Service::new(Profiles::new()).client(&connection.normalised().unwrap());
    // Some servers don't know versioning.
    let info = client.bucket().await.map(|b| b.versioned());
    println!("versioned: {info:?}");
    check_server(&client, &format!("bucket-gui-{}/", std::process::id())).await;
}

#[tokio::test]
async fn pages() {
    let dir = Dir::new();
    let (fake, client) = setup(&dir).await;
    for i in 0..1200 {
        fake.put(&format!("a{i:04}"), "x");
    }
    fake.put("zoo/1", "x");
    let first = client.list("", None, false).await.unwrap();
    assert_eq!(first.objects.len(), 500);
    let token = first.next_page_token;
    let second = client.list("", token.as_deref(), false).await.unwrap();
    assert_eq!(second.objects[0].name, "a0500");
    assert_eq!(client.list_all("").await.unwrap().len(), 1201);
    let folders = client.list_folders("", None).await.unwrap();
    assert!(folders.prefixes.is_empty() && folders.next_page_token.is_some());
}

#[tokio::test]
async fn recovers_and_explains() {
    let dir = Dir::new();
    let (fake, client) = setup(&dir).await;
    fake.0.lock().unwrap().expire = true;
    assert!(
        client.list("", None, false).await.is_ok(),
        "asks for new keys"
    );
    fake.0.lock().unwrap().versioned = true;
    assert!(client.bucket().await.unwrap().versioned());

    // The last request of an upload succeeds, but nobody hears about it.
    let large = dir.file("large.bin", pattern(9 * 1024 * 1024));
    let progress = |n| {
        if n == 9 * 1024 * 1024 {
            fake.0.lock().unwrap().lose_next_answer = true;
        }
    };
    let sent = client.upload("large.bin", &large, true, progress).await;
    assert_eq!(sent, Ok(Outcome::Done));

    fake.put("a/../b", "x");
    let odd = find(&client, "a/../b").await;
    let report = client.delete(vec![odd], |_| {}).await;
    assert!(report.failed[0].1.contains("not supported"));

    let base = fake.serve().await;
    let other = self::client(&dir, "nope", base);
    match other.list("", None, false).await {
        Err(Error::Api {
            status: 404,
            message,
        }) => assert!(message.contains("does not exist")),
        result => panic!("{result:?}"),
    }
}

#[tokio::test]
async fn cancelled_uploads_leave_no_parts() {
    let dir = Dir::new();
    let (fake, client) = setup(&dir).await;
    let large = dir.file("large.bin", vec![0; 40 * 1024 * 1024]);
    let started = tokio::sync::Notify::new();
    tokio::select! {
        _ = client.upload("large.bin", &large, false, |_| started.notify_one()) => panic!(),
        () = started.notified() => {}
    }
    for _ in 0..100 {
        if fake.0.lock().unwrap().parts.is_empty() {
            assert!(fake.get("large.bin").is_none());
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("parts were left behind");
}
