//! Drives whole user flows through `App::update` against the fake server.

#[path = "../tests/support/fake_gcs.rs"]
#[allow(dead_code)]
mod fake_gcs;
#[path = "../tests/support/fake_s3.rs"]
#[allow(dead_code)]
mod fake_s3;

use std::path::PathBuf;

use futures::StreamExt;
use futures::stream::{BoxStream, SelectAll};
use rune::TextEdit;
use serde_json::json;

use crate::app::{Account, App, Loading, Message, Modal, Status};
use crate::auth::Auth;
use crate::aws::Profiles;
use crate::connections::{self, Provider, Store, tests::connection};
use crate::gcs::Client;
use crate::storage::Error;
use crate::task::Effect;
use fake_gcs::Fake;

struct Harness {
    app: App,
    base: String,
    fake: Fake,
    tasks: SelectAll<BoxStream<'static, Message>>,
    effects: Vec<Effect>,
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
            effects: Vec::new(),
            dir,
            config,
        }
    }

    fn send(&mut self, message: Message) {
        let task = self.app.update(message);
        self.effects.extend(task.effects);
        self.tasks.extend(task.jobs);
    }

    /// Handles results until `stop` holds or nothing is left to do.
    async fn run_until(&mut self, stop: impl Fn(&App) -> bool) {
        while !stop(&self.app) {
            match self.tasks.next().await {
                Some(message) => self.send(message),
                None => return,
            }
        }
    }

    async fn settle(&mut self) {
        self.run_until(|_| false).await;
    }

    /// Selects rows the way Cmd-click does: through the table's own state.
    fn select(&mut self, names: &[&str]) {
        use rune::{Env, Key, KeyEvent, Mods, Runtime};
        // A bare table over the same state type isn't available without a
        // window, so drive the real view headlessly.
        let app = std::mem::replace(&mut self.app, App::with_store((empty_store(), None)).0);
        let env = Env {
            system_dark: false,
            scale: 1.0,
        };
        let mut rt = Runtime::new(app, crate::view::view, (1180.0, 740.0), env);
        rt.frame(0.0);
        rt.update(|app, _| app.table.select(names[0]));
        for (i, name) in names.iter().enumerate().skip(1) {
            let rows = rt.state.row_count();
            let from = (0..rows)
                .find(|r| rt.state.row_name(*r) == names[i - 1])
                .unwrap();
            let to = (0..rows).find(|r| rt.state.row_name(*r) == *name).unwrap();
            assert_eq!(from.abs_diff(to), 1, "only neighbours can be extended to");
            let key = if to > from { Key::Down } else { Key::Up };
            rt.frame(i as f64 / 10.0);
            rt.update(|_, tx| tx.focus("files", false));
            rt.frame(i as f64 / 10.0 + 0.02);
            let mods = Mods {
                shift: true,
                ..Mods::default()
            };
            rt.key(KeyEvent { key, mods });
            rt.frame(i as f64 / 10.0 + 0.05);
        }
        std::mem::swap(&mut self.app, &mut rt.state);
        assert_eq!(self.app.table.selected_len(), names.len());
    }

    fn form_bucket(&mut self, name: &str) {
        match &mut self.app.modal {
            Some(Modal::Connect(form)) => form.bucket = TextEdit::new(name),
            _ => panic!("the form should be open"),
        }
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

fn empty_store() -> Store {
    Store::load(std::path::Path::new("/nonexistent")).0
}

#[tokio::test]
async fn drop_upload_replace() {
    let mut h = Harness::new("upload").await;
    h.fake.put("bkt", "in/f3", "text/plain", "old");
    h.send(Message::Open("bkt".into(), "in/".into()));
    h.settle().await;
    let paths: Vec<_> = (0..10).map(|i| h.dir.join(format!("f{i}"))).collect();
    for path in &paths {
        std::fs::write(path, "new").unwrap();
    }
    h.send(Message::FilesDropped(paths));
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
    h.select(&["x/a.txt", "x/sub/"]);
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
    match &mut h.app.modal {
        Some(Modal::Delete(d)) => d.typed = TextEdit::new("bkt"),
        _ => panic!("the dialog should be open"),
    }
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
    h.select(&["img/a 1.png", "img/b.png"]);
    assert_eq!(
        h.app.selected_links(),
        [
            "https://asset.example.com/img/a%201.png",
            "https://asset.example.com/img/b.png"
        ]
    );
    h.send(Message::Open("cee".into(), String::new()));
    h.settle().await;
    h.select(&["plain"]);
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
    h.send(Message::FilesDropped(vec![setup]));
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
    h.send(Message::FilesDropped(vec![key]));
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
    h.form_bucket("gs://thing/folder");
    h.send(Message::SubmitForm);
    assert!(error(&h.app).contains("bucket name"));
    h.form_bucket("missing-bucket");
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

/// A bucket on S3 with the name of one on Google Cloud, added in the form.
#[cfg(unix)]
#[tokio::test]
async fn s3_next_to_google() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::new("s3").await;
    let s3 = fake_s3::Fake::default();
    s3.put("x/1", "1");
    s3.put("x/2", "2");
    h.fake.put("bkt", "x/1", "text/plain", "on google");
    let endpoint = s3.serve().await;
    std::fs::create_dir_all(&h.config).unwrap();
    let cli = h.config.join("aws");
    let script = r#"#!/bin/sh
cd "$(dirname "$0")"
case "$1" in
  sso) touch login ;;
  configure) [ -f login ] || { echo "Error loading SSO Token" >&2; exit 255; }
    echo '{"AccessKeyId":"i","SecretAccessKey":"s"}' ;;
