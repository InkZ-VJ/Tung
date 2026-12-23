use std::time::Duration;

use iced::widget::scrollable::{Direction, Scrollbar};
use iced::widget::text::Wrapping;
use iced::widget::{
    button, center, checkbox, column, container, image, mouse_area, opaque, progress_bar, row,
    rule, scrollable, space, stack, text, text_editor, text_input, tooltip,
};
use iced::{Alignment, ContentFit, Element, Fill, Font, Length, Theme};

use crate::app::{
    Account, App, ConnectForm, DeleteDialog, Loading, Message, Modal, Notice, SortKey, Status,
    Transfer,
};
use crate::auth;
use crate::connections::{self, Connection};
use crate::format;
use crate::gcs::{Error, Object};
use crate::icon::{Icon, icon};
use crate::style;

const SMALL: f32 = 13.0;
const BODY: f32 = 14.0;
const TITLE: f32 = 19.0;
const SIZE_W: f32 = 90.0;
const DATE_W: f32 = 130.0;
const MAX_TRANSFER_ROWS: usize = 100;

type El<'a> = Element<'a, Message>;
type ButtonStyle = fn(&Theme, button::Status) -> button::Style;

pub fn view(app: &App) -> El<'_> {
    let main: El = if app.store.items.is_empty() {
        welcome(app)
    } else {
        let mut work = column![browser(app)].height(Fill).width(Fill);
        if !app.transfers.is_empty() {
            work = work.push(container(transfers(app)).padding([0, 16]).width(Fill));
            work = work.push(space().height(16));
        }
        let mut body = row![sidebar(app), work].height(Fill);
        if let Some(object) = app.focused.as_deref().and_then(|n| app.object(n)) {
            body = body
                .push(rule::vertical(1).style(hairline))
                .push(details(app, object));
        }
        body.into()
    };

    let mut layers = stack![main];
    if let Some(modal) = &app.modal {
        layers = layers.push(overlay(dialog(modal, app)));
    } else if app.hovering_files {
        let label = match &app.here {
            Some(here) => format!("Drop to upload to {}", here.uri()),
            None => "Drop your setup file".into(),
        };
        let card = row![
            icon(Icon::Upload, 22.0, style::accent),
            text(label).size(16).font(style::MEDIUM)
        ]
        .spacing(12)
        .align_y(Alignment::Center);
        layers = layers.push(overlay(
            container(card).padding(28).style(style::dialog).into(),
        ));
    }
    if let Some(n) = &app.notice {
        layers = layers.push(toast(n));
    }
    layers.into()
}

// Building blocks

fn hairline(theme: &Theme) -> rule::Style {
    rule::Style {
        color: style::ink(theme, 0.1),
        ..rule::default(theme)
    }
}

/// A labelled button. Its icon takes the label's colour.
fn action<'a>(
    glyph: Option<Icon>,
    label: impl text::IntoFragment<'a>,
    look: ButtonStyle,
    message: Option<Message>,
) -> El<'a> {
    let enabled = message.is_some();
    let mut content = row![].spacing(7).align_y(Alignment::Center);
    if let Some(glyph) = glyph {
        content = content.push(icon(glyph, 15.0, move |theme| {
            let status = if enabled {
                button::Status::Active
            } else {
                button::Status::Disabled
            };
            look(theme, status).text_color
        }));
    }
    let label = text(label)
        .size(SMALL)
        .font(style::MEDIUM)
        .wrapping(Wrapping::None);
    button(content.push(label))
        .padding([7, 12])
        .style(look)
        .on_press_maybe(message)
        .into()
}

fn quiet<'a>(glyph: Icon, label: &'a str, message: Message) -> El<'a> {
    action(Some(glyph), label, style::quiet, Some(message))
}

fn plain(label: &str, message: Message) -> El<'_> {
    action(None, label, style::quiet, Some(message))
}

fn icon_button<'a>(glyph: Icon, hint: &'a str, message: Message) -> El<'a> {
    let target = button(icon(glyph, 16.0, style::subtle))
        .padding(7)
        .style(style::ghost)
        .on_press(message);
    hinted(target, text(hint).size(SMALL), tooltip::Position::Bottom)
}

fn hinted<'a>(
    target: impl Into<El<'a>>,
    hint: impl Into<El<'a>>,
    position: tooltip::Position,
) -> El<'a> {
    let hint = container(hint).padding([6, 10]).max_width(520);
    tooltip(target, hint, position)
        .delay(Duration::from_millis(350))
        .gap(6)
        .style(style::tooltip)
        .into()
}

fn muted<'a>(label: impl text::IntoFragment<'a>) -> text::Text<'a> {
    text(label).size(SMALL).style(style::muted)
}

fn title<'a>(label: impl text::IntoFragment<'a>) -> text::Text<'a> {
    text(label).size(TITLE).font(style::BOLD)
}

/// One line of text that is cut off instead of wrapping.
fn cell<'a>(content: impl Into<El<'a>>, width: impl Into<Length>) -> El<'a> {
    container(content).width(width).clip(true).into()
}

