//! Application state and logic. Rendering lives in `view`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use rune::{PointerPress, TextEdit};
use rune_kit::TableState;
use rune_kit::shell::PaneState;

use crate::auth;
use crate::aws::Profiles;
use crate::connections::{self, Connection, Provider, Store};
use crate::format;
use crate::storage::{
    Bucket, Client, DeleteReport, Error, Listing, Object, Outcome, Preview, Thumbnail,
};
use crate::{gcs, s3};
use futures::SinkExt;

use crate::task::{self, Pick, Task};
use crate::transfer::{self, Job, Kind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
    Updated,
}

/// The Google account gcloud is signed in with.
#[derive(Debug, Clone, PartialEq)]
pub enum Account {
    Checking,
    /// `gcloud auth login` is running and waits for the browser.
    SigningIn,
    SignedOut,
    SignedIn(String),
    /// gcloud is not installed.
    Missing,
}

#[derive(Debug, Clone)]
pub enum Loading<T> {
    Idle,
    Busy,
    Ready(T),
    Failed(Error),
}

#[derive(Debug, Clone)]
pub struct Location {
    /// The connection's id.
    pub bucket: String,
    /// `gs://bucket`
    pub root: String,
    /// Empty, or ends with `/`.
    pub prefix: String,
    /// Unknown when the account may list objects but not read the bucket.
    pub info: Option<Bucket>,
}

impl Location {
    pub fn uri(&self) -> String {
        format!("{}/{}", self.root, self.prefix)
    }
}

#[derive(Default)]
pub struct Rows {
    pub folders: Vec<String>,
    pub objects: Vec<Object>,
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Queued,
    Running,
    Done,
    Exists,
    Cancelled,
    Failed(String),
}

impl Status {
    pub fn is_active(&self) -> bool {
        matches!(self, Status::Queued | Status::Running)
    }
}

pub struct Transfer {
    pub job: Job,
    pub done: u64,
    pub status: Status,
    handle: Option<task::Handle>,
}

/// A message at the bottom of the window. Errors stay until dismissed.
pub struct Notice {
    id: u64,
    pub error: bool,
    pub text: String,
}

#[allow(clippy::large_enum_variant)] // only ever one of them
pub enum Modal {
    Delete(DeleteDialog),
    Drop {
        paths: Vec<PathBuf>,
        target: Location,
    },
    Preview {
        object: Object,
        body: Loading<PreviewBody>,
    },
    Quit,
    Connect(ConnectForm),
    Remove {
        bucket: String,
    },
    /// Buckets ticked for a setup file.
    Share(HashSet<String>),
}

#[derive(Default)]
pub struct ConnectForm {
    id: u64,
    /// The saved bucket being changed. Where it is stays fixed.
    pub editing: Option<String>,
    pub provider: Provider,
    pub bucket: TextEdit,
    pub endpoint: TextEdit,
    pub region: TextEdit,
    pub profile: TextEdit,
    /// AWS profiles on this computer.
    pub profiles: Vec<String>,
    pub label: TextEdit,
    pub cdn: TextEdit,
    pub busy: bool,
    pub error: Option<String>,
}

pub struct PreviewBody {
    /// `None` when the file is not text.
    pub content: Option<String>,
    pub truncated: bool,
}

pub struct DeleteDialog {
    /// Lets late answers for a dialog that was closed be ignored.
    id: u64,
    /// The connection's id.
    connection: String,
    pub bucket: String,
    pub root: String,
    /// What the user picked: object names and folder prefixes.
    pub picked: Vec<String>,
    /// Everything that picks expand to.
    pub targets: Loading<Vec<Object>>,
    pub typed: TextEdit,
    /// Number processed, once deletion has started.
    pub progress: Option<usize>,
    handle: Option<task::Handle>,
}

impl DeleteDialog {
    /// Anything beyond a single object needs the bucket name typed out.
    pub fn needs_typing(&self) -> bool {
        self.picked.len() > 1 || self.picked.iter().any(|p| p.ends_with('/'))
    }

    pub fn can_delete(&self) -> bool {
        matches!(&self.targets, Loading::Ready(t) if !t.is_empty())
            && self.progress.is_none()
            && (!self.needs_typing() || self.typed.text.trim() == self.bucket)
    }
}

pub struct App {
    pub(crate) store: Store,
    pub(crate) gcs: gcs::Client,
    pub(crate) s3: s3::Service,
    pub(crate) account: Account,
    login: Option<task::Handle>,
    /// A profile whose `aws sso login` waits for the browser.
    pub(crate) aws_login: Option<(String, task::Handle)>,
    pub(crate) here: Option<Location>,
    pub(crate) rows: Rows,
    pub(crate) listing: Loading<()>,
    pub(crate) loading_more: bool,
    /// Bucket and prefix of the places where files are hidden.
    folder_views: HashSet<(String, String)>,
    pub(crate) filter: TextEdit,
    /// Server-side name prefix below the current folder.
    pub(crate) search: String,
    /// Rows that pass the filter: folders by index, then objects after them.
    visible: Vec<usize>,
    /// Sort order and selection.
    pub(crate) table: TableState,
    sort: (SortKey, bool),
    /// Where the context menu is open.
    pub(crate) menu: Option<PointerPress>,
    pub(crate) sidebar: PaneState,
    pub(crate) inspector: PaneState,
    /// Preview of the selected object, when it is an image.
    pub(crate) thumbnail: Loading<Thumbnail>,
    pub(crate) transfers: BTreeMap<u64, Transfer>,
    queue: VecDeque<u64>,
    running: usize,
    pub(crate) modal: Option<Modal>,
    pub(crate) notice: Option<Notice>,
    pub(crate) hovering_files: bool,
    /// Bumped whenever an outstanding listing becomes irrelevant.
    epoch: u64,
    next_id: u64,
}

