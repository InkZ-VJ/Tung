//! Application state and logic. Rendering lives in `view`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use iced::futures::SinkExt;
use iced::widget::text_editor;
use iced::{Subscription, Task, Theme, clipboard, keyboard, system, task, window};

use crate::auth;
use crate::connections::{self, Connection, Store};
use crate::gcs::{
    Bucket, Client, DeleteReport, Error, Listing, Object, Outcome, Preview, Thumbnail,
};
use crate::transfer::{self, Job, Kind};
use crate::{format, style, view};

pub fn run() -> iced::Result {
    iced::application(App::new, App::update, view::view)
        .title(App::title)
        .theme(App::theme)
        .subscription(App::subscription)
        .font(include_bytes!(
            "../assets/fonts/IBMPlexSansThai_400Regular.ttf"
        ))
        .font(include_bytes!(
            "../assets/fonts/IBMPlexSansThai_500Medium.ttf"
        ))
        .font(include_bytes!(
            "../assets/fonts/IBMPlexSansThai_600SemiBold.ttf"
        ))
        .default_font(style::FONT)
        .window(window::Settings {
            size: (1240.0, 800.0).into(),
            min_size: Some((1060.0, 560.0).into()),
            // Used on Windows and Linux; macOS takes it from the app bundle.
            icon: window_icon(),
            exit_on_close_request: false,
            ..Default::default()
        })
        .run()
}

fn window_icon() -> Option<window::Icon> {
    let png = include_bytes!("../assets/app/icon-256.png");
    let picture = image::load_from_memory(png).ok()?.into_rgba8();
    let (width, height) = picture.dimensions();
    window::icon::from_rgba(picture.into_raw(), width, height).ok()
}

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

pub struct Location {
    pub bucket: String,
    /// Empty, or ends with `/`.
    pub prefix: String,
    /// Unknown when the account may list objects but not read the bucket.
    pub info: Option<Bucket>,
}

impl Location {
    pub fn uri(&self) -> String {
        format!("gs://{}/{}", self.bucket, self.prefix)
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

pub enum Modal {
    Delete(DeleteDialog),
    Drop {
        paths: Vec<PathBuf>,
        target: String,
    },
    Preview {
        object: Object,
        body: Loading<PreviewBody>,
    },
    Quit(window::Id),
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
    /// Changing a saved bucket, whose name is fixed.
    pub editing: bool,
    pub bucket: String,
    pub label: String,
    pub cdn: String,
    pub busy: bool,
    pub error: Option<String>,
}

pub struct PreviewBody {
    pub content: Option<text_editor::Content>,
    pub truncated: bool,
}

pub struct DeleteDialog {
    /// Lets late answers for a dialog that was closed be ignored.
    id: u64,
    pub bucket: String,
    /// What the user picked: object names and folder prefixes.
    pub picked: Vec<String>,
    /// Everything that picks expand to.
    pub targets: Loading<Vec<Object>>,
    pub typed: String,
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
            && (!self.needs_typing() || self.typed.trim() == self.bucket)
    }
}

pub struct App {
    pub(crate) store: Store,
    pub(crate) gcs: Client,
    pub(crate) account: Account,
    login: Option<task::Handle>,
    pub(crate) here: Option<Location>,
    pub(crate) rows: Rows,
    pub(crate) listing: Loading<()>,
    pub(crate) loading_more: bool,
    /// Bucket and prefix of the places where files are hidden.
    folder_views: HashSet<(String, String)>,
    pub(crate) filter: String,
    /// Server-side name prefix below the current folder.
    pub(crate) search: String,
    pub(crate) sort: (SortKey, bool),
    pub(crate) selected: HashSet<String>,
    pub(crate) focused: Option<String>,
    /// Preview of the focused object, when it is an image.
    pub(crate) thumbnail: Loading<Thumbnail>,
    pub(crate) transfers: BTreeMap<u64, Transfer>,
    queue: VecDeque<u64>,
    running: usize,
    pub(crate) modal: Option<Modal>,
    pub(crate) notice: Option<Notice>,
    pub(crate) hovering_files: bool,
    dark: bool,
    /// Bumped whenever an outstanding listing becomes irrelevant.
    epoch: u64,
    next_id: u64,
}

#[derive(Debug, Clone)]
pub enum Message {
    ThemeMode(iced::theme::Mode),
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
    Filter(String),
    SearchPrefix,
    ClearSearch,
    Sort(SortKey),
    Focus(String),
    Unfocus,
    Toggle(String, bool),
    ToggleAll(bool),
    ClearSelection,
    Copy(String),
    PickFiles,
    PickFolder,
    UploadPicked(String, Option<Vec<PathBuf>>),
    UploadPlanned(String, Result<Vec<(PathBuf, String, u64)>, String>),
    FileHover(bool),
    FileDropped(PathBuf),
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
    DeleteTyped(String),
    ConfirmDelete,
    DeleteProgress(u64, usize),
    Deleted(u64, DeleteReport),
    OpenPreview(String),
    PreviewLoaded(String, Result<Preview, Error>),
    PreviewAction(text_editor::Action),
    ThumbnailLoaded(String, u64, Result<Thumbnail, Error>),
    OpenLink(String),
    CopySelectedLinks,
    AccountLoaded(Result<Option<String>, String>),
    SignIn,
    CancelSignIn,
    SignedIn(Result<(), String>),
    AddBucket,
    EditBucket(String),
    FormBucket(String),
    FormLabel(String),
    FormCdn(String),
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
    CloseRequested(window::Id),
    Quit(window::Id),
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
    pub fn new() -> (Self, Task<Message>) {
        Self::with_store(Store::load(&Store::default_dir()))
    }