fn field<'a>(placeholder: &str, value: &str) -> text_input::TextInput<'a, Message> {
    text_input(placeholder, value)
        .size(BODY)
        .padding([9, 12])
        .style(style::input)
}

fn scroll<'a>(content: impl Into<El<'a>>) -> scrollable::Scrollable<'a, Message> {
    let bar = Scrollbar::new().width(8).scroller_width(6).margin(2);
    scrollable(content)
        .direction(Direction::Vertical(bar))
        .style(style::scroll)
}

fn toast(n: &Notice) -> El<'_> {
    let message = text(&n.text)
        .size(BODY)
        .wrapping(Wrapping::WordOrGlyph)
        .width(Length::Shrink);
    let mut content = row![container(message).max_width(620)]
        .spacing(14)
        .align_y(Alignment::Center);
    if n.error {
        let close = button(icon(Icon::Close, 16.0, |_| iced::Color::WHITE))
            .padding(4)
            .style(style::ghost)
            .on_press(Message::DismissNotice);
        content = content.push(close);
    }
    let card = container(content)
        .padding([11, 16])
        .style(style::toast(n.error));
    container(opaque(card))
        .width(Fill)
        .height(Fill)
        .align_x(Alignment::Center)
        .align_y(Alignment::End)
        .padding(24)
        .into()
}

// First run

fn welcome(app: &App) -> El<'_> {
    let ready = matches!(app.account, Account::SignedIn(_));
    let mut content = column![
        text("Browse and manage your bucket files")
            .size(26)
            .font(style::BOLD),
    ]
    .spacing(18)
    .align_x(Alignment::Center);
    let hint = if ready {
        "Open the setup file you were sent, or drop it on this window. Your buckets appear right away."
    } else {
        "Sign in with your Google work account to start."
    };
    content = content.push(
        text(hint)
            .size(15)
            .style(style::muted)
            .align_x(Alignment::Center)
            .width(440),
    );
    if ready {
        content = content.push(
            row![
                action(
                    Some(Icon::Import),
                    "Open setup file",
                    style::primary,
                    Some(Message::PickSetup)
                ),
                quiet(Icon::Plus, "Add a bucket", Message::AddBucket),
            ]
            .spacing(10),
        );
    }
    center(content.push(container(account(app)).width(if ready { 300 } else { 230 }))).into()
}

/// Who is signed in, or what to do about it.
fn account(app: &App) -> El<'_> {
    let sign_in = |label| {
        action(
            Some(Icon::Key),
            label,
            style::primary,
            Some(Message::SignIn),
        )
    };
    let stacked = |note: &'static str, button: El<'static>| -> El<'static> {
        column![muted(note).align_x(Alignment::Center), button]
            .spacing(8)
            .width(Fill)
            .align_x(Alignment::Center)
            .into()
    };
    match &app.account {
        Account::Checking => container(muted("Checking sign-in…"))
            .padding([6, 10])
            .into(),
        Account::SignedIn(email) => {
            let who = text(email)
                .size(12)
                .wrapping(Wrapping::WordOrGlyph)
                .width(Fill);
            let mut content = row![icon(Icon::User, 18.0, style::subtle), who]
                .spacing(9)
                .align_y(Alignment::Center);
            if !app.gcs.auth().is_emulator() {
                content = content.push(icon_button(
                    Icon::Refresh,
                    "Sign in with another account",
                    Message::SignIn,
                ));
            }
            container(content).padding([2, 10]).into()
        }
        Account::SignedOut => container(sign_in("Sign in with Google"))
            .center_x(Fill)
            .into(),
        Account::SigningIn => stacked(
            "Finish the sign-in in your browser.",
            plain("Cancel", Message::CancelSignIn),
        ),
        Account::Missing => stacked(
            "Google Cloud CLI is needed to sign in. Install it, then restart this app.",
            quiet(
                Icon::External,
                "Get Google Cloud CLI",
                Message::OpenLink(auth::INSTALL_URL.into()),
            ),
        ),
    }
}

// Sidebar

fn sidebar(app: &App) -> El<'_> {
    let current = app.here.as_ref().map(|h| h.bucket.as_str());
    let items = app.store.items.iter().map(|c| {
        let active = current == Some(&c.bucket);
        let detail = match &c.cdn {
            Some(cdn) => cdn.split_once("://").map_or(cdn.as_str(), |(_, host)| host),
            None if c.label.is_empty() => "No CDN address",
            None => &c.bucket,
        };
        let label = column![
            text(c.title())
                .size(BODY)
                .font(style::MEDIUM)
                .wrapping(Wrapping::WordOrGlyph),
            text(detail)
                .size(12)
                .style(style::muted)
                .wrapping(Wrapping::WordOrGlyph),
        ]
        .width(Fill);
        let mut content = row![label].spacing(4).align_y(Alignment::Center);
        if active {
            let edit = Message::EditBucket(c.bucket.clone());
            content = content.push(icon_button(Icon::Settings, "Bucket settings", edit));
        }
        button(content)
            .width(Fill)
            .padding([8, 10])
            .style(style::item(active))
            .on_press(Message::Open(c.bucket.clone(), String::new()))
            .into()
    });
    let entry = |glyph, label: &'static str, message| {
        let content = row![
            icon(glyph, 16.0, style::subtle),
            text(label).size(SMALL).font(style::MEDIUM)
        ]
        .spacing(10)
        .align_y(Alignment::Center);
        button(content)
            .width(Fill)
            .padding([8, 10])
            .style(style::ghost)
            .on_press(message)
    };
    let content = column![
        container(text("Buckets").size(TITLE).font(style::BOLD)).padding([6, 10]),
        scroll(column(items).spacing(3)).height(Fill),
        rule::horizontal(1).style(hairline),
        column![
            entry(Icon::Plus, "Add bucket", Message::AddBucket),
            entry(Icon::Import, "Open setup file", Message::PickSetup),
            entry(Icon::Share, "Create setup file", Message::AskShare),
        ]
        .spacing(1),
        rule::horizontal(1).style(hairline),
        account(app),
    ]
    .spacing(10);
    container(content)
        .padding([14, 10])
        .width(250)
        .height(Fill)
        .style(style::sidebar)
        .into()
}

