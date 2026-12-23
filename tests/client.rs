#[path = "support/fake_gcs.rs"]
mod fake_gcs;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use bucket_gui::auth::Auth;
use bucket_gui::gcs::{Client, Error, Outcome, Preview};
use fake_gcs::Fake;
use serde_json::json;

async fn setup() -> (Fake, Client) {
    let fake = Fake::default();
    fake.bucket(
        "b",
        json!({"softDeletePolicy": {"retentionDurationSeconds": "604800"}}),
    );
    let base = fake.serve("127.0.0.1:0").await;
    (fake, Client::with_base(Auth::none(), base))
}

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("bucket-gui-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn files(&self) -> Vec<String> {
        let entries = std::fs::read_dir(&self.0).unwrap();
        entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn retries_transient_errors_and_reports_others() {
    let (fake, client) = setup().await;
    fake.0.lock().unwrap().unavailable = 1;
    assert!(client.list("b", "", None, false).await.is_ok());
    assert_eq!(
        client.bucket("b").await.unwrap().soft_delete_days(),
        Some(7)
    );
    match client.list("forbidden", "", None, false).await {
        Err(Error::Api {
            status: 403,
            message,
        }) => assert!(message.contains("objects.list")),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn thumbnails_are_scaled_and_bad_images_rejected() {
    let (fake, client) = setup().await;
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(2000, 1000)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    fake.put("b", "ok.png", "image/png", png.into_inner());
    fake.put("b", "zbad.png", "image/png", "not an image");
    let objects = client.list_all("b", "").await.unwrap();
    assert!(objects.iter().all(|o| o.has_thumbnail()));
    let t = client.thumbnail("b", &objects[0]).await.unwrap();
    assert_eq!((t.width, t.height), (2000, 1000));
    assert!(client.thumbnail("b", &objects[1]).await.is_err());
}

#[tokio::test]
async fn lists_folders_and_pages() {
    let (fake, client) = setup().await;
    fake.put("b", "logs/a.txt", "text/plain", "x");
    fake.put("b", "logs/deep/b.txt", "text/plain", "x");
    for i in 0..1200 {
        fake.put("b", &format!("many/{i:04}"), "text/plain", "x");
    }
    let root = client.list("b", "", None, false).await.unwrap();
    assert_eq!(root.prefixes, ["logs/", "many/"]);
    let page = client.list("b", "many/", None, false).await.unwrap();
    assert_eq!(page.objects.len(), 500);
    let token = page.next_page_token.unwrap();
    let second = client
        .list("b", "many/", Some(&token), false)
        .await
        .unwrap();
    assert_eq!(second.objects[0].name, "many/0500");
    assert_eq!(client.list_all("b", "many/").await.unwrap().len(), 1200);
    assert_eq!(client.list_all("b", "logs/").await.unwrap().len(), 2);
}

#[tokio::test]
async fn round_trips_awkward_names() {
    let (fake, client) = setup().await;
    let dir = Dir::new();
    let source = dir.0.join("in.json");
    std::fs::write(&source, "{}").unwrap();
    for name in ["a b/ไทย #1?.json", "x%2Fy+z&q=1", "a/../b", "a//b"] {
        let sent = client.upload("b", name, &source, false, |_| {}).await;
        assert_eq!(sent, Ok(Outcome::Done), "{name}");
        assert_eq!(
            fake.get("b", name).unwrap().content_type,
            "application/json"
        );
        let all = client.list_all("b", name).await.unwrap();
        let object = all.iter().find(|o| o.name == name).unwrap();
        let dest = dir.0.join("out.json");
        let got = client.download("b", object, &dest, true, |_| {}).await;
        assert_eq!(got, Ok(Outcome::Done), "{name}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"{}");
        let report = client
            .delete("b", vec![(name.into(), object.generation)], |_| {})
            .await;
        assert_eq!(report.deleted, 1);
        assert!(fake.get("b", name).is_none());
    }
}

#[tokio::test]
async fn resumes_an_interrupted_chunked_upload() {
    let (fake, client) = setup().await;
    let dir = Dir::new();
    let source = dir.0.join("big.bin");
    let data: Vec<u8> = (0..20_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(&source, &data).unwrap();
    fake.0.lock().unwrap().break_next_chunk = true;
    let progress = AtomicU64::new(0);
    let sent = client
        .upload("b", "big.bin", &source, false, |n| {
            assert!(progress.swap(n, Ordering::Relaxed) <= n);
        })
        .await;
    assert_eq!(sent, Ok(Outcome::Done));
    assert_eq!(progress.into_inner(), data.len() as u64);
    assert!(fake.get("b", "big.bin").unwrap().data == data);
}

#[tokio::test]
async fn empty_files_and_no_silent_overwrite() {
    let (fake, client) = setup().await;
    let dir = Dir::new();
    let source = dir.0.join("empty");
    std::fs::write(&source, "").unwrap();
    let up = |overwrite| client.upload("b", "f", &source, overwrite, |_| {});
    assert_eq!(up(false).await, Ok(Outcome::Done));
    fake.put("b", "f", "text/plain", "precious");
    assert_eq!(up(false).await, Ok(Outcome::Exists));
    assert_eq!(fake.get("b", "f").unwrap().data, "precious");

    let object = client.list_all("b", "f").await.unwrap().remove(0);
    let down = |overwrite| client.download("b", &object, &source, overwrite, |_| {});
    assert_eq!(down(false).await, Ok(Outcome::Exists));
    assert_eq!(std::fs::read(&source).unwrap(), b"");
    assert_eq!(down(true).await, Ok(Outcome::Done));
    assert_eq!(std::fs::read(&source).unwrap(), b"precious");

    assert_eq!(up(true).await, Ok(Outcome::Done));
}

#[tokio::test]
async fn corrupt_download_leaves_nothing_behind() {
    let (fake, client) = setup().await;
    let dir = Dir::new();
    fake.put("b", "f", "text/plain", "hello");
    fake.0.lock().unwrap().corrupt_next_download = true;
    let object = client.list_all("b", "f").await.unwrap().remove(0);
    let got = client
        .download("b", &object, &dir.0.join("f"), false, |_| {})
        .await;
    assert!(matches!(got, Err(Error::Corrupt(_))), "{got:?}");
    assert!(dir.files().is_empty());
}

#[tokio::test]
async fn delete_keeps_objects_replaced_since_listing() {
    let (fake, client) = setup().await;
    fake.put("b", "a", "text/plain", "1");
    fake.put("b", "z", "text/plain", "1");
    let listed = client.list_all("b", "").await.unwrap();
    fake.put("b", "z", "text/plain", "newer");
    let targets = listed.into_iter().map(|o| (o.name, o.generation)).collect();
    let report = client.delete("b", targets, |_| {}).await;
    assert_eq!((report.deleted, report.failed.len()), (1, 1));
    assert_eq!(fake.get("b", "z").unwrap().data, "newer");
}

#[tokio::test]
async fn previews_are_cut() {
    let (fake, client) = setup().await;
    fake.put("b", "log", "text/plain", "ก".repeat(50_000));
    let object = client.list_all("b", "log").await.unwrap().remove(0);
    match client.preview("b", &object).await.unwrap() {
        Preview::Text { text, truncated } => {
            assert!(truncated);
            assert_eq!(text.chars().count(), 64 * 1024 / 3);
        }
        Preview::Binary => panic!(),
    }
}