    pub(crate) fn with_store((store, problem): (Store, Option<String>)) -> (Self, Task<Message>) {
        let first = store.items.first().map(|c| c.bucket.clone());
        let mut app = Self {
            store,
            gcs: Client::new(),
            account: Account::Checking,
            login: None,
            here: None,
            rows: Rows::default(),
            listing: Loading::Idle,
            loading_more: false,
            folder_views: HashSet::new(),
            filter: String::new(),
            search: String::new(),
            sort: (SortKey::Name, true),
            selected: HashSet::new(),
            focused: None,
            thumbnail: Loading::Idle,
            transfers: BTreeMap::new(),
            queue: VecDeque::new(),
            running: 0,
            modal: None,
            notice: None,
            hovering_files: false,
            dark: false,
            epoch: 0,
            next_id: 0,
        };
        if let Some(problem) = problem {
            app.fail(problem);
        }
        let start = Task::batch([
            system::theme().map(Message::ThemeMode),
            app.load_account(),
            first.map_or_else(Task::none, |b| Task::done(Message::Open(b, String::new()))),
        ]);
        (app, start)
    }

    fn title(&self) -> String {
        match &self.here {
            Some(l) => format!("{} · Buckets", l.uri()),
            None => "Buckets".into(),
        }
    }

    fn theme(&self) -> Theme {
        style::theme(self.dark)
    }