// Object list

fn breadcrumbs(app: &App) -> El<'_> {
    let Some(here) = &app.here else {
        return space().into();
    };
    let name = app
        .store
        .get(&here.bucket)
        .map_or(here.bucket.as_str(), Connection::title);
    let crumb = |label: String, prefix: String| -> El<'_> {
        let last = prefix == here.prefix;
        let label = text(label)
            .size(TITLE)
            .font(if last { style::BOLD } else { style::FONT })
            .style(if last { text::default } else { style::muted })
            .wrapping(Wrapping::None);
        button(label)
            .padding([2, 6])
            .style(style::ghost)
            .on_press(Message::Open(here.bucket.clone(), prefix))
            .into()
    };
    let mut crumbs = row![crumb(name.to_owned(), String::new())].align_y(Alignment::Center);
    let mut end = 0;
    for part in here.prefix.split_inclusive('/') {
        end += part.len();
        crumbs = crumbs
            .push(icon(Icon::Chevron, 15.0, style::subtle))
            .push(crumb(
                part.trim_end_matches('/').to_owned(),
                here.prefix[..end].to_owned(),
            ));
    }
    crumbs.wrap().into()
}

fn browser(app: &App) -> El<'_> {
    if app.here.is_none() {
        return center(muted("Choose a bucket on the left.")).into();
    }
    let top = row![
        container(breadcrumbs(app)).width(Fill),
        icon_button(Icon::Refresh, "Refresh", Message::Refresh),
        quiet(Icon::FolderUp, "Upload folder", Message::PickFolder),
        action(
            Some(Icon::Upload),
            "Upload files",
            style::primary,
            Some(Message::PickFiles)
        ),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let search = stack![
        field("Filter, or press Enter to search by prefix", &app.filter)
            .on_input(Message::Filter)
            .on_submit(Message::SearchPrefix)
            .size(SMALL)
            .padding(iced::Padding::from([8, 12]).left(34))
            .width(340),
        container(icon(Icon::Search, 15.0, style::subtle)).padding(iced::Padding::from([10, 12])),
    ];
    let on = app.folders_only();
    let folders_only = action(
        Some(Icon::Folder),
        "Folders only",
        if on { style::toggled } else { style::quiet },
        Some(Message::FoldersOnly(!on)),
    );
    let mut tools = row![search, folders_only]
        .spacing(8)
        .align_y(Alignment::Center);
    if !app.search.is_empty() {
        tools = tools
            .push(muted(format!("Names starting with “{}”", app.search)))
            .push(plain("Clear", Message::ClearSearch));
    }
    // Takes the place of the search field, so the list doesn't move.
    if !app.selected.is_empty() {
        let clear = icon_button(Icon::Close, "Clear selection", Message::ClearSelection);
        let count = muted(format!("{} selected", app.selected.len())).wrapping(Wrapping::None);
        tools = row![clear, count, space::horizontal()]
            .spacing(8)
            .align_y(Alignment::Center);
        if !app.selected_links().is_empty() {
            tools = tools.push(quiet(Icon::Link, "Copy links", Message::CopySelectedLinks));
        }
        tools = tools
            .push(quiet(Icon::Download, "Download", Message::DownloadSelected))
            .push(action(
                Some(Icon::Trash),
                "Delete",
                style::danger,
                Some(Message::AskDelete(app.selected.iter().cloned().collect())),
            ));
    }

    let body: El = match &app.listing {
        Loading::Failed(e) => container(failure(app, e)).padding([16, 22]).into(),
        Loading::Busy if app.rows.folders.is_empty() && app.rows.objects.is_empty() => {
            center(muted("Loading…")).into()
        }
        _ => rows(app),
    };
    column![
        container(column![top, tools.height(36)].spacing(12)).padding([16, 16]),
        container(body).height(Fill),
    ]
    .width(Fill)
    .height(Fill)
    .into()
}