esac
"#;
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    let files = [h.config.join("aws-config"), h.config.join("aws-keys")];
    std::fs::write(&files[0], "[profile shop]\nsso_session = main\n").unwrap();
    std::fs::write(
        &files[1],
        "[default]\naws_access_key_id=a\naws_secret_access_key=b\n",
    )
    .unwrap();
    let [config, keys] = files;
    h.app.s3 = crate::s3::Service::new(Profiles::with_files(config, keys, cli));

    h.send(Message::AddBucket);
    h.send(Message::PickProvider(Provider::S3));
    h.form_bucket("bkt");
    h.send(Message::SubmitForm);
    match &mut h.app.modal {
        Some(Modal::Connect(form)) => {
            assert!(form.error.as_ref().unwrap().contains("endpoint"));
            assert_eq!(form.profiles, ["default", "shop"]);
            form.endpoint = TextEdit::new(endpoint.clone());
        }
        _ => panic!("the form should be open"),
    }
    h.send(Message::SubmitForm);
    h.settle().await;
    let id = format!("{endpoint}/bkt");
    assert_eq!(h.app.here.as_ref().unwrap().uri(), "s3://bkt/");
    assert_eq!(h.app.store.items.len(), 3, "both are kept");
    assert_eq!(h.app.rows.folders, ["x/"]);

    let file = h.dir.join("new");
    std::fs::write(&file, "new").unwrap();
    h.send(Message::FilesDropped(vec![file]));
    h.send(Message::ConfirmDrop);
    h.settle().await;
    assert_eq!(h.statuses(), [Status::Done]);
    assert_eq!(
        h.app.transfers.values().next().unwrap().job.target(),
        "s3://bkt/new"
    );
    assert!(s3.get("new").is_some() && h.fake.get("bkt", "new").is_none());

    h.send(Message::AskDelete(vec!["x/".into()]));
    h.settle().await;
    match &mut h.app.modal {
        Some(Modal::Delete(d)) => d.typed = TextEdit::new("bkt"),
        _ => panic!("the dialog should be open"),
    }
    h.send(Message::ConfirmDelete);
    h.settle().await;
    assert!(s3.get("x/1").is_none() && s3.get("x/2").is_none());
    assert!(h.fake.get("bkt", "x/1").is_some(), "Google is untouched");

    // Another profile, whose sign-in has ended.
    let mut changed = h.app.store.get(&id).unwrap().clone();
    changed.profile = Some("shop".into());
    h.app.store.upsert(vec![changed]).unwrap();
    h.send(Message::Open(id.clone(), String::new()));
    h.settle().await;
    let expired = Error::AwsLogin("shop".into());
    assert!(matches!(&h.app.listing, Loading::Failed(e) if *e == expired));
    h.send(Message::AwsSignIn("shop".into()));
    h.settle().await;
    assert!(matches!(h.app.listing, Loading::Ready(())) && h.app.aws_login.is_none());

    h.send(Message::AskRemove(id));
    h.send(Message::RemoveBucket);
    assert!(h.app.store.get("bkt").is_some() && h.app.store.items.len() == 2);
}