#[derive(Debug, Clone)]
pub enum Message {
    Open(String, String),
    BucketInfo(String, Result<Bucket, Error>),
    Refresh,
    Listed {
        epoch: u64,
        append: bool,
        result: Result<Listing, Error>,
    },
    LoadMore,
    StopLoading,
    FoldersOnly(bool),
    FilterChanged,
    SearchPrefix,
    ClearSearch,
    Sort(SortKey, bool),
    /// The table changed its selection.
    Selected,
    /// Double click or Return on a row.
    Activate(String),
    OpenMenu(String, PointerPress),
    CloseMenu,
    ClearSelection,
    Copy(String),
    PickFiles,
    PickFolder,
    UploadPicked(Location, Option<Vec<PathBuf>>),
    UploadPlanned(Location, Result<Vec<(PathBuf, String, u64)>, String>),
    FileHover(bool),
    FilesDropped(Vec<PathBuf>),
    ConfirmDrop,
    DownloadOne(String),
    SaveAs(String, Object, Option<PathBuf>),
    DownloadSelected,
    DownloadInto(Option<PathBuf>, Box<DownloadPlan>),
    DownloadPlanned(String, Result<Planned, Error>),
    Transfer(u64, transfer::Event),
    CancelTransfer(u64),
    CancelAll,
    Replace(u64),
    Retry(u64),
    ClearFinished,
    AskDelete(Vec<String>),
    DeleteListed(u64, Result<Vec<Object>, Error>),
    ConfirmDelete,
    DeleteProgress(u64, usize),
    Deleted(u64, DeleteReport),
    OpenPreview(String),
    PreviewLoaded(String, Result<Preview, Error>),
    ThumbnailLoaded(Box<Object>, Result<Thumbnail, Error>),
    OpenLink(String),
    CopySelectedLinks,
    AccountLoaded(Result<Option<String>, String>),
    SignIn,
    CancelSignIn,
    SignedIn(Result<(), String>),
    /// Renew the AWS sign-in of a profile.
    AwsSignIn(String),
    CancelAwsSignIn,
    AwsSignedIn(Result<(), String>),
    AddBucket,
    PickProvider(Provider),
    EditBucket(String),
    FormEdited,
    SubmitForm,
    Verified(u64, Box<Connection>, Result<(), Error>),
    AskRemove(String),
    RemoveBucket,
    PickSetup,
    SetupPicked(Option<PathBuf>),
    AskShare,
    ShareToggle(String, bool),
    SaveSetup,
    SetupSaved(Option<Result<(), String>>),
    NoticeExpired(u64),
    CloseModal,
    DismissNotice,
    QuitAnyway,
    QuitNow,
}

/// Files with their destinations, and the names that had to be skipped.
type Planned = (Vec<(Object, PathBuf)>, Vec<String>);

#[derive(Debug, Clone)]
pub struct DownloadPlan {
    bucket: String,
    prefix: String,
    folders: Vec<String>,
    objects: Vec<Object>,
}

impl App {
    pub fn new() -> (Self, Task) {
        Self::with_store(Store::load(&Store::default_dir()))
    }

    pub(crate) fn with_store((store, problem): (Store, Option<String>)) -> (Self, Task) {
        let first = store.items.first().map(Connection::id);
        let mut app = Self {
            store,
            gcs: gcs::Client::new(),
            s3: s3::Service::new(Profiles::new()),
            account: Account::Checking,
            login: None,
            aws_login: None,
            here: None,
            rows: Rows::default(),
            listing: Loading::Idle,
            loading_more: false,
            folder_views: HashSet::new(),
            filter: TextEdit::default(),
            search: String::new(),
            visible: Vec::new(),
            table: new_table(),
            sort: (SortKey::Name, true),
            menu: None,
            sidebar: PaneState::new(240.0).range(190.0, 360.0),
            inspector: PaneState::new(300.0).range(260.0, 440.0),
            thumbnail: Loading::Idle,
            transfers: BTreeMap::new(),
            queue: VecDeque::new(),
            running: 0,
            modal: None,
            notice: None,
            hovering_files: false,
            epoch: 0,
            next_id: 0,
        };
        if let Some(problem) = problem {
            app.fail(problem);
        }
        let start = Task::batch([
            app.load_account(),
            first.map_or_else(Task::none, |b| Task::done(Message::Open(b, String::new()))),
        ]);
        (app, start)
    }