fn failure<'a>(app: &'a App, error: &'a Error) -> El<'a> {
    let sign_in = matches!(error, Error::Auth(_) | Error::Api { status: 401, .. })
        && app.account != Account::Missing;
    let advice = match error {
        _ if sign_in => "Sign in with Google to continue. Your last sign-in may have expired.",
        Error::Auth(_) => "",
        Error::Api { status: 403, .. } => {
            "Your Google account isn't allowed to do this. Ask an admin for access to the \
             bucket, or sign in with another account."
        }
        Error::Network(_) => "Check your internet connection.",
        _ => "",
    };
    let mut content = column![
        text("This folder could not be opened")
            .size(16)
            .font(style::BOLD),
    ]
    .spacing(10)
    .max_width(560);
    if !advice.is_empty() {
        content = content.push(text(advice).size(BODY));
    }
    let mut actions = row![].spacing(8);
    if sign_in {
        actions = actions.push(action(
            Some(Icon::Key),
            "Sign in with Google",
            style::primary,
            (app.account != Account::SigningIn).then_some(Message::SignIn),
        ));
    }
    content
        .push(muted(error.to_string()).wrapping(Wrapping::WordOrGlyph))
        .push(actions.push(quiet(Icon::Refresh, "Try again", Message::Refresh)))
        .into()
}

fn rows(app: &App) -> El<'_> {
    let here = app.here.as_ref().expect("rows need a location");
    let folders_only = app.folders_only();
    if app.rows.folders.is_empty() && app.rows.objects.is_empty() {
        if folders_only {
            let (note, button) = if app.loading_more {
                ("Looking for folders…", plain("Stop", Message::StopLoading))
            } else if app.rows.next.is_some() {
                (
                    "No folders found so far.",
                    plain("Keep looking", Message::LoadMore),
                )
            } else {
                (
                    "No folders here.",
                    plain("Show files", Message::FoldersOnly(false)),
                )
            };
            let content = column![muted(note), button]
                .spacing(12)
                .align_x(Alignment::Center);
            return center(content).into();
        }
        return center(muted(if app.search.is_empty() {
            "This folder is empty. Drop files here to upload them."
        } else {
            "No names start with that prefix."
        }))
        .into();
    }

    let visible = app.visible().count();
    let all_selected = visible > 0 && app.visible().all(|n| app.selected.contains(n));
    let heading = |label: &'static str, key: SortKey| {
        let mut content = row![
            text(label)
                .size(12)
                .font(style::MEDIUM)
                .style(style::muted)
                .wrapping(Wrapping::None)
        ]
        .spacing(4)
        .align_y(Alignment::Center);
        if app.sort.0 == key {
            let arrow = if app.sort.1 { Icon::Up } else { Icon::Down };
            content = content.push(icon(arrow, 12.0, style::subtle));
        }
        button(content)
            .padding([4, 0])
            .style(|theme, _| button::Style {
                text_color: theme.palette().text,
                ..Default::default()
            })
            .on_press(Message::Sort(key))
    };
    let header = container(
        row![
            checkbox(all_selected)
                .size(16)
                .style(style::check)
                .on_toggle(Message::ToggleAll),
            cell(heading("Name", SortKey::Name), Fill),
            cell(heading("Size", SortKey::Size), SIZE_W),
            cell(heading("Updated (UTC)", SortKey::Updated), DATE_W),
        ]
        .spacing(12)
        .align_y(Alignment::Center),
    )
    .padding([2, 26]);

    let skip = here.prefix.len();
    let line = |name: &str, glyph: Icon, press: Message, size: String, updated: String| {
        let key = name.to_owned();
        let folder = name.ends_with('/');
        let label = name[skip..].trim_end_matches('/');
        // A folder can be called "/", which would leave nothing to show.
        let label = if label.is_empty() {
            &name[skip..]
        } else {
            label
        };
        let tint = if folder { style::accent } else { style::subtle };
        let content = row![
            checkbox(app.selected.contains(name))
                .size(16)
                .style(style::check)
                .on_toggle(move |on| Message::Toggle(key.clone(), on)),
            cell(
                row![
                    icon(glyph, 18.0, tint),
                    text(label.to_owned())
                        .size(BODY)
                        .font(if folder { style::MEDIUM } else { style::FONT })
                        .wrapping(Wrapping::None)
                ]
                .spacing(11)
                .align_y(Alignment::Center),
                Fill
            ),
            cell(muted(size).wrapping(Wrapping::None), SIZE_W),
            cell(muted(updated).wrapping(Wrapping::None), DATE_W),
        ]
        .spacing(12)
        .align_y(Alignment::Center);
        let active = app.focused.as_deref() == Some(name) || app.selected.contains(name);
        button(content)
            .padding([8, 10])
            .width(Fill)
            .style(style::item(active))
            .on_press(press)
    };

    let folders = app
        .rows
        .folders
        .iter()
        .filter(|f| app.matches_filter(f))
        .map(|f| {
            let open = Message::Open(here.bucket.clone(), f.clone());
            line(f, Icon::Folder, open, String::new(), String::new()).into()
        });
    let connection = app.store.get(&here.bucket);
    let objects = app
        .rows
        .objects
        .iter()
        .filter(|o| app.matches_filter(&o.name))
        .map(|o| {
            let entry = line(
                &o.name,
                Icon::for_type(&o.content_type),
                Message::Focus(o.name.clone()),
                format::bytes(o.size),
                format::timestamp(&o.updated),
            );
            match connection.and_then(|c| c.cdn_label(&o.name)) {
                Some(url) => {
                    let hint = text(url).size(SMALL).wrapping(Wrapping::WordOrGlyph);
                    hinted(entry, hint, tooltip::Position::FollowCursor)
                }
                None => entry.into(),
            }
        });
    let mut list = column(folders.chain(objects)).spacing(1).width(Fill);
    if visible == 0 {
        list = list.push(container(muted("No loaded row matches the filter.")).padding(12));
    }
    let total = app.rows.folders.len() + app.rows.objects.len();
    let mut footer = row![].spacing(12).align_y(Alignment::Center);
    if folders_only {
        let found = format::count(total, "folder");
        footer = if app.loading_more {
            footer
                .push(muted(format!("{found} so far, still looking…")))
                .push(plain("Stop", Message::StopLoading))
        } else if app.rows.next.is_some() {
            footer
                .push(muted(format!("{found} so far, there may be more")))
                .push(plain("Keep looking", Message::LoadMore))
        } else {
            footer.push(muted(format!("{found}, files are hidden")))
        };
    } else if app.rows.next.is_some() {
        footer = footer
            .push(muted(format!(
                "First {total} loaded. Sorting and filtering cover these only."
            )))
            .push(action(
                None,
                if app.loading_more {
                    "Loading…"
                } else {
                    "Load more"
                },
                style::quiet,
                (!app.loading_more).then_some(Message::LoadMore),
            ));
    } else {
        footer = footer.push(muted(format::count(total, "item")));
    }
    list = list.push(container(footer).padding([12, 10]));

    column![
        header,
        scroll(container(list).padding([0, 16]))
            .width(Fill)
            .height(Fill)
    ]
    .spacing(2)
    .into()
}