    fn subscription(&self) -> Subscription<Message> {
        let events = iced::event::listen_with(|event, _, _| match event {
            iced::Event::Window(window::Event::FileHovered(_)) => Some(Message::FileHover(true)),
            iced::Event::Window(window::Event::FilesHoveredLeft) => Some(Message::FileHover(false)),
            iced::Event::Window(window::Event::FileDropped(path)) => {
                Some(Message::FileDropped(path))
            }
            iced::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) => {
                match key.as_ref() {
                    keyboard::Key::Named(keyboard::key::Named::Escape) => Some(Message::CloseModal),
                    keyboard::Key::Named(keyboard::key::Named::F5) => Some(Message::Refresh),
                    keyboard::Key::Character("r") if modifiers.command() => Some(Message::Refresh),
                    _ => None,
                }
            }
            _ => None,
        });
        Subscription::batch([
            events,
            window::close_requests().map(Message::CloseRequested),
            system::theme_changes().map(Message::ThemeMode),
        ])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ThemeMode(mode) => self.dark = mode == iced::theme::Mode::Dark,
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
                // The focused object may have been replaced.
                if !append && let Some(name) = self.focused.clone() {
                    return self.focus(name);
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
            Message::Filter(text) => self.filter = text,
            Message::SearchPrefix => {
                self.search = std::mem::take(&mut self.filter);
                self.reset_rows();
                return self.list(None);
            }
            Message::ClearSearch => {
                self.search.clear();
                self.reset_rows();
                return self.list(None);
            }
            Message::Sort(key) => {
                self.sort = (key, self.sort.0 != key || !self.sort.1);
                self.apply_sort();
            }
            Message::Focus(name) => return self.focus(name),
            Message::Unfocus => self.focused = None,
            Message::Toggle(name, on) => {
                if on {
                    self.selected.insert(name);
                } else {
                    self.selected.remove(&name);
                }
            }
            Message::ClearSelection => self.selected.clear(),
            Message::ToggleAll(on) => {
                let visible: Vec<String> = self.visible().map(str::to_owned).collect();
                for name in visible {
                    if on {
                        self.selected.insert(name);
                    } else {
                        self.selected.remove(&name);
                    }
                }
            }
            Message::Copy(text) => {
                return Task::batch([clipboard::write(text), self.toast("Copied to clipboard")]);
            }
            Message::OpenLink(url) => {
                if let Err(e) = open::that_detached(&url) {
                    self.fail(format!("Could not open the browser: {e}"));
                }
            }
            Message::CopySelectedLinks => {
                let links = self.selected_links();
                if !links.is_empty() {
                    let note = format!("Copied {}", format::count(links.len(), "link"));
                    let copy = clipboard::write(links.join("\n"));
                    return Task::batch([copy, self.toast(note)]);
                }
            }
            Message::ThumbnailLoaded(name, generation, result) => {
                let current = self.focused.as_deref() == Some(&name)
                    && self
                        .object(&name)
                        .is_some_and(|o| o.generation == generation);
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

            Message::AddBucket => {
                let id = self.id();
                self.modal = Some(Modal::Connect(ConnectForm {
                    id,
                    ..Default::default()
                }));
            }
            Message::EditBucket(bucket) => {
                let id = self.id();
                if let Some(c) = self.store.get(&bucket) {
                    self.modal = Some(Modal::Connect(ConnectForm {
                        id,
                        editing: true,
                        bucket: c.bucket.clone(),
                        label: c.label.clone(),
                        cdn: c.cdn.clone().unwrap_or_default(),
                        ..Default::default()
                    }));
                }
            }
            Message::FormBucket(text) => self.edit_form(|f| f.bucket = text),
            Message::FormLabel(text) => self.edit_form(|f| f.label = text),
            Message::FormCdn(text) => self.edit_form(|f| f.cdn = text),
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
                    if let Err(e) = self.store.remove(&bucket) {
                        self.fail(e);
                        return Task::none();
                    }
                    if self.here.as_ref().is_some_and(|h| h.bucket == bucket) {
                        self.leave();
                    }
                    return self.toast(format!("Removed {bucket} from this app"));
                }
            }
            Message::PickSetup => {
                let dialog = rfd::AsyncFileDialog::new()
                    .add_filter("Setup file", &["json"])
                    .pick_file();
                return Task::perform(dialog, |f| {
                    Message::SetupPicked(f.map(|f| f.path().to_owned()))
                });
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
                let all = self.store.items.iter().map(|c| c.bucket.clone());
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
                    items.retain(|c| picked.contains(&c.bucket));
                    let dialog = rfd::AsyncFileDialog::new()
                        .set_file_name("bucket-setup.json")
                        .save_file();
                    return Task::perform(
                        async move {
                            let file = dialog.await?;
                            Some(connections::write(file.path(), &items).map_err(|e| e.to_string()))
                        },
                        Message::SetupSaved,
                    );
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

            // The dialogs must be created here, on the main thread, for macOS.
            Message::PickFiles => {
                if let Some(target) = self.here.as_ref().map(Location::uri) {
                    let dialog = rfd::AsyncFileDialog::new().pick_files();
                    return Task::perform(dialog, move |files| {
                        let paths = files.map(|f| f.iter().map(|f| f.path().to_owned()).collect());
                        Message::UploadPicked(target.clone(), paths)
                    });
                }
            }
            Message::PickFolder => {
                if let Some(target) = self.here.as_ref().map(Location::uri) {
                    let dialog = rfd::AsyncFileDialog::new().pick_folder();
                    return Task::perform(dialog, move |folder| {
                        let paths = folder.map(|f| vec![f.path().to_owned()]);
                        Message::UploadPicked(target.clone(), paths)
                    });
                }
            }
            Message::UploadPicked(target, paths) => {
                if let Some(paths) = paths {
                    return plan_upload(target, paths);
                }
            }
            Message::UploadPlanned(target, result) => match (result, parse_uri(&target)) {
                (Ok(files), Some((bucket, _))) => {
                    if files.is_empty() {
                        self.fail("Nothing to upload: no regular files found.");
                    }
                    let jobs = files.into_iter().map(|(source, name, total)| Job {
                        bucket: bucket.clone(),
                        kind: Kind::Upload { source, name },
                        total,
                        overwrite: false,
                    });
                    return self.enqueue(jobs.collect());
                }
                (Err(e), _) => self.fail(format!("Could not read the files to upload: {e}")),
                _ => {}
            },
            Message::FileHover(on) => self.hovering_files = on,
            Message::FileDropped(path) => {
                self.hovering_files = false;
                if let Some(new) = connections::sniff(&path) {
                    return self.receive(new);
                }
                match (&mut self.modal, &self.here) {
                    // One event arrives per file; collect them in one dialog.
                    (Some(Modal::Drop { paths, .. }), _) => paths.push(path),
                    (None, Some(here)) => {
                        self.modal = Some(Modal::Drop {
                            paths: vec![path],
                            target: here.uri(),
                        });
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
                    let dialog = rfd::AsyncFileDialog::new().set_file_name(file).save_file();
                    return Task::perform(dialog, move |file| {
                        Message::SaveAs(
                            bucket.clone(),
                            object.clone(),
                            file.map(|f| f.path().to_owned()),
                        )
                    });
                }
            }
            Message::SaveAs(bucket, object, dest) => {
                if let Some(dest) = dest {
                    return self.enqueue(vec![Job {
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
                    let dialog = rfd::AsyncFileDialog::new().pick_folder();
                    return Task::perform(dialog, move |dir| {
                        Message::DownloadInto(dir.map(|d| d.path().to_owned()), plan.clone())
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
                                objects.extend(client.list_all(&plan.bucket, folder).await?);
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
                    self.selected.clear();
                    let jobs = files.into_iter().map(|(object, dest)| Job {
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
            Message::DeleteTyped(text) => {
                if let Some(Modal::Delete(dialog)) = &mut self.modal {
                    dialog.typed = text;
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
                self.focused = None;
                self.selected.clear();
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
                if let (Some((client, bucket)), Some(object)) =
                    (self.current(), self.object(&name).cloned())
                {
                    self.modal = Some(Modal::Preview {
                        object: object.clone(),
                        body: Loading::Busy,
                    });
                    return Task::perform(
                        async move { client.preview(&bucket, &object).await },
                        move |r| Message::PreviewLoaded(name.clone(), r),
                    );
                }
            }
            Message::PreviewLoaded(name, result) => {
                if let Some(Modal::Preview { object, body }) = &mut self.modal
                    && object.name == name
                {
                    *body = match result {
                        Ok(Preview::Text { text, truncated }) => Loading::Ready(PreviewBody {
                            content: Some(text_editor::Content::with_text(&text)),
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
            Message::PreviewAction(action) => {
                // Read-only: selecting and scrolling work, typing doesn't.
                if !action.is_edit()
                    && let Some(Modal::Preview {
                        body: Loading::Ready(body),
                        ..
                    }) = &mut self.modal
                    && let Some(content) = &mut body.content
                {
                    content.perform(action);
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
                    self.selected.clear();
                    self.focused = None;
                    return self.list(None);
                }
            }
            Message::DismissNotice => self.notice = None,
            Message::CloseRequested(id) => {
                let deleting =
                    matches!(&self.modal, Some(Modal::Delete(d)) if d.progress.is_some());
                if deleting {
                    self.fail("A deletion is running. Stop it before quitting.");
                } else if self.transfers.values().any(|t| t.status.is_active()) {
                    self.modal = Some(Modal::Quit(id));
                } else {
                    return window::close(id);
                }
            }
            Message::Quit(id) => {
                // Dropping the tasks also removes partial downloads.
                return Task::done(Message::CancelAll).chain(window::close(id));
            }
        }
        Task::none()
    }

    fn fail(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            id: self.id(),
            error: true,
            text: text.into(),
        });
    }

    /// A confirmation that goes away by itself.
    fn toast(&mut self, text: impl Into<String>) -> Task<Message> {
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

    /// The client, if the bucket is still in the list.
    fn client(&mut self, bucket: &str) -> Option<Client> {
        if self.store.get(bucket).is_some() {
            return Some(self.gcs.clone());
        }
        self.fail(format!("{bucket} is no longer in the list."));
        None
    }

    /// Client and name of the open bucket.
    fn current(&mut self) -> Option<(Client, String)> {
        let bucket = self.here.as_ref()?.bucket.clone();
        Some((self.client(&bucket)?, bucket))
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
            .filter(|o| self.selected.contains(&o.name))
            .filter_map(|o| self.cdn_url(&here.bucket, &o.name))
            .collect()
    }

    // Connections

    fn load_account(&mut self) -> Task<Message> {
        self.account = Account::Checking;
        let auth = self.gcs.auth().clone();
        Task::perform(async move { auth.account().await }, Message::AccountLoaded)
    }

    fn edit_form(&mut self, edit: impl FnOnce(&mut ConnectForm)) {
        if let Some(Modal::Connect(form)) = &mut self.modal
            && !form.busy
        {
            form.error = None;
            edit(form);
        }
    }

    /// Checks that the bucket can be opened before anything is saved.
    fn submit_form(&mut self) -> Task<Message> {
        let Some(Modal::Connect(form)) = &mut self.modal else {
            return Task::none();
        };
        if form.busy {
            return Task::none();
        }
        let checked = connections::parse_bucket(&form.bucket).and_then(|bucket| {
            let cdn = connections::parse_cdn(&form.cdn)?;
            let label = form.label.trim().to_owned();
            Ok(Connection { bucket, label, cdn })
        });
        let connection = match checked {
            Ok(ok) => ok,
            Err(e) => {
                form.error = Some(e);
                return Task::none();
            }
        };
        if !form.editing && self.store.get(&connection.bucket).is_some() {
            form.error = Some("This bucket is already in the list. Change it there.".into());
            return Task::none();
        }
        form.error = None;
        form.busy = true;
        let id = form.id;
        let bucket = connection.bucket.clone();
        let client = self.gcs.clone();
        Task::perform(
            async move { client.list(&bucket, "", None, false).await.map(|_| ()) },
            move |r| Message::Verified(id, Box::new(connection.clone()), r),
        )
    }

    /// Saves connections and opens the first of them.
    fn connect(&mut self, new: Vec<Connection>, note: String) -> Task<Message> {
        let Some(first) = new.first().map(|c| c.bucket.clone()) else {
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
    fn receive(&mut self, new: Vec<Connection>) -> Task<Message> {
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

    pub(crate) fn matches_filter(&self, name: &str) -> bool {
        let prefix = self.here.as_ref().map_or(0, |h| h.prefix.len());
        let label = name.get(prefix..).unwrap_or(name);
        self.filter.is_empty() || label.to_lowercase().contains(&self.filter.to_lowercase())
    }

    /// Names of the rows that pass the filter.
    pub(crate) fn visible(&self) -> impl Iterator<Item = &str> {
        let folders = self.rows.folders.iter().map(String::as_str);
        let objects = self.rows.objects.iter().map(|o| o.name.as_str());
        folders.chain(objects).filter(|n| self.matches_filter(n))
    }

    pub(crate) fn download_plan(&self) -> Option<DownloadPlan> {
        let here = self.here.as_ref()?;
        let (folders, files): (Vec<_>, Vec<_>) = self
            .selected
            .iter()
            .cloned()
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

    fn focus(&mut self, name: String) -> Task<Message> {
        self.focused = Some(name.clone());
        self.thumbnail = Loading::Idle;
        let Some(object) = self.object(&name).filter(|o| o.has_thumbnail()).cloned() else {
            return Task::none();
        };
        let Some((client, bucket)) = self.current() else {
            return Task::none();
        };
        self.thumbnail = Loading::Busy;
        let generation = object.generation;
        Task::perform(
            async move { client.thumbnail(&bucket, &object).await },
            move |r| Message::ThumbnailLoaded(name.clone(), generation, r),
        )
    }

    fn reset_rows(&mut self) {
        self.epoch += 1;
        self.rows = Rows::default();
        self.selected.clear();
        self.focused = None;
        self.loading_more = false;
    }

    fn leave(&mut self) {
        self.reset_rows();
        self.here = None;
        self.listing = Loading::Idle;
        self.filter.clear();
        self.search.clear();
    }

    fn open(&mut self, bucket: String, prefix: String) -> Task<Message> {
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
            Task::perform(
                async move { (client.bucket(&name).await, name) },
                |(r, n)| Message::BucketInfo(n, r),
            )
        } else {
            Task::none()
        };
        self.here = Some(Location {
            bucket,
            prefix,
            info: known,
        });
        Task::batch([self.list(None), info])
    }

    /// Loads the first page, or the page after `token`. Existing rows stay up
    /// until the answer arrives.
    fn list(&mut self, token: Option<String>) -> Task<Message> {
        let Some((client, bucket)) = self.current() else {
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
                    client.list_folders(&bucket, &prefix, token).await
                } else {
                    client.list(&bucket, &prefix, token, false).await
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
                self.selected.clear();
                self.focused = None;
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

        let names: HashSet<&str> = self
            .rows
            .folders
            .iter()
            .map(String::as_str)
            .chain(self.rows.objects.iter().map(|o| o.name.as_str()))
            .collect();
        self.selected.retain(|n| names.contains(n.as_str()));
        if self.focused.as_deref().is_some_and(|f| !names.contains(f)) {
            self.focused = None;
        }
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
    }

    // Transfers

    fn enqueue(&mut self, jobs: Vec<Job>) -> Task<Message> {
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

    fn requeue(&mut self, id: u64) -> Task<Message> {
        if let Some(t) = self.transfers.get_mut(&id)
            && !t.status.is_active()
        {
            t.status = Status::Queued;
            t.done = 0;
            self.queue.push_back(id);
        }
        self.pump()
    }

    fn pump(&mut self) -> Task<Message> {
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

    fn transfer_event(&mut self, id: u64, event: transfer::Event) -> Task<Message> {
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

    fn ask_delete(&mut self, mut picked: Vec<String>) -> Task<Message> {
        if picked.is_empty() {
            return Task::none();
        }
        let Some((client, bucket)) = self.current() else {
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
            bucket: bucket.clone(),
            picked,
            targets: Loading::Busy,
            typed: String::new(),
            progress: None,
            handle: None,
        }));
        Task::perform(
            async move {
                for folder in folders {
                    objects.extend(client.list_all(&bucket, &folder).await?);
                }
                Ok(objects)
            },
            move |r| Message::DeleteListed(id, r),
        )
    }

    fn start_delete(&mut self) -> Task<Message> {
        let bucket = match &self.modal {
            Some(Modal::Delete(dialog)) => dialog.bucket.clone(),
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
        let targets = objects
            .iter()
            .map(|o| (o.name.clone(), o.generation))
            .collect();
        let id = dialog.id;
        let stream = iced::stream::channel(8, async move |mut tx| {
            let mut progress = tx.clone();
            let report = client
                .delete(&bucket, targets, |n| {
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

fn plan_upload(target: String, paths: Vec<PathBuf>) -> Task<Message> {
    let prefix = parse_uri(&target).map(|(_, p)| p).unwrap_or_default();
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

/// `gs://bucket/some/folder` or just `bucket`, to a bucket and folder prefix.
fn parse_uri(text: &str) -> Option<(String, String)> {
    let text = text.trim();
    let text = text.strip_prefix("gs://").unwrap_or(text);
    let (bucket, prefix) = text.split_once('/').unwrap_or((text, ""));
    if bucket.is_empty() {
        return None;
    }
    let mut prefix = prefix.to_owned();
    if !prefix.is_empty() && !prefix.ends_with('/') {
        prefix.push('/');
    }
    Some((bucket.to_owned(), prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_icon_decodes() {
        assert!(window_icon().is_some());
    }

    #[test]
    fn parses_uris() {
        let ok = |b: &str, p: &str| Some((b.to_owned(), p.to_owned()));
        assert_eq!(parse_uri("gs://b/x/y"), ok("b", "x/y/"));
        assert_eq!(parse_uri(" b "), ok("b", ""));
        assert_eq!(parse_uri("gs://"), None);
    }
}