    pub fn update(&mut self, message: Message) -> Task {
        match message {
            Message::Open(bucket, prefix) => return self.open(bucket, prefix),
            Message::BucketInfo(name, result) => {
                if let Some(here) = &mut self.here
                    && here.bucket == name
                {
                    here.info = result.ok();
                }
            }
            Message::Refresh => {
                if self.modal.is_none() && self.here.is_some() {
                    return self.list(None);
                }
            }
            Message::Listed {
                epoch,
                append,
                result,
            } => {
                let current = epoch == self.epoch && result.is_ok();
                self.listed(epoch, append, result);
                // Folders can hide behind any number of files: go to the end.
                if current
                    && self.folders_only()
                    && let Some(token) = self.rows.next.clone()
                {
                    return self.list(Some(token));
                }
                // The selected object may have been replaced.
                if !append {
                    return self.load_thumbnail();
                }
            }
            Message::LoadMore => {
                if let Some(token) = self.rows.next.clone()
                    && !self.loading_more
                {
                    return self.list(Some(token));
                }
            }
            Message::StopLoading => {
                self.epoch += 1;
                self.loading_more = false;
            }
            Message::FoldersOnly(on) => {
                if let Some(here) = &self.here {
                    let place = (here.bucket.clone(), here.prefix.clone());
                    if on {
                        self.folder_views.insert(place);
                    } else {
                        self.folder_views.remove(&place);
                    }
                    self.reset_rows();
                    return self.list(None);
                }
            }
            Message::FilterChanged => {
                self.refresh_visible();
                return self.load_thumbnail();
            }
            Message::SearchPrefix => {
                self.search = std::mem::take(&mut self.filter).text.clone();
                self.reset_rows();
                return self.list(None);
            }
            Message::ClearSearch => {
                self.search.clear();
                self.reset_rows();
                return self.list(None);
            }
            Message::Sort(key, ascending) => {
                self.sort = (key, ascending);
                self.apply_sort();
            }
            Message::Selected => return self.load_thumbnail(),
            Message::Activate(name) => {
                self.menu = None;
                if name.ends_with('/') {
                    if let Some(here) = &self.here {
                        let bucket = here.bucket.clone();
                        return self.open(bucket, name);
                    }
                } else if self.object(&name).is_some_and(|o| !o.has_thumbnail()) {
                    return self.update(Message::OpenPreview(name));
                } else {
                    self.inspector.set_open(true);
                }
            }
            Message::OpenMenu(name, at) => {
                self.menu = Some(at);
                if !self.table.is_selected(&name) {
                    self.table.select(name);
                    return self.load_thumbnail();
                }
            }
            Message::CloseMenu => self.menu = None,
            Message::ClearSelection => self.table.reset_selection(),
            Message::Copy(text) => {
                return Task::batch([Task::copy(text), self.toast("Copied to clipboard")]);
            }
            Message::OpenLink(url) => {
                return Task::open_url(url);
            }
            Message::CopySelectedLinks => {
                let links = self.selected_links();
                if !links.is_empty() {
                    let note = format!("Copied {}", format::count(links.len(), "link"));
                    let copy = Task::copy(links.join("\n"));
                    return Task::batch([copy, self.toast(note)]);
                }
            }
            Message::ThumbnailLoaded(object, result) => {
                let current = self.focused().is_some_and(|o| o.same_version(&object));
                if current {
                    self.thumbnail = match result {
                        Ok(t) => Loading::Ready(t),
                        Err(e) => Loading::Failed(e),
                    };
                }
            }

            Message::AccountLoaded(result) => {
                if self.login.is_none() {
                    self.account = match result {
                        Ok(Some(email)) => Account::SignedIn(email),
                        Ok(None) => Account::SignedOut,
                        Err(e) if auth::is_missing(&e) => Account::Missing,
                        Err(e) => {
                            self.fail(format!("Could not check the Google sign-in: {e}"));
                            Account::SignedOut
                        }
                    };
                }
            }
            Message::SignIn => {
                if self.login.is_none() {
                    let auth = self.gcs.auth().clone();
                    let login = async move { auth.login().await };
                    let (task, handle) = Task::perform(login, Message::SignedIn).abortable();
                    self.login = Some(handle);
                    self.account = Account::SigningIn;
                    return task;
                }
            }
            Message::CancelSignIn => {
                if let Some(handle) = self.login.take() {
                    handle.abort();
                    return self.load_account();
                }
            }
            Message::SignedIn(result) => {
                if self.login.take().is_none() {
                    return Task::none(); // cancelled just before it finished
                }
                let account = self.load_account();
                if let Err(e) = result {
                    self.fail(format!("Sign-in did not finish: {e}"));
                    return account;
                }
                // Access can differ between accounts, so load again.
                if let Some(here) = &self.here {
                    let (bucket, prefix) = (here.bucket.clone(), here.prefix.clone());
                    return Task::batch([account, self.open(bucket, prefix)]);
                }
                return account;
            }

            Message::AwsSignIn(profile) => {
                if self.aws_login.is_none() {
                    let (profiles, name) = (self.s3.profiles.clone(), profile.clone());
                    let login = async move { profiles.login(&name).await };
                    let (task, handle) = Task::perform(login, Message::AwsSignedIn).abortable();
                    self.aws_login = Some((profile, handle));
                    return task;
                }
            }
            Message::CancelAwsSignIn => {
                if let Some((_, handle)) = self.aws_login.take() {
                    handle.abort();
                }
            }
            Message::AwsSignedIn(result) => {
                if self.aws_login.take().is_none() {
                    return Task::none(); // cancelled just before it finished
                }
                if let Err(e) = result {
                    self.fail(format!("The AWS sign-in did not finish: {e}"));
                } else if let Some(here) = &self.here {
                    let (bucket, prefix) = (here.bucket.clone(), here.prefix.clone());
                    return self.open(bucket, prefix);
                }
            }

            Message::AddBucket => {
                let id = self.id();
                self.modal = Some(Modal::Connect(ConnectForm {
                    id,
                    profiles: self.s3.profiles.names(),
                    ..Default::default()
                }));
            }
            Message::PickProvider(provider) => {
                if let Some(Modal::Connect(form)) = &mut self.modal
                    && !form.busy
                    && form.editing.is_none()
                {
                    form.provider = provider;
                    form.error = None;
                }
            }
            Message::EditBucket(bucket) => {
                let id = self.id();
                let profiles = self.s3.profiles.names();
                if let Some(c) = self.store.get(&bucket) {
                    let text = |t: &Option<String>| TextEdit::new(t.clone().unwrap_or_default());
                    self.modal = Some(Modal::Connect(ConnectForm {
                        id,
                        editing: Some(bucket.clone()),
                        provider: c.provider,
                        bucket: TextEdit::new(c.bucket.clone()),
                        label: TextEdit::new(c.label.clone()),
                        cdn: text(&c.cdn),
                        endpoint: text(&c.endpoint),
                        region: text(&c.region),
                        profile: text(&c.profile),
                        profiles,
                        ..Default::default()
                    }));
                }
            }
            Message::FormEdited => {
                if let Some(Modal::Connect(form)) = &mut self.modal {
                    form.error = None;
                }
            }
            Message::SubmitForm => return self.submit_form(),
            Message::Verified(id, connection, result) => {
                let Some(Modal::Connect(form)) = &mut self.modal else {
                    return Task::none();
                };
                if form.id != id {
                    return Task::none();
                }
                form.busy = false;
                if let Err(e) = result {
                    form.error = Some(format!("Could not open the bucket. {e}"));
                    return Task::none();
                }
                let bucket = connection.bucket.clone();
                return self.connect(vec![*connection], format!("Connected to {bucket}"));
            }
            Message::AskRemove(bucket) => self.modal = Some(Modal::Remove { bucket }),
            Message::RemoveBucket => {
                if let Some(Modal::Remove { bucket }) = self.modal.take() {
                    let name = self.store.get(&bucket).map(|c| c.bucket.clone());
                    if let Err(e) = self.store.remove(&bucket) {
                        self.fail(e);
                        return Task::none();
                    }
                    if self.here.as_ref().is_some_and(|h| h.bucket == bucket) {
                        self.leave();
                    }
                    return self.toast(format!("Removed {} from this app", name.unwrap_or(bucket)));
                }
            }
            Message::PickSetup => {
                return Task::pick(Pick::File("json"), |f| Message::SetupPicked(first(f)));
            }
            Message::SetupPicked(path) => {
                if let Some(path) = path {
                    match connections::sniff(&path) {
                        Some(new) => return self.receive(new),
                        None => {
                            let reason = connections::read_text(&path)
                                .and_then(|t| connections::parse_setup(&t))
                                .err()
                                .unwrap_or_else(|| "This setup file has no buckets.".into());
                            self.fail(reason);
                        }
                    }
                }
            }
            Message::AskShare => {
                let all = self.store.items.iter().map(Connection::id);
                self.modal = Some(Modal::Share(all.collect()));
            }
            Message::ShareToggle(bucket, on) => {
                if let Some(Modal::Share(picked)) = &mut self.modal {
                    if on {
                        picked.insert(bucket);
                    } else {
                        picked.remove(&bucket);
                    }
                }
            }
            Message::SaveSetup => {
                if let Some(Modal::Share(picked)) = &self.modal {
                    let mut items = self.store.items.clone();
                    items.retain(|c| picked.contains(&c.id()));
                    return Task::pick(Pick::Save("bucket-setup.json".into()), move |f| {
                        Message::SetupSaved(first(f).map(|path| {
                            connections::write(&path, &items).map_err(|e| e.to_string())
                        }))
                    });
                }
            }
            Message::SetupSaved(result) => match result {
                Some(Ok(())) => {
                    self.modal = None;
                    return self.toast("Setup file saved");
                }
                Some(Err(e)) => self.fail(format!("Could not save the setup file: {e}")),
                None => {}
            },
            Message::NoticeExpired(id) => {
                if self.notice.as_ref().is_some_and(|n| n.id == id && !n.error) {
                    self.notice = None;
                }
            }

            Message::PickFiles => {
                if let Some(target) = self.here.clone() {
                    return Task::pick(Pick::Files, move |f| Message::UploadPicked(target, f));
                }
            }
            Message::PickFolder => {
                if let Some(target) = self.here.clone() {
                    return Task::pick(Pick::Folder, move |f| Message::UploadPicked(target, f));
                }
            }
            Message::UploadPicked(target, paths) => {
                if let Some(paths) = paths {
                    return plan_upload(target, paths);
                }
            }
            Message::UploadPlanned(target, result) => match result {
                Ok(files) => {
                    if files.is_empty() {
                        self.fail("Nothing to upload: no regular files found.");
                    }
                    let jobs = files.into_iter().map(|(source, name, total)| Job {
                        bucket: target.bucket.clone(),
                        root: target.root.clone(),
                        kind: Kind::Upload { source, name },
                        total,
                        overwrite: false,
                    });
                    return self.enqueue(jobs.collect());
                }
                Err(e) => self.fail(format!("Could not read the files to upload: {e}")),
            },
            Message::FileHover(on) => self.hovering_files = on,
            Message::FilesDropped(paths) => {
                self.hovering_files = false;
                if let [path] = paths.as_slice()
                    && let Some(new) = connections::sniff(path)
                {
                    return self.receive(new);
                }
                match (&self.modal, &self.here) {
                    (None, Some(here)) => {
                        let target = here.clone();
                        self.modal = Some(Modal::Drop { paths, target });
                    }
                    (None, None) => self.fail("Open a bucket before dropping files."),
                    _ => {}
                }
            }
            Message::ConfirmDrop => {
                if let Some(Modal::Drop { paths, target }) = self.modal.take() {
                    return plan_upload(target, paths);
                }
            }

            Message::DownloadOne(name) => {
                if let (Some(here), Some(object)) = (&self.here, self.object(&name)) {
                    let bucket = here.bucket.clone();
                    let object = object.clone();
                    let file = name.rsplit('/').next().unwrap_or(&name);
                    return Task::pick(Pick::Save(file.into()), move |f| {
                        Message::SaveAs(bucket, object, first(f))
                    });
                }
            }
            Message::SaveAs(bucket, object, dest) => {
                if let Some(dest) = dest {
                    return self.enqueue(vec![Job {
                        root: self.root(&bucket),
                        bucket,
                        total: object.size,
                        kind: Kind::Download { object, dest },
                        // The save dialog has already asked about replacing.
                        overwrite: true,
                    }]);
                }
            }
            Message::DownloadSelected => {
                if let Some(plan) = self.download_plan().map(Box::new) {
                    return Task::pick(Pick::Folder, move |dir| {
                        Message::DownloadInto(first(dir), plan)
                    });
                }
            }
            Message::DownloadInto(dir, plan) => {
                if let Some(dir) = dir
                    && let Some(client) = self.client(&plan.bucket)
                {
                    let bucket = plan.bucket.clone();
                    return Task::perform(
                        async move {
                            let mut objects = plan.objects;
                            for folder in &plan.folders {
                                objects.extend(client.list_all(folder).await?);
                            }
                            Ok(transfer::plan_downloads(objects, &plan.prefix, &dir))
                        },
                        move |result| Message::DownloadPlanned(bucket.clone(), result),
                    );
                }
            }
            Message::DownloadPlanned(bucket, result) => match result {
                Ok((files, skipped)) => {
                    if !skipped.is_empty() {
                        self.fail(format!(
                            "Skipped {} whose names are not safe as local paths, such as {}",
                            format::count(skipped.len(), "file"),
                            skipped[0]
                        ));
                    } else if files.is_empty() {
                        self.fail("Nothing to download: the selection holds no files.");
                    }
                    self.table.reset_selection();
                    let root = self.root(&bucket);
                    let jobs = files.into_iter().map(|(object, dest)| Job {
                        root: root.clone(),
                        bucket: bucket.clone(),
                        total: object.size,
                        kind: Kind::Download { object, dest },
                        overwrite: false,
                    });
                    return self.enqueue(jobs.collect());
                }
                Err(e) => self.fail(format!("Could not list the selection: {e}")),
            },

            Message::Transfer(id, event) => return self.transfer_event(id, event),
            Message::CancelTransfer(id) => {
                self.cancel(id);
                return self.pump();
            }
            Message::CancelAll => {
                let active: Vec<u64> = self
                    .transfers
                    .iter()
                    .filter(|(_, t)| t.status.is_active())
                    .map(|(id, _)| *id)
                    .collect();
                active.into_iter().for_each(|id| self.cancel(id));
            }
            Message::Replace(id) => {
                if let Some(t) = self.transfers.get_mut(&id) {
                    t.job.overwrite = true;
                }
                return self.requeue(id);
            }
            Message::Retry(id) => return self.requeue(id),
            Message::ClearFinished => self.transfers.retain(|_, t| t.status.is_active()),

            Message::AskDelete(picked) => return self.ask_delete(picked),
            Message::DeleteListed(id, result) => {
                if let Some(dialog) = self.delete_dialog(id) {
                    dialog.targets = match result {
                        Ok(objects) => Loading::Ready(objects),
                        Err(e) => Loading::Failed(e),
                    };
                }
            }
            Message::ConfirmDelete => return self.start_delete(),
            Message::DeleteProgress(id, n) => {
                if let Some(dialog) = self.delete_dialog(id) {
                    dialog.progress = Some(n);
                }
            }
            Message::Deleted(id, report) => {
                if self.delete_dialog(id).is_none() {
                    return Task::none();
                }
                self.modal = None;
                self.table.reset_selection();
                let deleted = format::count(report.deleted, "file");
                if let Some((name, reason)) = report.failed.first() {
                    self.fail(format!(
                        "Deleted {deleted}, {} failed. {name}: {reason}",
                        report.failed.len()
                    ));
                } else {
                    let toast = self.toast(format!("Deleted {deleted}"));
                    return Task::batch([toast, self.list(None)]);
                }
                return self.list(None);
            }

            Message::OpenPreview(name) => {
                if let (Some(client), Some(object)) = (self.current(), self.object(&name).cloned())
                {
                    self.modal = Some(Modal::Preview {
                        object: object.clone(),
                        body: Loading::Busy,
                    });
                    return Task::perform(async move { client.preview(&object).await }, move |r| {
                        Message::PreviewLoaded(name.clone(), r)
                    });
                }
            }
            Message::PreviewLoaded(name, result) => {
                if let Some(Modal::Preview { object, body }) = &mut self.modal
                    && object.name == name
                {
                    *body = match result {
                        Ok(Preview::Text { text, truncated }) => Loading::Ready(PreviewBody {
                            content: Some(text),
                            truncated,
                        }),
                        Ok(Preview::Binary) => Loading::Ready(PreviewBody {
                            content: None,
                            truncated: false,
                        }),
                        Err(e) => Loading::Failed(e),
                    };
                }
            }
            Message::CloseModal => {
                if let Some(Modal::Delete(dialog)) = self.modal.take()
                    && let Some(n) = dialog.progress
                {
                    if let Some(handle) = dialog.handle {
                        handle.abort();
                    }
                    self.fail(format!(
                        "Deletion stopped. At least {} already deleted.",
                        format::count(n, "file")
                    ));
                    self.table.reset_selection();
                    return self.list(None);
                }
            }
            Message::DismissNotice => self.notice = None,
            Message::QuitAnyway => {
                // Give cancelled downloads a moment to remove their partial files.
                let _ = self.update(Message::CancelAll);
                let pause = tokio::time::sleep(Duration::from_millis(300));
                return Task::perform(pause, |()| Message::QuitNow);
            }
            Message::QuitNow => return Task::quit(),
        }
        Task::none()
    }