// Details

fn details<'a>(app: &'a App, object: &'a Object) -> El<'a> {
    let bucket = app.here.as_ref().map_or("", |h| h.bucket.as_str());
    let file = object.name.rsplit('/').next().unwrap_or(&object.name);

    let picture = |content: El<'a>| -> El<'a> {
        container(content)
            .center_x(Fill)
            .center_y(180)
            .padding(8)
            .style(style::inset)
            .into()
    };
    let preview = match &app.thumbnail {
        Loading::Ready(t) => picture(
            image(t.handle.clone())
                .content_fit(ContentFit::ScaleDown)
                .width(Fill)
                .height(Fill)
                .into(),
        ),
        Loading::Busy => picture(muted("Loading image…").into()),
        Loading::Failed(_) => picture(muted("No preview for this image").into()),
        Loading::Idle => {
            let glyph = Icon::for_type(&object.content_type);
            picture(icon(glyph, 44.0, |t| style::tone(t, 0.35)).into())
        }
    };

    let mut content = column![
        row![
            text(file)
                .size(16)
                .font(style::BOLD)
                .wrapping(Wrapping::WordOrGlyph)
                .width(Fill),
            icon_button(Icon::Close, "Close", Message::Unfocus)
        ]
        .spacing(8),
        preview,
    ]
    .spacing(16);

    if let Some(connection) = app.store.get(bucket)
        && let Some(url) = connection.cdn_url(&object.name)
    {
        let label = connection.cdn_label(&object.name).unwrap_or_default();
        content = content.push(
            container(
                column![
                    text("CDN address")
                        .size(12)
                        .font(style::MEDIUM)
                        .style(style::muted),
                    text(label).size(SMALL).wrapping(Wrapping::WordOrGlyph),
                    row![
                        action(
                            Some(Icon::Copy),
                            "Copy link",
                            style::primary,
                            Some(Message::Copy(url.clone()))
                        ),
                        quiet(Icon::External, "Open", Message::OpenLink(url)),
                    ]
                    .spacing(8),
                ]
                .spacing(9),
            )
            .padding(12)
            .width(Fill)
            .style(style::highlight),
        );
    }

    let mut actions = row![quiet(
        Icon::Download,
        "Download",
        Message::DownloadOne(object.name.clone())
    )]
    .spacing(8);
    if !object.has_thumbnail() {
        actions = actions.push(quiet(
            Icon::Eye,
            "Preview",
            Message::OpenPreview(object.name.clone()),
        ));
    }
    content = content.push(actions);

    let fact = |label: &'static str, value: String| {
        row![
            muted(label).width(76),
            text(value)
                .size(SMALL)
                .wrapping(Wrapping::WordOrGlyph)
                .width(Fill)
        ]
        .spacing(8)
    };
    let or_dash = |s: &str| {
        if s.is_empty() {
            "—".into()
        } else {
            s.to_owned()
        }
    };
    let mut facts = column![fact("Size", format::bytes(object.size))].spacing(8);
    if let Loading::Ready(t) = &app.thumbnail {
        facts = facts.push(fact("Pixels", format!("{} × {}", t.width, t.height)));
    }
    facts = facts
        .push(fact("Type", or_dash(&object.content_type)))
        .push(fact(
            "Updated",
            format!("{} UTC", format::timestamp(&object.updated)),
        ))
        .push(fact("Storage", or_dash(&object.storage_class)));
    let uri = format!("gs://{bucket}/{}", object.name);
    content = content
        .push(facts)
        .push(rule::horizontal(1).style(hairline))
        .push(
            row![
                quiet(Icon::Copy, "Copy gs:// path", Message::Copy(uri)),
                space::horizontal(),
                icon_button(
                    Icon::Trash,
                    "Delete",
                    Message::AskDelete(vec![object.name.clone()])
                ),
            ]
            .align_y(Alignment::Center),
        );
    container(scroll(content.padding(16)))
        .width(310)
        .height(Fill)
        .into()
}

