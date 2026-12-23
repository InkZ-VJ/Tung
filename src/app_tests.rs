//! Drives whole user flows through `App::update` against the fake server.

#[path = "../tests/support/fake_gcs.rs"]
#[allow(dead_code)]
mod fake_gcs;

use std::path::PathBuf;

use futures::StreamExt;
use futures::stream::SelectAll;
use iced::Task;
use iced_runtime::{Action, task};
use serde_json::json;

use crate::app::{Account, App, Loading, Message, Modal, Status};
use crate::auth::Auth;
use crate::connections::{self, Store, tests::connection};
use crate::gcs::{Client, Error};
use fake_gcs::Fake;

struct Harness {
    app: App,
    base: String,
    fake: Fake,
    tasks: SelectAll<iced_runtime::futures::BoxStream<Action<Message>>>,
    dir: PathBuf,
    config: PathBuf,
}

impl Harness {
    async fn new(name: &str) -> Self {
        let fake = Fake::default();
        fake.bucket("bkt", json!({}));
        fake.bucket("cee", json!({}));
        let base = fake.serve("127.0.0.1:0").await;
        let dir = std::env::temp_dir().join(format!("bucket-gui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.with_extension("config");
        let _ = std::fs::remove_dir_all(&config);
        let (mut store, _) = Store::load(&config);
        store
            .upsert(vec![
                connection("bkt", Some("https://asset.example.com")),
                connection("cee", None),
            ])
            .unwrap();
        let (mut app, _) = App::with_store((store, None));
        app.gcs = Client::with_base(Auth::none(), base.clone());
        Self {
            app,
            base,
            fake,
            tasks: SelectAll::new(),
            dir,
            config,
        }
    }

    fn send(&mut self, message: Message) {
        let task: Task<Message> = self.app.update(message);
        if let Some(stream) = task::into_stream(task) {
            self.tasks.push(stream);
        }
    }

    /// Handles results until `stop` holds or nothing is left to do.
    async fn run_until(&mut self, stop: impl Fn(&App) -> bool) {
        while !stop(&self.app) {
            match self.tasks.next().await {
                Some(Action::Output(message)) => self.send(message),
                Some(_) => {}
                None => return,
            }
        }
    }

    async fn settle(&mut self) {
        self.run_until(|_| false).await;
    }

    fn statuses(&self) -> Vec<Status> {
        let transfers = self.app.transfers.values();
        transfers.map(|t| t.status.clone()).collect()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_dir_all(&self.config);
    }
}

#[tokio::test]
async fn drop_upload_replace() {
    let mut h = Harness::new("upload").await;
    h.fake.put("bkt", "in/f3", "text/plain", "old");
    h.send(Message::Open("bkt".into(), "in/".into()));
    h.settle().await;
    for i in 0..10 {
        let path = h.dir.join(format!("f{i}"));
        std::fs::write(&path, "new").unwrap();
        h.send(Message::FileDropped(path));
    }
    h.send(Message::ConfirmDrop);
    h.settle().await;
    let exists = h.statuses().iter().position(|s| *s == Status::Exists);
    assert_eq!(exists, Some(3));
    assert_eq!(h.app.rows.objects.len(), 10, "the listing is refreshed");
    assert_eq!(h.fake.get("bkt", "in/f3").unwrap().data, "old");

    let id = *h.app.transfers.keys().nth(3).unwrap();
    h.send(Message::Replace(id));
    h.settle().await;
    assert_eq!(h.fake.get("bkt", "in/f3").unwrap().data, "new");
    assert!(h.statuses().iter().all(|s| *s == Status::Done));
}

#[tokio::test]
async fn download_selection_with_folders() {
    let mut h = Harness::new("download").await;
    h.fake.put("bkt", "x/a.txt", "text/plain", "a");
    h.fake.put("bkt", "x/sub/b.txt", "text/plain", "bkt");
    h.fake.put("bkt", "x/sub/../../evil", "text/plain", "e");
    h.fake.put("bkt", "x/other.txt", "text/plain", "o");
    h.send(Message::Open("bkt".into(), "x/".into()));
    h.settle().await;
    h.send(Message::Toggle("x/a.txt".into(), true));
    h.send(Message::Toggle("x/sub/".into(), true));
    // The native folder dialog can't be shown here; answer in its place.
    let plan = h.app.download_plan().unwrap();
    h.send(Message::DownloadInto(Some(h.dir.clone()), Box::new(plan)));
    h.settle().await;
    assert_eq!(h.statuses(), [Status::Done, Status::Done]);
    assert_eq!(std::fs::read(h.dir.join("a.txt")).unwrap(), b"a");
    assert_eq!(std::fs::read(h.dir.join("sub/b.txt")).unwrap(), b"bkt");
    assert!(!h.dir.join("other.txt").exists());
    let notice = h.app.notice.as_ref().unwrap();
    assert!(notice.text.contains("evil"), "{}", notice.text);
}

#[tokio::test]
async fn cancelling_frees_the_slot_and_removes_the_partial_file() {
    let mut h = Harness::new("cancel").await;
    h.fake.put("bkt", "big", "text/plain", vec![0; 200_000_000]);
    h.send(Message::Open("bkt".into(), String::new()));
    h.settle().await;
    let object = h.app.rows.objects[0].clone();
    for i in 0..6 {
        let dest = h.dir.join(i.to_string());
        h.send(Message::SaveAs("bkt".into(), object.clone(), Some(dest)));
    }
    let running = |a: &App| {
        let all = a.transfers.values();
        all.filter(|t| t.status == Status::Running).count()
    };
    assert_eq!(running(&h.app), 4);
    h.run_until(|a| a.transfers.values().any(|t| t.done > 0))
        .await;
    let first = *h.app.transfers.keys().next().unwrap();
    h.send(Message::CancelTransfer(first));
    assert_eq!(running(&h.app), 4, "a waiting job takes over");
    h.send(Message::CancelAll);
    h.settle().await;
    assert!(h.statuses().iter().all(|s| *s == Status::Cancelled));
    assert_eq!(std::fs::read_dir(&h.dir).unwrap().count(), 0);
}

#[tokio::test]
async fn folder_delete_needs_the_bucket_name() {
    let mut h = Harness::new("delete").await;
    h.fake.put("bkt", "x/1", "text/plain", "1");
    h.fake.put("bkt", "x/y/2", "text/plain", "2");
    h.fake.put("bkt", "xylophone", "text/plain", "3");
    h.send(Message::Open("bkt".into(), String::new()));
    h.settle().await;
    h.send(Message::AskDelete(vec!["x/".into()]));
    h.settle().await;
    h.send(Message::ConfirmDelete);
    h.settle().await;
    assert!(h.fake.get("bkt", "x/1").is_some(), "not confirmed yet");
    h.send(Message::DeleteTyped("bkt".into()));
    h.send(Message::ConfirmDelete);
    h.settle().await;
    assert!(h.app.modal.is_none());
    assert!(h.fake.get("bkt", "x/1").is_none() && h.fake.get("bkt", "x/y/2").is_none());
    assert!(h.fake.get("bkt", "xylophone").is_some());
    assert_eq!(h.app.rows.objects.len(), 1);
}

#[tokio::test]
async fn late_answers_are_ignored() {
    let mut h = Harness::new("late").await;
    h.fake.put("bkt", "from-b", "text/plain", "1");
    h.fake.put("cee", "from-c", "text/plain", "1");
    h.send(Message::Open("bkt".into(), String::new()));
    h.send(Message::Open("cee".into(), String::new()));
    h.settle().await;
    assert_eq!(h.app.rows.objects[0].name, "from-c");

    h.send(Message::AskDelete(vec!["from-c".into()]));
    h.send(Message::CloseModal);
    h.settle().await;
    assert!(!matches!(h.app.modal, Some(Modal::Delete(_))));
    assert!(matches!(h.app.listing, Loading::Ready(())));
}

#[tokio::test]
async fn cdn_links() {
    let mut h = Harness::new("cdn").await;
    h.fake.put("bkt", "img/a 1.png", "image/png", "x");
    h.fake.put("bkt", "img/b.png", "image/png", "x");
    h.fake.put("cee", "plain", "text/plain", "x");
    h.send(Message::Open("bkt".into(), "img/".into()));
    h.settle().await;
    h.send(Message::ToggleAll(true));
    assert_eq!(
        h.app.selected_links(),
        [
            "https://asset.example.com/img/a%201.png",
            "https://asset.example.com/img/b.png"
        ]
    );
    h.send(Message::Open("cee".into(), String::new()));
    h.settle().await;
    h.send(Message::ToggleAll(true));
    assert!(h.app.selected_links().is_empty());
}

#[tokio::test]
async fn setup_file_and_keys_are_never_uploaded() {
    let mut h = Harness::new("setup").await;
    h.send(Message::Open("bkt".into(), String::new()));
    h.settle().await;
    let setup = h.dir.join("anything.json");
    let mut updated = connection("bkt", Some("https://new.example.com"));
    updated.label = "Images".into();
    connections::write(&setup, &[updated.clone(), connection("extra", None)]).unwrap();
    h.send(Message::FileDropped(setup));
    assert!(!matches!(h.app.modal, Some(Modal::Drop { .. })));
    let buckets: Vec<_> = h
        .app
        .store
        .items
        .iter()
        .map(|c| c.bucket.as_str())
        .collect();
    assert_eq!(buckets, ["bkt", "cee", "extra"]);
    let (saved, _) = Store::load(&h.config);
    assert_eq!(saved.get("bkt"), Some(&updated));

    let key = h.dir.join("key.json");
    let text = json!({"type": "service_account", "private_key": "x"}).to_string();
    std::fs::write(&key, text).unwrap();
    h.send(Message::Open("bkt".into(), String::new()));
    h.settle().await;
    h.send(Message::FileDropped(key));
    h.send(Message::ConfirmDrop);
    h.settle().await;
    assert!(h.app.transfers.is_empty());
    assert!(h.fake.get("bkt", "key.json").is_none());
}

#[tokio::test]
async fn form_reports_mistakes_and_removal_is_local() {
    let mut h = Harness::new("form").await;
    h.fake.put("bkt", "keep", "text/plain", "x");
    h.send(Message::Open("bkt".into(), String::new()));
    h.settle().await;
    let error = |a: &App| match &a.modal {
        Some(Modal::Connect(f)) => f.error.clone().unwrap_or_default(),
        _ => panic!("the form should be open"),
    };
    h.send(Message::AddBucket);
    h.send(Message::FormBucket("gs://thing/folder".into()));
    h.send(Message::SubmitForm);
    assert!(error(&h.app).contains("bucket name"));
    h.send(Message::FormBucket("missing-bucket".into()));
    h.send(Message::SubmitForm);
    h.settle().await;
    assert!(error(&h.app).contains("does not exist"));
    h.send(Message::CloseModal);

    h.send(Message::AskRemove("bkt".into()));
    h.send(Message::RemoveBucket);
    assert!(h.app.store.get("bkt").is_none() && h.app.here.is_none());
    assert!(h.fake.get("bkt", "keep").is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn signing_in_reloads_the_open_bucket() {
    let mut h = Harness::new("login").await;
    h.fake.put("bkt", "file", "text/plain", "x");
    let bin = h.config.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gcloud = crate::auth::tests::fake_gcloud(&bin);
    h.app.gcs = Client::with_base(Auth::with_binary(gcloud), h.base.clone());
    h.send(Message::Open("bkt".into(), String::new()));
    h.settle().await;
    assert!(matches!(h.app.listing, Loading::Failed(Error::Auth(_))));
    h.send(Message::SignIn);
    assert_eq!(h.app.account, Account::SigningIn);
    h.settle().await;
    assert_eq!(h.app.account, Account::SignedIn("po@example.com".into()));
    assert_eq!(h.app.rows.objects.len(), 1);

    h.send(Message::SignIn);
    h.send(Message::CancelSignIn);
    h.settle().await;
    assert_eq!(h.app.account, Account::SignedIn("po@example.com".into()));
}

#[tokio::test]
async fn folders_only_finds_folders_behind_many_files() {
    let mut h = Harness::new("folders").await;
    for i in 0..2500 {
        h.fake.put("bkt", &format!("a{i:04}"), "text/plain", "x");
    }
    h.fake.put("bkt", "banner/1", "text/plain", "x");
    h.fake.put("bkt", "zoo/1", "text/plain", "x");
    h.send(Message::Open("bkt".into(), String::new()));
    h.settle().await;
    assert!(h.app.rows.folders.is_empty(), "not on the first page");

    h.send(Message::FoldersOnly(true));
    h.settle().await;
    assert_eq!(h.app.rows.folders, ["banner/", "zoo/"]);
    assert!(h.app.rows.objects.is_empty() && h.app.rows.next.is_none());

    // Files show inside a folder, and the choice is kept on the way back.
    h.send(Message::Open("bkt".into(), "zoo/".into()));
    h.settle().await;
    assert_eq!(h.app.rows.objects.len(), 1);
    h.send(Message::Open("bkt".into(), String::new()));
    h.run_until(|a| a.loading_more).await;
    h.send(Message::StopLoading);
    h.settle().await;
    assert!(h.app.rows.folders.is_empty() && h.app.rows.next.is_some());
    h.send(Message::LoadMore);
    h.settle().await;
    assert_eq!(h.app.rows.folders.len(), 2);

    h.send(Message::FoldersOnly(false));
    h.settle().await;
    assert_eq!(h.app.rows.objects.len(), 500);
}