    /// Whether the app may quit. Asks first when that would cancel work.
    pub(crate) fn may_quit(&mut self) -> bool {
        if matches!(&self.modal, Some(Modal::Delete(d)) if d.progress.is_some()) {
            self.fail("A deletion is running. Stop it before quitting.");
            return false;
        }
        if self.transfers.values().any(|t| t.status.is_active()) {
            self.modal = Some(Modal::Quit);
            return false;
        }
        true
    }

    fn fail(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            id: self.id(),
            error: true,
            text: text.into(),
        });
    }

    /// A confirmation that goes away by itself.
    fn toast(&mut self, text: impl Into<String>) -> Task {
        let id = self.id();
        self.notice = Some(Notice {
            id,
            error: false,
            text: text.into(),
        });
        Task::perform(tokio::time::sleep(Duration::from_secs(4)), move |()| {
            Message::NoticeExpired(id)
        })
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// A client for the bucket, if it is still in the list.
    fn client(&mut self, bucket: &str) -> Option<Client> {
        if let Some(connection) = self.store.get(bucket) {
            return Some(self.connect_to(connection));
        }
        self.fail(format!("{bucket} is no longer in the list."));
        None
    }

    fn connect_to(&self, connection: &Connection) -> Client {
        match connection.provider {
            Provider::Gcp => Client::Gcs(self.gcs.clone(), connection.bucket.clone()),
            Provider::Aws | Provider::S3 => Client::S3(self.s3.client(connection)),
        }
    }

    /// Client of the open bucket.
    fn current(&mut self) -> Option<Client> {
        let bucket = self.here.as_ref()?.bucket.clone();
        self.client(&bucket)
    }

    /// Connection of the open bucket.
    pub(crate) fn connection(&self) -> Option<&Connection> {
        self.store.get(&self.here.as_ref()?.bucket)
    }

    fn root(&self, bucket: &str) -> String {
        self.store
            .get(bucket)
            .map_or_else(String::new, Connection::root)
    }

    /// Whether any bucket needs the Google sign-in.
    pub(crate) fn uses_google(&self) -> bool {
        let mut items = self.store.items.iter();
        items.any(|c| c.provider == Provider::Gcp)
    }

    pub(crate) fn cdn_url(&self, bucket: &str, object: &str) -> Option<String> {
        self.store.get(bucket)?.cdn_url(object)
    }

    /// CDN links of the selected objects, in listing order.
    pub(crate) fn selected_links(&self) -> Vec<String> {
        let Some(here) = &self.here else {
            return Vec::new();
        };
        self.rows
            .objects
            .iter()
            .filter(|o| self.table.is_selected(&o.name))
            .filter_map(|o| self.cdn_url(&here.bucket, &o.name))
            .collect()
    }

    // Connections

    fn load_account(&mut self) -> Task {
        self.account = Account::Checking;
        let auth = self.gcs.auth().clone();
        Task::perform(async move { auth.account().await }, Message::AccountLoaded)
    }

    /// Checks that the bucket can be opened before anything is saved.
    fn submit_form(&mut self) -> Task {
        let Some(Modal::Connect(form)) = &mut self.modal else {
            return Task::none();
        };
        if form.busy {
            return Task::none();
        }
        let checked = Connection {
            provider: form.provider,
            bucket: form.bucket.text.clone(),
            label: form.label.text.clone(),
            cdn: Some(form.cdn.text.clone()),
            endpoint: Some(form.endpoint.text.clone()),
            region: Some(form.region.text.clone()),
            profile: Some(form.profile.text.clone()),
        }
        .normalised();
        let connection = match checked {
            Ok(ok) => ok,
            Err(e) => {
                form.error = Some(e);
                return Task::none();
            }
        };
        if form.editing.is_none() && self.store.get(&connection.id()).is_some() {
            form.error = Some("This bucket is already in the list. Change it there.".into());
            return Task::none();
        }
        form.error = None;
        form.busy = true;
        let id = form.id;
        let client = self.connect_to(&connection);
        Task::perform(
            async move { client.list("", None).await.map(|_| ()) },
            move |r| Message::Verified(id, Box::new(connection.clone()), r),
        )
    }

    /// Saves connections and opens the first of them.
    fn connect(&mut self, new: Vec<Connection>, note: String) -> Task {
        let Some(first) = new.first().map(Connection::id) else {
            self.fail("This setup file has no buckets.");
            return Task::none();
        };
        if let Err(e) = self.store.upsert(new) {
            self.fail(e);
            return Task::none();
        }
        self.modal = None;
        let toast = self.toast(note);
        Task::batch([toast, self.open(first, String::new())])
    }

    /// Adds the buckets of a setup file that was opened or dropped.
    fn receive(&mut self, new: Vec<Connection>) -> Task {
        match &self.modal {
            None | Some(Modal::Connect(ConnectForm { busy: false, .. })) => {
                let note = format!("Added {}", format::count(new.len(), "bucket"));
                self.connect(new, note)
            }
            _ => {
                self.fail("Close the open dialog before adding a setup file.");
                Task::none()
            }
        }
    }

    pub(crate) fn object(&self, name: &str) -> Option<&Object> {
        self.rows.objects.iter().find(|o| o.name == name)
    }

    /// The selected object, when it is the only thing selected.
    pub(crate) fn focused(&self) -> Option<&Object> {
        let mut selected = self.table.selected();
        match (selected.next(), selected.next()) {
            (Some(name), None) => self.object(name),
            _ => None,
        }
    }

    fn matches_filter(&self, name: &str) -> bool {
        let prefix = self.here.as_ref().map_or(0, |h| h.prefix.len());
        let label = name.get(prefix..).unwrap_or(name);
        let filter = &self.filter.text;
        filter.is_empty() || label.to_lowercase().contains(&filter.to_lowercase())
    }

    /// Applies the filter, and drops rows it hides from the selection.
    fn refresh_visible(&mut self) {
        self.visible = (0..self.rows.folders.len() + self.rows.objects.len())
            .filter(|i| self.matches_filter(self.name_at(*i)))
            .collect();
        let shown: HashSet<&str> = self.visible.iter().map(|i| self.name_at(*i)).collect();
        if self.table.selected().any(|n| !shown.contains(n)) {
            let keep: Vec<String> = self
                .table
                .selected()
                .filter(|n| shown.contains(n))
                .map(str::to_owned)
                .collect();
            self.table.reset_selection();
            if let [only] = keep.as_slice() {
                self.table.select(only.clone());
            }
        }
    }

    fn name_at(&self, index: usize) -> &str {
        match self.rows.folders.get(index) {
            Some(folder) => folder,
            None => &self.rows.objects[index - self.rows.folders.len()].name,
        }
    }

    pub(crate) fn row_count(&self) -> usize {
        self.visible.len()
    }

    pub(crate) fn row_name(&self, row: usize) -> &str {
        self.name_at(self.visible[row])
    }

    /// The object in a row, or `None` for a folder.
    pub(crate) fn row_object(&self, row: usize) -> Option<&Object> {
        let index = self.visible[row].checked_sub(self.rows.folders.len())?;
        self.rows.objects.get(index)
    }

    pub(crate) fn download_plan(&self) -> Option<DownloadPlan> {
        let here = self.here.as_ref()?;
        let (folders, files): (Vec<_>, Vec<_>) = self
            .table
            .selected()
            .map(str::to_owned)
            .partition(|n| n.ends_with('/'));
        Some(DownloadPlan {
            bucket: here.bucket.clone(),
            prefix: here.prefix.clone(),
            folders,
            objects: files
                .iter()
                .filter_map(|n| self.object(n))
                .cloned()
                .collect(),
        })
    }

    // Browsing

    fn load_thumbnail(&mut self) -> Task {
        self.thumbnail = Loading::Idle;
        let Some(object) = self.focused().filter(|o| o.has_thumbnail()).cloned() else {
            return Task::none();
        };
        let Some(client) = self.current() else {
            return Task::none();
        };
        self.thumbnail = Loading::Busy;
        Task::perform(
            async move { (client.thumbnail(&object).await, object) },
            |(r, object)| Message::ThumbnailLoaded(Box::new(object), r),
        )
    }

    fn reset_rows(&mut self) {
        self.epoch += 1;
        self.rows = Rows::default();
        self.visible.clear();
        self.menu = None;
        self.thumbnail = Loading::Idle;
        self.table.reset_selection();
        self.loading_more = false;
    }

    fn leave(&mut self) {
        self.reset_rows();
        self.here = None;
        self.listing = Loading::Idle;
        self.filter = TextEdit::default();
        self.search.clear();
    }

    fn open(&mut self, bucket: String, prefix: String) -> Task {
        // Keep what is known about the bucket while moving between its folders.
        let known = self
            .here
            .take()
            .filter(|h| h.bucket == bucket)
            .and_then(|h| h.info);
        self.leave();
        let Some(client) = self.client(&bucket) else {
            return Task::none();
        };
        let info = if known.is_none() {
            let name = bucket.clone();
            Task::perform(async move { (client.bucket().await, name) }, |(r, n)| {
                Message::BucketInfo(n, r)
            })
        } else {
            Task::none()
        };
        self.here = Some(Location {
            root: self.root(&bucket),
            bucket,
            prefix,
            info: known,
        });
        Task::batch([self.list(None), info])
    }

    /// Loads the first page, or the page after `token`. Existing rows stay up
    /// until the answer arrives.
    fn list(&mut self, token: Option<String>) -> Task {
        let Some(client) = self.current() else {
            return Task::none();
        };
        let folder = self.here.as_ref().map_or("", |h| h.prefix.as_str());
        let prefix = format!("{folder}{}", self.search);
        self.epoch += 1;
        let epoch = self.epoch;
        let append = token.is_some();
        let folders_only = self.folders_only();
        self.loading_more = append;
        if !append {
            self.listing = Loading::Busy;
        }
        Task::perform(
            async move {
                let token = token.as_deref();
                if folders_only {
                    client.list_folders(&prefix, token).await
                } else {
                    client.list(&prefix, token).await
                }
            },
            move |result| Message::Listed {
                epoch,
                append,
                result,
            },
        )
    }

    pub(crate) fn folders_only(&self) -> bool {
        self.here.as_ref().is_some_and(|h| {
            self.folder_views
                .contains(&(h.bucket.clone(), h.prefix.clone()))
        })
    }

    fn listed(&mut self, epoch: u64, append: bool, result: Result<Listing, Error>) {
        if epoch != self.epoch {
            return;
        }
        self.loading_more = false;
        let page = match result {
            Ok(page) => page,
            Err(e) if append => return self.fail(format!("Could not load more: {e}")),
            Err(e) => {
                self.rows = Rows::default();
                self.visible.clear();
                self.table.reset_selection();
                self.listing = Loading::Failed(e);
                return;
            }
        };
        if !append {
            self.rows = Rows::default();
        }
        // The folder's own placeholder object is not a row.
        let own = self.here.as_ref().map(|h| h.prefix.as_str()).unwrap_or("");
        self.rows.folders.extend(page.prefixes);
        self.rows
            .objects
            .extend(page.objects.into_iter().filter(|o| o.name != own));
        self.rows.next = page.next_page_token;
        self.listing = Loading::Ready(());
        self.apply_sort();
    }

    fn apply_sort(&mut self) {
        let (key, ascending) = self.sort;
        self.rows.folders.sort();
        self.rows.objects.sort_by(|a, b| match key {
            SortKey::Name => a.name.cmp(&b.name),
            SortKey::Size => a.size.cmp(&b.size).then_with(|| a.name.cmp(&b.name)),
            SortKey::Updated => a.updated.cmp(&b.updated).then_with(|| a.name.cmp(&b.name)),
        });
        if !ascending {
            self.rows.objects.reverse();
            if key == SortKey::Name {
                self.rows.folders.reverse();
            }
        }
        self.refresh_visible();
    }

    // Transfers

    fn enqueue(&mut self, jobs: Vec<Job>) -> Task {
        for job in jobs {
            let id = self.id();
            self.queue.push_back(id);
            self.transfers.insert(
                id,
                Transfer {
                    job,
                    done: 0,
                    status: Status::Queued,
                    handle: None,
                },
            );
        }
        self.pump()
    }

    fn requeue(&mut self, id: u64) -> Task {
        if let Some(t) = self.transfers.get_mut(&id)
            && !t.status.is_active()
        {
            t.status = Status::Queued;
            t.done = 0;
            self.queue.push_back(id);
        }
        self.pump()
    }

    fn pump(&mut self) -> Task {
        let mut started = Vec::new();
        while self.running < transfer::CONCURRENCY {
            let Some(id) = self.queue.pop_front() else {
                break;
            };
            let Some(job) = self
                .transfers
                .get(&id)
                .filter(|t| t.status == Status::Queued) // not cancelled while waiting
                .map(|t| t.job.clone())
            else {
                continue;
            };
            let client = self.client(&job.bucket);
            let t = self.transfers.get_mut(&id).expect("looked up above");
            let Some(client) = client else {
                t.status = Status::Failed("The bucket was removed from this app".into());
                continue;
            };
            let (task, handle) = Task::run(transfer::run(client, job), move |event| {
                Message::Transfer(id, event)
            })
            .abortable();
            t.status = Status::Running;
            t.handle = Some(handle);
            self.running += 1;
            started.push(task);
        }
        Task::batch(started)
    }

    fn cancel(&mut self, id: u64) {
        let Some(t) = self.transfers.get_mut(&id) else {
            return;
        };
        if t.status == Status::Running {
            self.running -= 1;
        }
        if t.status.is_active() {
            t.status = Status::Cancelled;
            if let Some(handle) = t.handle.take() {
                handle.abort();
            }
        }
    }

    fn transfer_event(&mut self, id: u64, event: transfer::Event) -> Task {
        let Some(t) = self.transfers.get_mut(&id) else {
            return Task::none();
        };
        if t.status != Status::Running {
            return Task::none(); // cancelled; a last event was in flight
        }
        let result = match event {
            transfer::Event::Progress(n) => {
                t.done = n;
                return Task::none();
            }
            transfer::Event::Finished(result) => result,
        };
        t.handle = None;
        t.status = match result {
            Ok(Outcome::Done) => {
                t.done = t.job.total;
                Status::Done
            }
            Ok(Outcome::Exists) => Status::Exists,
            Err(e) => Status::Failed(e.to_string()),
        };
        self.running -= 1;
        let uploaded = t.job.is_upload().then(|| t.job.bucket.clone());
        let replaced = t.status == Status::Done && t.job.overwrite && uploaded.is_some();
        let mut next = self.pump();
        if replaced
            && let Some(bucket) = &uploaded
            && self.store.get(bucket).is_some_and(|c| c.cdn.is_some())
        {
            let note = "Replaced. The CDN may show the old file until its cache expires.";
            next = Task::batch([next, self.toast(note)]);
        }
        // Show new objects once the last upload to the open bucket is through.
        // Waiting jobs have the highest ids, so searching backwards is quick.
        if let Some(bucket) = uploaded
            && self.here.as_ref().is_some_and(|h| h.bucket == bucket)
            && !self
                .transfers
                .values()
                .rev()
                .any(|t| t.status.is_active() && t.job.is_upload() && t.job.bucket == bucket)
        {
            return Task::batch([next, self.list(None)]);
        }
        next
    }

    // Deleting

    fn delete_dialog(&mut self, id: u64) -> Option<&mut DeleteDialog> {
        match &mut self.modal {
            Some(Modal::Delete(dialog)) if dialog.id == id => Some(dialog),
            _ => None,
        }
    }

    fn ask_delete(&mut self, mut picked: Vec<String>) -> Task {
        if picked.is_empty() {
            return Task::none();
        }
        let Some(client) = self.current() else {
            return Task::none();
        };
        let Some(connection) = self.connection().cloned() else {
            return Task::none();
        };
        picked.sort();
        let (folders, files): (Vec<_>, Vec<_>) =
            picked.iter().cloned().partition(|n| n.ends_with('/'));
        let mut objects: Vec<Object> = files
            .iter()
            .filter_map(|n| self.object(n))
            .cloned()
            .collect();
        let id = self.id();
        self.modal = Some(Modal::Delete(DeleteDialog {
            id,
            connection: connection.id(),
            bucket: connection.bucket.clone(),
            root: connection.root(),
            picked,
            targets: Loading::Busy,
            typed: TextEdit::default(),
            progress: None,
            handle: None,
        }));
        Task::perform(
            async move {
                for folder in folders {
                    objects.extend(client.list_all(&folder).await?);
                }
                Ok(objects)
            },
            move |r| Message::DeleteListed(id, r),
        )
    }

    fn start_delete(&mut self) -> Task {
        let bucket = match &self.modal {
            Some(Modal::Delete(dialog)) => dialog.connection.clone(),
            _ => return Task::none(),
        };
        let Some(client) = self.client(&bucket) else {
            return Task::none();
        };
        let Some(Modal::Delete(dialog)) = &mut self.modal else {
            return Task::none();
        };
        if !dialog.can_delete() {
            return Task::none();
        }
        let Loading::Ready(objects) = &dialog.targets else {
            return Task::none();
        };
        let targets = objects.clone();
        let id = dialog.id;
        let stream = task::channel(8, async move |mut tx| {
            let mut progress = tx.clone();
            let report = client
                .delete(targets, |n| {
                    let _ = progress.try_send(Message::DeleteProgress(id, n));
                })
                .await;
            let _ = tx.send(Message::Deleted(id, report)).await;
        });
        let (task, handle) = Task::stream(stream).abortable();
        dialog.progress = Some(0);
        dialog.handle = Some(handle);
        task
    }
}

fn new_table() -> TableState {
    let mut table = TableState::new().key("files").multi_select(true);
    table.set_sort("name", rune_kit::SortDir::Ascending);
    table
}

fn first(paths: Option<Vec<PathBuf>>) -> Option<PathBuf> {
    paths?.into_iter().next()
}

fn plan_upload(target: Location, paths: Vec<PathBuf>) -> Task {
    let prefix = target.prefix.clone();
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || transfer::plan_uploads(&paths, &prefix))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
        },
        move |r| Message::UploadPlanned(target.clone(), r),
    )
}