// Transfers

fn transfers(app: &App) -> El<'_> {
    let count = |f: fn(&Status) -> bool| app.transfers.values().filter(|t| f(&t.status)).count();
    let active = count(Status::is_active);
    let failed = count(|s| matches!(s, Status::Failed(_)));
    let exists = count(|s| *s == Status::Exists);
    let done = count(|s| *s == Status::Done);
    let mut summary = vec![format!("{done} done")];
    if active > 0 {
        summary.insert(0, format!("{active} in progress"));
    }
    if exists > 0 {
        summary.push(format!("{exists} already there"));
    }
    if failed > 0 {
        summary.push(format!("{failed} failed"));
    }

    let mut head = row![
        text("Transfers").size(BODY).font(style::BOLD),
        muted(summary.join(", ")),
        space::horizontal()
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    if active > 0 {
        head = head.push(plain("Cancel all", Message::CancelAll));
    }
    if active < app.transfers.len() {
        head = head.push(plain("Clear finished", Message::ClearFinished));
    }

    // What needs attention first, then what is moving, then history.
    let mut order: Vec<_> = app.transfers.iter().collect();
    order.sort_by_key(|(id, t)| {
        let rank = match t.status {
            Status::Failed(_) | Status::Exists => 0,
            Status::Running => 1,
            Status::Queued => 2,
            Status::Done | Status::Cancelled => 3,
        };
        (rank, **id)
    });
    let hidden = order.len().saturating_sub(MAX_TRANSFER_ROWS);
    let mut list = column(
        order
            .into_iter()
            .take(MAX_TRANSFER_ROWS)
            .map(|(id, t)| transfer_row(app, *id, t)),
    )
    .spacing(2);
    if hidden > 0 {
        list = list.push(muted(format!("and {hidden} more")));
    }

    let list = container(list.width(Fill)).padding(iced::Padding::ZERO.right(12));
    container(column![head, scroll(list).height(Length::Shrink)].spacing(8))
        .padding(12)
        .max_height(220)
        .width(Fill)
        .style(style::outlined)
        .into()
}

fn transfer_row<'a>(app: &App, id: u64, t: &'a Transfer) -> El<'a> {
    let state: El = match &t.status {
        Status::Running => {
            // Decompressed downloads can exceed the stored size.
            let part = t.done as f32 / t.job.total.max(1) as f32;
            row![
                progress_bar(0.0..=1.0, part.min(1.0))
                    .length(90)
                    .girth(6)
                    .style(style::progress),
                muted(format!(
                    "{} of {}",
                    format::bytes(t.done),
                    format::bytes(t.job.total)
                ))
                .wrapping(Wrapping::None)
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into()
        }
        Status::Queued => muted("Waiting").into(),
        Status::Done => text("Done").size(SMALL).style(text::success).into(),
        Status::Cancelled => muted("Cancelled").into(),
        Status::Exists => text("Already exists, not replaced")
            .size(SMALL)
            .style(text::warning)
            .into(),
        Status::Failed(e) => text(e)
            .size(SMALL)
            .style(text::danger)
            .wrapping(Wrapping::WordOrGlyph)
            .into(),
    };
    let link = match &t.job.kind {
        crate::transfer::Kind::Upload { name, .. } => app.cdn_url(&t.job.bucket, name),
        _ => None,
    };
    let button: El = match (&t.status, link) {
        (s, _) if s.is_active() => icon_button(Icon::Close, "Cancel", Message::CancelTransfer(id)),
        (Status::Exists, _) => plain("Replace", Message::Replace(id)),
        (Status::Failed(_) | Status::Cancelled, _) => plain("Retry", Message::Retry(id)),
        (Status::Done, Some(url)) => quiet(Icon::Link, "Copy link", Message::Copy(url)),
        _ => space().into(),
    };
    let glyph = if t.job.is_upload() {
        Icon::Upload
    } else {
        Icon::Download
    };
    row![
        icon(glyph, 15.0, style::subtle),
        cell(
            text(format::ellipsis(&t.job.target(), 80))
                .size(SMALL)
                .wrapping(Wrapping::None),
            Length::FillPortion(3)
        ),
        container(state).width(Length::FillPortion(2)),
        container(button).align_right(108),
    ]
    .spacing(10)
    .height(Length::Shrink)
    .align_y(Alignment::Center)
    .into()
}

// Dialogs

fn overlay<'a>(content: El<'a>) -> El<'a> {
    opaque(mouse_area(
        center(opaque(content)).padding(30).style(style::scrim),
    ))
}

fn dialog<'a>(modal: &'a Modal, app: &'a App) -> El<'a> {
    let (width, content) = match modal {
        Modal::Connect(form) => (500, connect_dialog(form)),
        Modal::Remove { bucket } => {
            let content = column![
                title("Remove this bucket from the app?"),
                text(format!(
                    "{bucket} is removed from the list on this computer. Files in the bucket are \
                     not touched."
                ))
                .size(BODY),
                buttons("Remove", Some(Message::RemoveBucket), true, "Cancel"),
            ];
            (460, content.spacing(16).into())
        }
        Modal::Share(picked) => {
            let list = column(app.store.items.iter().map(|c| {
                let bucket = c.bucket.clone();
                let tick = checkbox(picked.contains(&c.bucket))
                    .label(c.title())
                    .text_size(BODY)
                    .size(16)
                    .spacing(10)
                    .style(style::check)
                    .on_toggle(move |on| Message::ShareToggle(bucket.clone(), on));
                column![
                    tick,
                    container(muted(&c.bucket).wrapping(Wrapping::WordOrGlyph))
                        .padding(iced::Padding::ZERO.left(26))
                ]
                .into()
            }))
            .spacing(10);
            let content = column![
                title("Create a setup file"),
                text("Opening this file in the app adds these buckets and their CDN addresses.")
                    .size(BODY),
                container(scroll(list.width(Fill))).max_height(260),
                muted(
                    "It holds no passwords or keys. Each person signs in with their own Google \
                     account, which needs access to the buckets."
                ),
                buttons(
                    "Save setup file",
                    (!picked.is_empty()).then_some(Message::SaveSetup),
                    false,
                    "Cancel"
                ),
            ];
            (480, content.spacing(16).into())
        }
        Modal::Delete(d) => (520, delete_dialog(d, app)),
        Modal::Drop { paths, target } => {
            let names = paths.iter().take(8).map(|p| {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                let slash = if p.is_dir() { "/" } else { "" };
                text(format!("{name}{slash}")).size(BODY).into()
            });
            let mut list = column(names).spacing(2);
            if paths.len() > 8 {
                list = list.push(muted(format!("and {} more", paths.len() - 8)));
            }
            let content = column![
                title(format!("Upload {}?", format::count(paths.len(), "item"))),
                text(format!("To {target}"))
                    .size(BODY)
                    .wrapping(Wrapping::WordOrGlyph),
                boxed(list),
                muted("Files that already exist are not replaced."),
                buttons("Upload", Some(Message::ConfirmDrop), false, "Cancel"),
            ];
            (480, content.spacing(16).into())
        }
        Modal::Preview { object, body } => {
            let inner: El = match body {
                Loading::Failed(e) => text(e.to_string()).size(BODY).style(text::danger).into(),
                Loading::Ready(p) => match &p.content {
                    Some(content) => text_editor(content)
                        .on_action(Message::PreviewAction)
                        .font(Font::MONOSPACE)
                        .size(SMALL)
                        .padding(12)
                        .height(Fill)
                        .into(),
                    None => center(muted("This file is not text. Download it to open it.")).into(),
                },
                _ => center(muted("Loading…")).into(),
            };
            let cut = matches!(body, Loading::Ready(p) if p.truncated);
            let content = column![
                row![
                    text(&object.name)
                        .size(16)
                        .font(style::BOLD)
                        .wrapping(Wrapping::WordOrGlyph)
                        .width(Fill),
                    icon_button(Icon::Close, "Close", Message::CloseModal)
                ]
                .spacing(12),
                container(inner).height(Fill),
                muted(if cut {
                    format!("First 64 KiB of {}", format::bytes(object.size))
                } else {
                    format::bytes(object.size)
                }),
            ];
            (900, content.spacing(12).into())
        }
        Modal::Quit(id) => {
            let content = column![
                title("Transfers are still running"),
                text("Quitting cancels them. Finished files are kept.").size(BODY),
                buttons("Quit", Some(Message::Quit(*id)), true, "Keep running"),
            ];
            (420, content.spacing(16).into())
        }
    };
    container(content)
        .padding(24)
        .max_width(width)
        .style(style::dialog)
        .into()
}

fn boxed<'a>(content: impl Into<El<'a>>) -> El<'a> {
    container(content)
        .padding(12)
        .width(Fill)
        .style(style::inset)
        .into()
}

fn buttons<'a>(label: &'a str, confirm: Option<Message>, danger: bool, cancel: &'a str) -> El<'a> {
    let look: ButtonStyle = if danger {
        style::danger
    } else {
        style::primary
    };
    row![
        space::horizontal(),
        plain(cancel, Message::CloseModal),
        action(None, label, look, confirm),
    ]
    .spacing(8)
    .into()
}

fn connect_dialog(form: &ConnectForm) -> El<'_> {
    let labelled = |label: &'static str, input: El<'static>| {
        column![text(label).size(SMALL).font(style::MEDIUM), input].spacing(5)
    };
    let mut bucket = field("my-assets", &form.bucket).on_submit(Message::SubmitForm);
    if !form.editing {
        bucket = bucket.on_input(Message::FormBucket);
    }

    let example = match connections::parse_cdn(&form.cdn) {
        Ok(Some(cdn)) => format!(
            "banner/sale.png opens as {}",
            connections::cdn_url(&cdn, "banner/sale.png")
        ),
        _ => "Leave empty if this bucket has no CDN.".into(),
    };

    let mut content = column![
        title(if form.editing {
            "Bucket settings"
        } else {
            "Add a bucket"
        }),
        labelled("Bucket name", bucket.into()),
        column![
            labelled(
                "CDN address (optional)",
                field("cdn.example.com", &form.cdn)
                    .on_input(Message::FormCdn)
                    .on_submit(Message::SubmitForm)
                    .into()
            ),
            muted(example).wrapping(Wrapping::WordOrGlyph)
        ]
        .spacing(5),
        labelled(
            "Display name (optional)",
            field("Product images", &form.label)
                .on_input(Message::FormLabel)
                .on_submit(Message::SubmitForm)
                .into()
        ),
    ]
    .spacing(16);
    if let Some(error) = &form.error {
        content = content.push(
            text(error)
                .size(SMALL)
                .style(text::danger)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }
    let mut end = row![].spacing(8);
    if form.editing {
        end = end.push(quiet(
            Icon::Trash,
            "Remove",
            Message::AskRemove(form.bucket.clone()),
        ));
    }
    let label = match (form.busy, form.editing) {
        (true, _) => "Checking access…",
        (_, true) => "Save",
        _ => "Connect",
    };
    end = end
        .push(space::horizontal())
        .push(plain("Cancel", Message::CloseModal))
        .push(action(
            None,
            label,
            style::primary,
            (!form.busy).then_some(Message::SubmitForm),
        ));
    content.push(end).into()
}

fn delete_dialog<'a>(d: &'a DeleteDialog, app: &App) -> El<'a> {
    let mut content = column![].spacing(16);
    let close = |label: &'static str| row![space::horizontal(), plain(label, Message::CloseModal)];
    let targets = match &d.targets {
        Loading::Ready(t) => t,
        Loading::Failed(e) => {
            return content
                .push(title("Could not list what would be deleted"))
                .push(text(e.to_string()).size(BODY).style(text::danger))
                .push(close("Close"))
                .into();
        }
        _ => {
            return content
                .push(title("Counting files…"))
                .push(close("Cancel"))
                .into();
        }
    };

    if let Some(n) = d.progress {
        let bar = progress_bar(0.0..=targets.len() as f32, n as f32)
            .girth(8)
            .style(style::progress);
        return content
            .push(title("Deleting…"))
            .push(bar)
            .push(muted(format!(
                "{n} of {}",
                format::count(targets.len(), "file")
            )))
            .push(close("Stop"))
            .into();
    }

    let bytes: u64 = targets.iter().map(|o| o.size).sum();
    content = content
        .push(title(format!(
            "Delete {} ({})?",
            format::count(targets.len(), "file"),
            format::bytes(bytes)
        )))
        .push(
            text(format!("From {}", d.bucket))
                .size(BODY)
                .wrapping(Wrapping::WordOrGlyph),
        );
    let mut list = column(
        d.picked
            .iter()
            .take(8)
            .map(|name| text(name).size(BODY).wrapping(Wrapping::WordOrGlyph).into()),
    )
    .spacing(2);
    if d.picked.len() > 8 {
        list = list.push(muted(format!("and {} more", d.picked.len() - 8)));
    }
    content = content.push(boxed(list));

    let info = app.here.as_ref().and_then(|h| h.info.as_ref());
    let (recovery, permanent) = match info {
        Some(b) if b.versioned() => (
            "Versioning is on for this bucket, so an admin can bring files back.".to_owned(),
            false,
        ),
        Some(b) => match b.soft_delete_days() {
            Some(days) => (
                format!(
                    "An admin can restore deleted files for {}.",
                    format::count(days as usize, "day")
                ),
                false,
            ),
            None => (
                "This bucket keeps no copies. This can't be undone.".to_owned(),
                true,
            ),
        },
        None => (
            "Could not check whether this bucket keeps copies. Assume this can't be undone."
                .to_owned(),
            true,
        ),
    };
    content = content.push(text(recovery).size(BODY).style(if permanent {
        text::danger
    } else {
        style::muted
    }));
    if d.needs_typing() && !targets.is_empty() {
        content = content.push(
            column![
                text("Type the bucket name to confirm")
                    .size(SMALL)
                    .font(style::MEDIUM),
                field(&d.bucket, &d.typed)
                    .on_input(Message::DeleteTyped)
                    .on_submit(Message::ConfirmDelete),
            ]
            .spacing(5),
        );
    }
    let confirm = d.can_delete().then_some(Message::ConfirmDelete);
    content
        .push(buttons("Delete", confirm, true, "Cancel"))
        .into()
}
