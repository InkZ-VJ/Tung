use std::borrow::Cow;

use rune::{Align, Color, Cx, El, Icon, ScrollSpec, Tx, col, color::hex, el, icon, row, text};
use rune_kit::shell::{Sidebar, SidebarRow, SidebarToggle, SplitView, Toolbar};
use rune_kit::{
    Button, ButtonVariant, Cell, Checkbox, ControlSize, Dialog, Field, IconButton,
    IconButtonVariant, Kit, MenuItem, PaletteSeed, Progress, SegmentedControl, SortDir, Spinner,
    Table, TableColumn, TextInput, Toast, ToastRegion, context_menu,
};

use crate::app::{
    Account, App, ConnectForm, DeleteDialog, Loading, Message, Modal, SortKey, Status, Transfer,
};
use crate::connections::{self, Connection, Provider};
use crate::storage::{Error, Object};
use crate::transfer::Kind;
use crate::ui::send;
use crate::{auth, aws, format, icon};

const MAX_TRANSFER_ROWS: usize = 100;

fn kit(dark: bool) -> Kit {
    thread_local! {
        static KITS: [Kit; 2] = [palette(false), palette(true)];
    }
    KITS.with(|kits| kits[usize::from(dark)].clone())
}

fn palette(dark: bool) -> Kit {
    let color = |light, dark_color| hex(if dark { dark_color } else { light }).expect("a colour");
    let mut kit = Kit::from_palette(PaletteSeed {
        bg: color("#ffffff", "#15181d"),
        fg: color("#171c26", "#e6e9ee"),
        accent: color("#2457d6", "#6b9bff"),
    });
    // The derived surfaces pick up the accent's blue; keep them neutral.
    kit.c.bg_button_neutral = color("#ffffff", "#262a32");
    kit.c.layer_01 = color("#ffffff", "#1d2127");
    kit.c.bg_deep = color("#f3f5f8", "#0f1216");
    kit.c.page = kit.c.bg_deep;
    kit.c.border_base = color("#dfe3e9", "#2c3139");
    kit
}

/// The one accented button in a group.
fn accented(k: &Kit, button: Button) -> Button {
    let fill = k.c.icon_accent;
    let ink = if k.dark {
        hex("#10141b").expect("a colour")
    } else {
        Color::WHITE
    };
    button
        .variant(ButtonVariant::Submit)
        .skin_with(move |skin| {
            skin.fill(fill)
                .sheen(None)
                .shadows(Vec::new())
                .ring(None)
                .hover(fill.alpha(0.88))
                .pressed(fill.alpha(0.78))
                .ink(ink)
                .icon(ink)
        })
}

/// A handler that sends the message.
fn on(message: Message) -> impl Fn(&mut App, &mut Tx) + 'static {
    move |app, tx| send(app, message.clone(), tx)
}

pub fn view(app: &App, cx: &mut Cx<App>) -> El {
    let k = &kit(cx.system_dark());
    let mut layer = Vec::new();
    let main = if app.store.items.is_empty() {
        welcome(app, k)
    } else {
        workspace(app, cx, k, &mut layer)
    };
    dialogs(app, k, &mut layer);
    if app.hovering_files && app.modal.is_none() {
        layer.push(drop_hint(app, k));
    }
    if let Some(n) = &app.notice {
        let mut toast = Toast::new("notice", n.text.clone()).wrap_title(true);
        if n.error {
            toast = toast
                .icon(k, k.glyph.circle_x)
                .on_close(|app: &mut App| app.notice = None);
        }
        layer.push(ToastRegion::new().toast(toast.build(k)).build(k));
    }
    let body = col()
        .key("window")
        .w_full()
        .h_full()
        .fill(k.c.page)
        .child(main)
        .on_drop_files(|app: &mut App, files, tx| {
            send(app, Message::FilesDropped(files.to_vec()), tx);
        })
        .on_drop_hover(|app: &mut App, over, tx| send(app, Message::FileHover(over), tx));
    rune_kit::root(body, layer)
}

// Building blocks

fn button(glyph: Option<&'static Icon>, label: &str, variant: ButtonVariant) -> Button {
    let button = Button::new(label)
        .variant(variant)
        .control_size(ControlSize::Regular);
    match glyph {
        Some(glyph) => button.leading_with(move |color| icon(glyph, 15.0).color(color)),
        None => button,
    }
}

fn action(k: &Kit, glyph: &'static Icon, label: &str, message: Message) -> El {
    button(Some(glyph), label, ButtonVariant::Neutral)
        .on_press(on(message))
        .build(k)
        .key(format!("action-{label}"))
}

fn primary(k: &Kit, glyph: Option<&'static Icon>, label: &str, message: Message) -> El {
    accented(k, button(glyph, label, ButtonVariant::Submit))
        .on_press(on(message))
        .build(k)
        .key(format!("primary-{label}"))
}

fn icon_button(k: &Kit, glyph: &'static Icon, help: &str, message: Message) -> El {
    IconButton::new(glyph)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Regular)
        .help(help)
        .on_press(on(message))
        .build(k)
        .key(format!("icon-{help}"))
}

fn body(k: &Kit, content: impl Into<Cow<'static, str>>) -> El {
    text(content.into().as_ref())
        .font(k.ty.ui)
        .color(k.c.text_base)
}

fn muted(k: &Kit, content: impl AsRef<str>) -> El {
    text(content.as_ref())
        .font(k.ty.text_small)
        .color(k.c.text_muted)
}

fn heading(k: &Kit, content: impl AsRef<str>) -> El {
    text(content.as_ref())
        .font(k.ty.ui_medium)
        .color(k.c.text_base)
}

fn centered(content: El) -> El {
    col().w_full().grow(1.0).min_h(0.0).center().child(content)
}

/// A message with a button below it, in the middle of an empty area.
fn placeholder(k: &Kit, note: &str, button: Option<El>) -> El {
    let mut content = col().items_center().gap(12.0).child(muted(k, note));
    if let Some(button) = button {
        content = content.child(button);
    }
    centered(content)
}

fn drop_hint(app: &App, k: &Kit) -> El {
    let label = match &app.here {
        Some(here) => format!("Drop to upload to {}", here.uri()),
        None => "Drop your setup file".into(),
    };
    col()
        .key("drop-hint")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(k.c.scrim)
        .child(
            row()
                .items_center()
                .gap(12.0)
                .padding(24.0)
                .radius(k.radius.lg)
                .fill(k.c.bg_base)
                .box_shadows_slice(&k.elevation.overlay)
                .child(icon(&icon::UPLOAD, 20.0).color(k.c.icon_accent))
                .child(heading(k, label)),
        )
}

// First run

fn welcome(app: &App, k: &Kit) -> El {
    let ready = matches!(app.account, Account::SignedIn(_));
    let content = col()
        .items_center()
        .gap(16.0)
        .child(
            text("Browse and manage your bucket files")
                .font(rune::TextStyle::new(24.0, 600.0))
                .color(k.c.text_base),
        )
        .child(
            body(
                k,
                "Open the setup file you were sent, or drop it on this window. \
                 Your buckets appear right away.",
            )
            .color(k.c.text_muted)
            .align(Align::Center)
            .wrap()
            .max_w(420.0),
        )
        .child(
            row()
                .gap(8.0)
                .child(primary(
                    k,
                    Some(&icon::IMPORT),
                    "Open setup file",
                    Message::PickSetup,
                ))
                .child(action(k, &icon::PLUS, "Add a bucket", Message::AddBucket)),
        );
    let mut google = col().w(260.0).items_center().gap(8.0).pt(12.0);
    if !ready {
        google = google.child(muted(
            k,
            "Buckets on Google Cloud also need you to sign in.",
        ));
    }
    col()
        .w_full()
        .h_full()
        .window_drag()
        .child(centered(content.child(google.child(account(app, k)))))
}

/// Who is signed in, or what to do about it.
fn account(app: &App, k: &Kit) -> El {
    let stacked = |note: &str, button: El| {
        col()
            .items_center()
            .gap(8.0)
            .child(muted(k, note).align(Align::Center).wrap().max_w(210.0))
            .child(button)
    };
    let content = match &app.account {
        Account::Checking => muted(k, "Checking sign-in…"),
        Account::SignedIn(email) => {
            let mut content = row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(icon(&icon::USER, 17.0).color(k.c.icon_muted))
                .child(
                    muted(k, email)
                        .truncate()
                        .grow(1.0)
                        .help_when_truncated(email.clone()),
                );
            if !app.gcs.auth().is_emulator() {
                content = content.child(icon_button(
                    k,
                    &icon::REFRESH,
                    "Sign in with another account",
                    Message::SignIn,
                ));
            }
            content
        }
        // The first step is another one while there are no buckets.
        Account::SignedOut if app.store.items.is_empty() => {
            action(k, &icon::KEY, "Sign in with Google", Message::SignIn)
        }
        Account::SignedOut => primary(k, Some(&icon::KEY), "Sign in with Google", Message::SignIn),
        Account::SigningIn => stacked(
            "Finish the sign-in in your browser.",
            button(None, "Cancel", ButtonVariant::Neutral)
                .on_press(on(Message::CancelSignIn))
                .build(k)
                .key("cancel-sign-in"),
        ),
        Account::Missing => stacked(
            "Signing in to Google needs the Google Cloud CLI. Install it, then restart this app.",
            action(
                k,
                &icon::EXTERNAL,
                "Get Google Cloud CLI",
                Message::OpenLink(auth::INSTALL_URL.into()),
            ),
        ),
    };
    content.key("account")
}

// Window layout

fn workspace(app: &App, cx: &mut Cx<App>, k: &Kit, layer: &mut Vec<El>) -> El {
    let toolbar = Toolbar::new()
        .leading(breadcrumbs(app, k))
        .trailing(icon_button(
            k,
            &icon::REFRESH,
            "Refresh (⌘R)",
            Message::Refresh,
        ))
        .trailing(action(
            k,
            &icon::FOLDER_UP,
            "Upload folder",
            Message::PickFolder,
        ))
        .trailing(primary(
            k,
            Some(&icon::UPLOAD),
            "Upload files",
            Message::PickFiles,
        ))
        .trailing(
            IconButton::new(&rune_kit::shell::INSPECTOR)
                .variant(IconButtonVariant::GhostMuted)
                .expanded(app.inspector.is_open())
                .help("Details")
                .on_press(|app: &mut App| app.inspector.toggle())
                .build(k)
                .key("inspector-toggle"),
        );
    SplitView::new(browser(app, k, layer))
        .sidebar(
            &app.sidebar,
            |app: &mut App| &mut app.sidebar,
            sidebar(app, k),
        )
        .inspector(
            &app.inspector,
            |app: &mut App| &mut app.inspector,
            inspector(app, k),
        )
        .toolbar(toolbar)
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .sidebar_padding(14.0, 8.0)
        .sidebar_toggle(
            SidebarToggle::new()
                .past_lights(16.0)
                .edge(14.0)
                .in_header(),
        )
        .reduced_motion(cx.is_reduced_motion())
        .build(k)
}

fn sidebar(app: &App, k: &Kit) -> El {
    let current = app.here.as_ref().map(|h| h.bucket.as_str());
    let command = |glyph, label: &str, message| {
        SidebarRow::new(label)
            .icon(glyph)
            .height(30.0)
            .on_select(on(message))
            .build(k)
            .key(format!("command-{label}"))
    };
    let mut list = Sidebar::new().label("Buckets").row_gap(2.0);
    for c in &app.store.items {
        let id = c.id();
        let active = current == Some(id.as_str());
        let detail = match &c.cdn {
            Some(cdn) => cdn.split_once("://").map_or(cdn.as_str(), |(_, host)| host),
            None if c.label.is_empty() => "No CDN address",
            None => &c.bucket,
        };
        let detail = match c.provider {
            Provider::Gcp => detail.to_owned(),
            Provider::Aws | Provider::S3 => format!("S3 · {detail}"),
        };
        let mut line = SidebarRow::new(c.title())
            .subtitle(detail)
            .height(44.0)
            .selected(active)
            .on_select(on(Message::Open(id.clone(), String::new())));
        if active {
            line = line.trailing(icon_button(
                k,
                &icon::SETTINGS,
                "Bucket settings",
                Message::EditBucket(id.clone()),
            ));
        }
        list = list.child(line.build(k).key(format!("bucket-{id}")));
    }
    let list = list
        .footer(command(&icon::PLUS, "Add bucket", Message::AddBucket))
        .footer(command(
            &icon::IMPORT,
            "Open setup file",
            Message::PickSetup,
        ))
        .footer(command(
            &icon::SHARE,
            "Create setup file",
            Message::AskShare,
        ));
    if !app.uses_google() {
        return list.build(k);
    }
    list.footer(el().w_full().h(1.0).fill(k.c.border_muted))
        .footer(col().w_full().px(8.0).py(6.0).child(account(app, k)))
        .build(k)
}

fn breadcrumbs(app: &App, k: &Kit) -> El {
    let Some(here) = &app.here else {
        return row();
    };
    let name = app
        .store
        .get(&here.bucket)
        .map_or(here.bucket.as_str(), Connection::title);
    let crumb = |label: &str, prefix: &str| {
        let last = prefix == here.prefix;
        el().key(format!("crumb-{prefix}"))
            .role("button")
            .label(format!("Open {label}"))
            .focusable(true)
            .px(6.0)
            .py(3.0)
            .radius(k.radius.sm)
            .hover(k.c.hover)
            .child(
                text(label)
                    .font(if last { k.ty.body_medium } else { k.ty.body })
                    .color(if last { k.c.text_base } else { k.c.text_muted }),
            )
            .on_press(on(Message::Open(here.bucket.clone(), prefix.to_owned())))
    };
    let mut crumbs = row().items_center().gap(1.0).child(crumb(name, ""));
    let mut end = 0;
    for part in here.prefix.split_inclusive('/') {
        end += part.len();
        crumbs = crumbs
            .child(icon(&icon::CHEVRON, 13.0).color(k.c.icon_faint))
            .child(crumb(part.trim_end_matches('/'), &here.prefix[..end]));
    }
    crumbs
}

// Object list

fn browser(app: &App, k: &Kit, layer: &mut Vec<El>) -> El {
    if app.here.is_none() {
        return placeholder(k, "Choose a bucket on the left.", None);
    }
    let on_only = app.folders_only();
    let mut tools = row()
        .w_full()
        .items_center()
        .gap(8.0)
        .px(10.0)
        .pt(4.0)
        .pb(10.0)
        .child(
            TextInput::new(&app.filter)
                .placeholder("Filter, or Return to search by prefix")
                .leading_icon(&icon::SEARCH)
                .on_edit(|app: &mut App| &mut app.filter)
                .on_change(on(Message::FilterChanged))
                .on_submit(on(Message::SearchPrefix))
                .build(k)
                .key("filter")
                .w(280.0)
                .shrink(),
        )
        .child(
            Button::new("Folders only")
                .variant(if on_only {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Neutral
                })
                .control_size(ControlSize::Regular)
                .pressed(on_only)
                .leading_with(|color| icon(&icon::FOLDER, 15.0).color(color))
                .on_press(on(Message::FoldersOnly(!on_only)))
                .build(k)
                .key("folders-only"),
        );
    if !app.search.is_empty() {
        tools = tools
            .child(muted(k, format!("Names starting with “{}”", app.search)).truncate())
            .child(icon_button(
                k,
                &icon::CLOSE,
                "Clear search",
                Message::ClearSearch,
            ));
    }

    let empty = app.rows.folders.is_empty() && app.rows.objects.is_empty();
    let content = match &app.listing {
        Loading::Failed(e) => failure(app, k, e),
        Loading::Busy if empty => centered(Spinner::new().build(k)),
        _ if empty => nothing_here(app, k),
        _ => table(app, k, layer),
    };
    let mut page = col()
        .key("browser")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(tools)
        .child(content);
    if !empty {
        page = page.child(status_bar(app, k));
    }
    if !app.transfers.is_empty() {
        page = page.child(transfers(app, k));
    }
    page
}

fn nothing_here(app: &App, k: &Kit) -> El {
    let button = |label, message| {
        Button::new(label)
            .on_press(on(message))
            .build(k)
            .key("empty-action")
    };
    let (note, action) = if app.folders_only() {
        if app.loading_more {
            (
                "Looking for folders…",
                Some(button("Stop", Message::StopLoading)),
            )
        } else if app.rows.next.is_some() {
            (
                "No folders found so far.",
                Some(button("Keep looking", Message::LoadMore)),
            )
        } else {
            (
                "No folders here.",
                Some(button("Show files", Message::FoldersOnly(false))),
            )
        }
    } else if app.search.is_empty() {
        (
            "This folder is empty. Drop files here to upload them.",
            None,
        )
    } else {
        ("No names start with that prefix.", None)
    };
    placeholder(k, note, action)
}

fn failure(app: &App, k: &Kit, error: &Error) -> El {
    let on_s3 = app.connection().filter(|c| c.provider != Provider::Gcp);
    let sign_in = on_s3.is_none()
        && matches!(error, Error::Auth(_) | Error::Api { status: 401, .. })
        && app.account != Account::Missing;
    let advice: Cow<str> = match (error, on_s3) {
        _ if sign_in => {
            "Sign in with Google to continue. Your last sign-in may have expired.".into()
        }
        (Error::AwsLogin(_), _) if app.aws_login.is_some() => {
            "Finish the sign-in in your browser.".into()
        }
        (Error::AwsLogin(_), _) => "Sign in with AWS to continue.".into(),
        (Error::Api { status: 403, .. }, Some(c)) => format!(
            "The access key in the AWS profile “{}” was refused. Check the key, or ask an \
             admin for access to the bucket.",
            c.profile()
        )
        .into(),
        (Error::Api { status: 403, .. }, None) => {
            "Your Google account isn't allowed to do this. Ask an admin for access to the \
             bucket, or sign in with another account."
                .into()
        }
        (Error::Network(_), _) => "Check your internet connection.".into(),
        _ => "".into(),
    };
    let mut content = col()
        .max_w(460.0)
        .gap(10.0)
        .child(heading(k, "This folder could not be opened"));
    if !advice.is_empty() {
        content = content.child(body(k, advice.into_owned()).wrap());
    }
    let mut actions = row().gap(8.0).pt(4.0);
    if sign_in && app.account != Account::SigningIn {
        actions = actions.child(primary(
            k,
            Some(&icon::KEY),
            "Sign in with Google",
            Message::SignIn,
        ));
    }
    if let Error::AwsLogin(profile) = error {
        actions = actions.child(if app.aws_login.is_some() {
            button(None, "Cancel", ButtonVariant::Neutral)
                .on_press(on(Message::CancelAwsSignIn))
                .build(k)
                .key("cancel-aws-sign-in")
        } else {
            let message = Message::AwsSignIn(profile.clone());
            primary(k, Some(&icon::KEY), "Sign in with AWS", message)
        });
    }
    centered(
        content
            .child(muted(k, error.to_string()).wrap_anywhere().selectable(true))
            .child(actions.child(action(k, &icon::REFRESH, "Try again", Message::Refresh))),
    )
}

fn table(app: &App, k: &Kit, layer: &mut Vec<El>) -> El {
    let kit = k.clone();
    let table = Table::new(
        |app: &App| &app.table,
        |app: &mut App| &mut app.table,
        App::row_count,
        |app: &App, i| Cow::Borrowed(app.row_name(i)),
    )
    .name("Files")
    .column(
        TableColumn::new("name", "Name")
            .flex(1.0)
            .min(180.0)
            .sortable(),
    )
    .column(
        TableColumn::new("size", "Size")
            .width(90.0)
            .align(Align::End)
            .sortable(),
    )
    .column(
        TableColumn::new("updated", "Updated (UTC)")
            .width(140.0)
            .sortable(),
    )
    .cell(
        move |app: &App, i, column| match (column, app.row_object(i)) {
            ("name", object) => name_cell(app, &kit, i, object),
            ("size", Some(o)) => Cell::text(format::bytes(o.size)).muted(),
            ("updated", Some(o)) => Cell::text(format::timestamp(&o.updated)).muted(),
            _ => Cell::text(""),
        },
    )
    .row(|app: &App, i, line| {
        let name = app.row_name(i).to_owned();
        let url = app
            .here
            .as_ref()
            .filter(|_| app.row_object(i).is_some())
            .and_then(|h| app.store.get(&h.bucket)?.cdn_label(&name));
        let line = line.on_secondary_press(move |app: &mut App, at, tx| {
            send(app, Message::OpenMenu(name.clone(), at), tx);
        });
        match url {
            Some(url) => line.help(url),
            None => line,
        }
    })
    .on_sort(|app: &mut App, column, direction, tx| {
        let key = match column {
            "size" => SortKey::Size,
            "updated" => SortKey::Updated,
            _ => SortKey::Name,
        };
        send(app, Message::Sort(key, direction == SortDir::Ascending), tx);
    })
    .on_select(|app: &mut App, _, tx| send(app, Message::Selected, tx))
    .on_open(|app: &mut App, name, tx| send(app, Message::Activate(name.to_owned()), tx))
    .scroll_bar(true)
    .build(app, k)
    .w_full()
    .grow(1.0)
    .min_h(0.0);
    if app.row_count() == 0 {
        return placeholder(k, "No loaded row matches the filter.", None);
    }
    menu(app, k, table, layer)
}

fn name_cell(app: &App, k: &Kit, i: usize, object: Option<&Object>) -> Cell {
    let name = app.row_name(i);
    let skip = app.here.as_ref().map_or(0, |h| h.prefix.len());
    let short = name.get(skip..).unwrap_or(name);
    let label = match short.trim_end_matches('/') {
        // A folder can be called "/", which would leave nothing to show.
        "" => short,
        label => label,
    };
    let line = row().w_full().items_center().gap(9.0);
    let line = match object {
        Some(o) => line
            .child(icon(icon::for_type(&o.content_type), 16.0).color(k.c.icon_muted))
            .child(body(k, label.to_owned()).truncate_middle()),
        // Opens on the first click, so nobody has to know about double clicks.
        None => line
            .child(icon(&icon::FOLDER, 16.0).color(k.c.icon_accent))
            .child(
                heading(k, label)
                    .key("open")
                    .truncate_middle()
                    .cursor(rune::Cursor::Pointer)
                    .on_press(on(Message::Activate(name.to_owned()))),
            ),
    };
    Cell::el(line).label(label)
}

fn menu(app: &App, k: &Kit, table: El, layer: &mut Vec<El>) -> El {
    let choose = |message: Message| {
        move |app: &mut App, tx: &mut Tx| {
            app.menu = None;
            send(app, message.clone(), tx);
        }
    };
    let mut menu = context_menu("file-menu", table, app.menu);
    if let Some(object) = app.focused() {
        let name = object.name.clone();
        let here = app.here.as_ref().expect("rows need a location");
        if let Some(url) = app.cdn_url(&here.bucket, &name) {
            menu = menu
                .item(
                    MenuItem::new("Copy CDN link")
                        .icon(&icon::LINK)
                        .on_select_tx(choose(Message::Copy(url.clone()))),
                )
                .item(
                    MenuItem::new("Open in browser")
                        .icon(&icon::EXTERNAL)
                        .on_select_tx(choose(Message::OpenLink(url))),
                )
                .separator();
        }
        menu = menu.item(
            MenuItem::new(if here.root.starts_with("s3") {
                "Copy s3:// path"
            } else {
                "Copy gs:// path"
            })
            .icon(&icon::COPY)
            .on_select_tx(choose(Message::Copy(format!("{}/{name}", here.root)))),
        );
        if !object.has_thumbnail() {
            menu = menu.item(
                MenuItem::new("Preview")
                    .icon(&icon::EYE)
                    .on_select_tx(choose(Message::OpenPreview(name.clone()))),
            );
        }
        menu = menu.item(
            MenuItem::new("Download…")
                .icon(&icon::DOWNLOAD)
                .on_select_tx(choose(Message::DownloadOne(name))),
        );
    } else {
        if !app.selected_links().is_empty() {
            menu = menu.item(
                MenuItem::new("Copy CDN links")
                    .icon(&icon::LINK)
                    .on_select_tx(choose(Message::CopySelectedLinks)),
            );
        }
        menu = menu.item(
            MenuItem::new("Download…")
                .icon(&icon::DOWNLOAD)
                .on_select_tx(choose(Message::DownloadSelected)),
        );
    }
    menu.separator()
        .item(
            MenuItem::new("Delete…")
                .icon(&icon::TRASH)
                .danger(true)
                .shortcut("⌘⌫")
                .on_select_tx(choose(ask_delete(app))),
        )
        .on_close(|app: &mut App| app.menu = None)
        .build(k, layer)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
}

fn ask_delete(app: &App) -> Message {
    Message::AskDelete(app.table.selected().map(str::to_owned).collect())
}

fn status_bar(app: &App, k: &Kit) -> El {
    let total = app.rows.folders.len() + app.rows.objects.len();
    let folders = format::count(total, "folder");
    let more = app.rows.next.is_some();
    let (note, action) = match (app.folders_only(), app.loading_more, more) {
        (true, true, _) => (
            format!("{folders} so far, still looking…"),
            Some(("Stop", Message::StopLoading)),
        ),
        (true, false, true) => (
            format!("{folders} so far, there may be more"),
            Some(("Keep looking", Message::LoadMore)),
        ),
        (true, false, false) => (format!("{folders}, files are hidden"), None),
        (false, true, _) => ("Loading more…".into(), None),
        (false, false, true) => (
            format!("First {total} loaded. Sorting and filtering cover these only."),
            Some(("Load more", Message::LoadMore)),
        ),
        (false, false, false) => (format::count(total, "item"), None),
    };
    let mut bar = row()
        .key("status")
        .w_full()
        .h(34.0)
        .px(16.0)
        .items_center()
        .gap(10.0)
        .child(muted(k, note).truncate());
    if let Some((label, message)) = action {
        bar = bar.child(
            Button::new(label)
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(on(message))
                .build(k)
                .key("status-action"),
        );
    }
    let selected = app.table.selected_len();
    if selected > 1 {
        bar = bar
            .child(el().grow(1.0))
            .child(muted(k, format!("{selected} selected")));
    }
    bar
}

// Inspector

fn inspector(app: &App, k: &Kit) -> El {
    // Each file gets its own identity, so nothing animates between two of them.
    let key = match app.focused() {
        Some(object) => format!("object-{}", object.name),
        None => "selection".into(),
    };
    let content = match (app.focused(), app.table.selected_len()) {
        (Some(object), _) => details(app, k, object),
        (None, 0) => {
            return placeholder(k, "Select a file to see its details.", None).key("details");
        }
        (None, n) => selection(app, k, n),
    };
    // Fills the pane, and scrolls when a long name or a small window needs it.
    col()
        .key("details")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(content.key(key).w_full().padding(16.0).gap(16.0))
}

fn selection(app: &App, k: &Kit, n: usize) -> El {
    let folder = app
        .table
        .selected()
        .next()
        .filter(|s| n == 1 && s.ends_with('/'));
    let title = match folder {
        Some(name) => name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(name)
            .to_owned(),
        None => format!("{n} selected"),
    };
    let mut actions = col().w_full().gap(8.0);
    if let Some(name) = folder {
        actions = actions.child(primary(
            k,
            Some(&icon::FOLDER),
            "Open folder",
            Message::Activate(name.to_owned()),
        ));
    }
    if !app.selected_links().is_empty() {
        actions = actions.child(primary(
            k,
            Some(&icon::LINK),
            "Copy CDN links",
            Message::CopySelectedLinks,
        ));
    }
    col().child(heading(k, title).wrap_anywhere()).child(
        actions
            .child(action(
                k,
                &icon::DOWNLOAD,
                "Download",
                Message::DownloadSelected,
            ))
            .child(delete_button(app, k)),
    )
}

fn delete_button(app: &App, k: &Kit) -> El {
    button(Some(&icon::TRASH), "Delete", ButtonVariant::Danger)
        .on_press(on(ask_delete(app)))
        .build(k)
        .key("delete")
}

fn details(app: &App, k: &Kit, object: &Object) -> El {
    let root = app.here.as_ref().map_or("", |h| h.root.as_str());
    let file = object.name.rsplit('/').next().unwrap_or(&object.name);

    let stage = col()
        .w_full()
        .h(180.0)
        .center()
        .radius(k.radius.md)
        .fill(k.c.bg_base)
        .clip_rounded(k.radius.md);
    let stage = match &app.thumbnail {
        Loading::Ready(t) => {
            // Shown at its own size at most, and shrunk to fit the stage.
            let scale = (260.0 / t.width as f32)
                .min(164.0 / t.height as f32)
                .min(1.0);
            stage.child(
                el().size(t.width as f32 * scale, t.height as f32 * scale)
                    .pixels(&t.pixels)
                    .label(format!("Preview of {file}")),
            )
        }
        Loading::Busy => stage.child(Spinner::new().build(k)),
        Loading::Failed(_) => stage.child(muted(k, "No preview for this image")),
        Loading::Idle => {
            stage.child(icon(icon::for_type(&object.content_type), 40.0).color(k.c.icon_faint))
        }
    };

    let mut content = col()
        .child(stage)
        .child(heading(k, file).wrap_anywhere().selectable(true));

    if let Some(connection) = app.connection()
        && let Some(url) = connection.cdn_url(&object.name)
    {
        let label = connection.cdn_label(&object.name).unwrap_or_default();
        content = content.child(
            col()
                .key("cdn")
                .w_full()
                .padding(12.0)
                .gap(8.0)
                .radius(k.radius.md)
                .fill(k.c.icon_accent.alpha(0.09))
                .child(muted(k, "CDN address"))
                .child(
                    text(&label)
                        .font(k.ty.text_small)
                        .color(k.c.text_base)
                        .wrap_anywhere()
                        .selectable(true),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(primary(
                            k,
                            Some(&icon::COPY),
                            "Copy link",
                            Message::Copy(url.clone()),
                        ))
                        .child(action(k, &icon::EXTERNAL, "Open", Message::OpenLink(url))),
                ),
        );
    }

    let mut actions = row().gap(8.0).child(action(
        k,
        &icon::DOWNLOAD,
        "Download",
        Message::DownloadOne(object.name.clone()),
    ));
    if !object.has_thumbnail() {
        actions = actions.child(action(
            k,
            &icon::EYE,
            "Preview",
            Message::OpenPreview(object.name.clone()),
        ));
    }
    let fact = |label: &str, value: String| {
        row()
            .w_full()
            .gap(8.0)
            .child(muted(k, label).w(64.0))
            .child(
                text(&value)
                    .font(k.ty.text_small)
                    .color(k.c.text_base)
                    .grow(1.0)
                    .wrap_anywhere()
                    .selectable(true),
            )
    };
    let or_dash = |s: &str| {
        if s.is_empty() {
            "—".into()
        } else {
            s.to_owned()
        }
    };
    let mut facts = col()
        .w_full()
        .gap(7.0)
        .child(fact("Size", format::bytes(object.size)));
    if let Loading::Ready(t) = &app.thumbnail {
        facts = facts.child(fact("Pixels", format!("{} × {}", t.width, t.height)));
    }
    // S3 listings don't tell the type.
    if app
        .connection()
        .is_some_and(|c| c.provider == Provider::Gcp)
    {
        facts = facts.child(fact("Type", or_dash(&object.content_type)));
    }
    facts = facts
        .child(fact(
            "Updated",
            format!("{} UTC", format::timestamp(&object.updated)),
        ))
        .child(fact("Storage", or_dash(&object.storage_class)))
        .child(fact("Path", format!("{root}/{}", object.name)));
    content
        .child(actions)
        .child(facts)
        .child(row().child(delete_button(app, k)))
}

// Transfers

fn transfers(app: &App, k: &Kit) -> El {
    let count = |f: fn(&Status) -> bool| app.transfers.values().filter(|t| f(&t.status)).count();
    let active = count(Status::is_active);
    let failed = count(|s| matches!(s, Status::Failed(_)));
    let exists = count(|s| *s == Status::Exists);
    let mut summary = vec![format!("{} done", count(|s| *s == Status::Done))];
    if active > 0 {
        summary.insert(0, format!("{active} in progress"));
    }
    if exists > 0 {
        summary.push(format!("{exists} already there"));
    }
    if failed > 0 {
        summary.push(format!("{failed} failed"));
    }

    let command = |label: &str, message| {
        Button::new(label)
            .variant(ButtonVariant::Ghost)
            .control_size(ControlSize::Small)
            .on_press(on(message))
            .build(k)
            .key(format!("transfers-{label}"))
    };
    let mut head = row()
        .w_full()
        .items_center()
        .gap(10.0)
        .child(heading(k, "Transfers"))
        .child(muted(k, summary.join(", ")).grow(1.0));
    if active > 0 {
        head = head.child(command("Cancel all", Message::CancelAll));
    }
    if active < app.transfers.len() {
        head = head.child(command("Clear finished", Message::ClearFinished));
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
    let mut list = col()
        .key("transfer-list")
        .w_full()
        .max_h(150.0)
        .scroll(ScrollSpec::default());
    for (id, t) in order.into_iter().take(MAX_TRANSFER_ROWS) {
        list = list.child(transfer_row(app, k, *id, t));
    }
    if hidden > 0 {
        list = list.child(muted(k, format!("and {hidden} more")));
    }
    col()
        .key("transfers")
        .w_full()
        .px(16.0)
        .pt(10.0)
        .pb(12.0)
        .gap(6.0)
        .child(el().w_full().h(1.0).fill(k.c.border_muted))
        .child(head)
        .child(list)
}

fn transfer_row(app: &App, k: &Kit, id: u64, t: &Transfer) -> El {
    let state = |label: &str, color: Color| {
        text(label)
            .font(k.ty.text_small)
            .color(color)
            .truncate()
            .help_when_truncated(label.to_owned())
    };
    let status = match &t.status {
        Status::Running => {
            // Decompressed downloads can exceed the stored size.
            let part = (t.done as f32 / t.job.total.max(1) as f32).min(1.0);
            row()
                .items_center()
                .gap(8.0)
                .child(Progress::new(Some(part)).build(k).w(56.0))
                .child(muted(
                    k,
                    format!(
                        "{} of {}",
                        format::bytes(t.done),
                        format::bytes(t.job.total)
                    ),
                ))
        }
        Status::Queued => muted(k, "Waiting"),
        Status::Done => state("Done", k.c.success.fg),
        Status::Cancelled => muted(k, "Cancelled"),
        Status::Exists => state("Already exists, not replaced", k.c.warning.fg),
        Status::Failed(e) => state(e, k.c.danger.fg),
    };
    let link = match &t.job.kind {
        Kind::Upload { name, .. } => app.cdn_url(&t.job.bucket, name),
        _ => None,
    };
    let small = |label: &str, message| {
        Button::new(label)
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Small)
            .on_press(on(message))
            .build(k)
            .key(format!("{label}-{id}"))
    };
    let button = match (&t.status, link) {
        (s, _) if s.is_active() => small("Cancel", Message::CancelTransfer(id)),
        (Status::Exists, _) => small("Replace", Message::Replace(id)),
        (Status::Failed(_) | Status::Cancelled, _) => small("Retry", Message::Retry(id)),
        (Status::Done, Some(url)) => small("Copy link", Message::Copy(url)),
        _ => el(),
    };
    let glyph = if t.job.is_upload() {
        &icon::UPLOAD
    } else {
        &icon::DOWNLOAD
    };
    let target = t.job.target();
    row()
        .key(format!("transfer-{id}"))
        .w_full()
        .h(32.0)
        .items_center()
        .gap(10.0)
        .child(icon(glyph, 14.0).color(k.c.icon_muted))
        .child(
            muted(k, &target)
                .color(k.c.text_base)
                .grow(3.0)
                .truncate_middle()
                .help_when_truncated(target),
        )
        .child(row().grow(2.0).min_w(0.0).child(status))
        .child(row().w(78.0).justify_end().child(button))
}

// Dialogs

fn dialogs(app: &App, k: &Kit, layer: &mut Vec<El>) {
    let Some(modal) = &app.modal else {
        return;
    };
    let dialog = |key: &str, title: String| {
        Dialog::new(key, title)
            .open(true)
            .fit()
            .width(460.0)
            .body_padded(true)
            .body_scrollable(true)
            .on_close_tx(on(Message::CloseModal))
    };
    let cancel = |label: &str| {
        Button::new(label)
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(on(Message::CloseModal))
            .build(k)
            .key("dialog-cancel")
    };
    let confirm = |label: &str, danger: bool, enabled: bool, message: Message| {
        let button = Button::new(label).control_size(ControlSize::Regular);
        let button = if danger {
            button.variant(ButtonVariant::Danger)
        } else {
            accented(k, button)
        };
        button
            .disabled(!enabled)
            .on_press(on(message))
            .build(k)
            .key("dialog-confirm")
    };
    let footer = |buttons: Vec<El>| {
        let line = row().w_full().gap(8.0).justify_end();
        buttons.into_iter().fold(line, El::child)
    };
    match modal {
        Modal::Connect(form) => {
            let title = if form.editing.is_some() {
                "Bucket settings"
            } else {
                "Add a bucket"
            };
            let label = match (form.busy, form.editing.is_some()) {
                (true, _) => "Checking access…",
                (_, true) => "Save",
                _ => "Connect",
            };
            let mut buttons = Vec::new();
            if let Some(bucket) = &form.editing {
                buttons.push(action(
                    k,
                    &icon::TRASH,
                    "Remove",
                    Message::AskRemove(bucket.clone()),
                ));
                buttons.push(el().grow(1.0));
            }
            buttons.push(cancel("Cancel"));
            buttons.push(confirm(label, false, !form.busy, Message::SubmitForm));
            dialog("connect", title.into())
                .child(connect_form(k, form))
                .footer(match &form.error {
                    // Next to the buttons, as the fields can scroll.
                    Some(error) => col()
                        .w_full()
                        .gap(12.0)
                        .child(body(k, error.clone()).color(k.c.danger.fg).wrap_anywhere())
                        .child(footer(buttons)),
                    None => footer(buttons),
                })
                .build(k, layer);
        }
        Modal::Remove { bucket } => dialog("remove", "Remove this bucket from the app?".into())
            .child(
                body(
                    k,
                    format!(
                        "{} is removed from the list on this computer. Files in the \
                         bucket are not touched.",
                        app.store.get(bucket).map_or(bucket, |c| &c.bucket)
                    ),
                )
                .wrap(),
            )
            .footer(footer(vec![
                cancel("Cancel"),
                confirm("Remove", true, true, Message::RemoveBucket),
            ]))
            .build(k, layer),
        Modal::Share(picked) => {
            let mut list = col().w_full().gap(8.0);
            for c in &app.store.items {
                let bucket = c.id();
                let ticked = picked.contains(&bucket);
                let key = format!("share-{bucket}");
                list = list.child(
                    Checkbox::new(ticked)
                        .label(c.title())
                        .description(c.root())
                        .on_toggle_tx(move |app: &mut App, tx| {
                            send(app, Message::ShareToggle(bucket.clone(), !ticked), tx);
                        })
                        .build(k)
                        .key(key),
                );
            }
            dialog("share", "Create a setup file".into())
                .child(
                    col()
                        .w_full()
                        .gap(14.0)
                        .child(
                            body(
                                k,
                                "Opening this file in the app adds these buckets and their CDN \
                                 addresses.",
                            )
                            .wrap(),
                        )
                        .child(list)
                        .child(
                            muted(
                                k,
                                "It holds no passwords or keys. Each person signs in with their \
                                 own Google account or AWS profile, which needs access to the \
                                 buckets.",
                            )
                            .wrap(),
                        ),
                )
                .footer(footer(vec![
                    cancel("Cancel"),
                    confirm(
                        "Save setup file",
                        false,
                        !picked.is_empty(),
                        Message::SaveSetup,
                    ),
                ]))
                .build(k, layer);
        }
        Modal::Delete(d) => delete_dialog(app, k, d, layer, &dialog, &cancel, &confirm, &footer),
        Modal::Drop { paths, target } => {
            let names = paths.iter().map(|p| {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                format!("{name}{}", if p.is_dir() { "/" } else { "" })
            });
            dialog(
                "drop",
                format!("Upload {}?", format::count(paths.len(), "item")),
            )
            .child(
                col()
                    .w_full()
                    .gap(12.0)
                    .child(body(k, format!("To {}", target.uri())).wrap_anywhere())
                    .child(name_list(k, names, paths.len()))
                    .child(muted(k, "Files that already exist are not replaced.")),
            )
            .footer(footer(vec![
                cancel("Cancel"),
                confirm("Upload", false, true, Message::ConfirmDrop),
            ]))
            .build(k, layer);
        }
        Modal::Preview {
            object,
            body: state,
        } => {
            let (content, cut) = match state {
                Loading::Failed(e) => (body(k, e.to_string()).color(k.c.danger.fg).wrap(), false),
                Loading::Ready(p) => match &p.content {
                    Some(content) => (
                        text(content)
                            .font(k.ty.mono)
                            .color(k.c.text_base)
                            .w_full()
                            .wrap_anywhere()
                            .selectable(true),
                        p.truncated,
                    ),
                    None => (
                        muted(k, "This file is not text. Download it to open it."),
                        false,
                    ),
                },
                _ => (Spinner::new().build(k), false),
            };
            let size = format::bytes(object.size);
            dialog("preview", object.name.clone())
                .description(if cut {
                    format!("First 64 KiB of {size}")
                } else {
                    size
                })
                .width(780.0)
                .height(560.0)
                .child(content)
                .build(k, layer);
        }
        Modal::Quit => dialog("quit", "Transfers are still running".into())
            .child(body(k, "Quitting cancels them. Finished files are kept.").wrap())
            .footer(footer(vec![
                cancel("Keep running"),
                confirm("Quit", true, true, Message::QuitAnyway),
            ]))
            .build(k, layer),
    }
}

fn name_list(k: &Kit, names: impl Iterator<Item = String>, total: usize) -> El {
    let mut list = col()
        .w_full()
        .padding(12.0)
        .gap(3.0)
        .radius(k.radius.md)
        .fill(k.c.bg_deep);
    for name in names.take(8) {
        list = list.child(body(k, name).truncate_middle());
    }
    if total > 8 {
        list = list.child(muted(k, format!("and {} more", total - 8)));
    }
    list
}

fn connect_form(k: &Kit, form: &ConnectForm) -> El {
    fn edit(app: &mut App) -> Option<&mut ConnectForm> {
        match &mut app.modal {
            Some(Modal::Connect(form)) if !form.busy => Some(form),
            _ => None,
        }
    }
    let field = |label: &str, input: TextInput, help: Option<String>| {
        let input = input
            .on_change(on(Message::FormEdited))
            .on_submit(on(Message::SubmitForm))
            .label(label)
            .build(k)
            .w_full();
        let mut field = Field::new().label(label).control(input);
        if let Some(help) = help {
            field = field.suffix(help);
        }
        field.build(k).w_full().key(format!("field-{label}"))
    };
    let example = match connections::parse_cdn(&form.cdn.text) {
        Ok(Some(cdn)) => format!(
            "banner/sale.png opens as {}",
            connections::cdn_url(&cdn, "banner/sale.png")
        ),
        _ => "Leave empty if this bucket has no CDN.".into(),
    };
    let fixed = form.editing.is_some();
    let mut bucket = TextInput::new(&form.bucket).placeholder("my-assets");
    let mut endpoint = TextInput::new(&form.endpoint).placeholder("https://s3.example.com");
    if fixed {
        bucket = bucket.disabled(true);
        endpoint = endpoint.disabled(true);
    } else {
        bucket = bucket.on_edit_opt(|app: &mut App| edit(app).map(|f| &mut f.bucket));
        endpoint = endpoint.on_edit_opt(|app: &mut App| edit(app).map(|f| &mut f.endpoint));
    }
    // The scroll area would cut the first outline.
    let mut fields = col().w_full().gap(16.0).pt(2.0);
    if fixed {
        fields = fields.child(muted(k, form.provider.name()));
    } else {
        let picked = Provider::ALL.iter().position(|p| *p == form.provider);
        fields = fields.child(
            SegmentedControl::new(&Provider::ALL.map(Provider::name), picked)
                .key("provider")
                .label("Provider")
                .width(None)
                .on_pick(|app: &mut App, i, tx| {
                    send(app, Message::PickProvider(Provider::ALL[i]), tx);
                })
                .build(k),
        );
    }
    fields = fields.child(field("Bucket name", bucket, None));
    if form.provider == Provider::S3 {
        fields = fields.child(field("Endpoint", endpoint, None));
    }
    if form.provider != Provider::Gcp {
        let found = if form.profiles.is_empty() {
            "None found on this computer. Create one with: aws configure".to_owned()
        } else {
            let shown = form.profiles.iter().take(6).cloned().collect::<Vec<_>>();
            let more = if form.profiles.len() > 6 { ", …" } else { "" };
            format!("Found on this computer: {}{more}", shown.join(", "))
        };
        fields = fields
            .child(field(
                "AWS profile (holds the access key)",
                TextInput::new(&form.profile)
                    .placeholder(aws::DEFAULT_PROFILE)
                    .on_edit_opt(|app: &mut App| edit(app).map(|f| &mut f.profile)),
                Some(found),
            ))
            .child(field(
                "Region (optional)",
                TextInput::new(&form.region)
                    .placeholder(if form.provider == Provider::Aws {
                        "Found automatically"
                    } else {
                        "us-east-1"
                    })
                    .on_edit_opt(|app: &mut App| edit(app).map(|f| &mut f.region)),
                None,
            ));
    }
    fields
        .child(field(
            "CDN address (optional)",
            TextInput::new(&form.cdn)
                .placeholder("cdn.example.com")
                .on_edit_opt(|app: &mut App| edit(app).map(|f| &mut f.cdn)),
            Some(example),
        ))
        .child(field(
            "Display name (optional)",
            TextInput::new(&form.label)
                .placeholder("Product images")
                .on_edit_opt(|app: &mut App| edit(app).map(|f| &mut f.label)),
            None,
        ))
}

#[allow(clippy::too_many_arguments)]
fn delete_dialog(
    app: &App,
    k: &Kit,
    d: &DeleteDialog,
    layer: &mut Vec<El>,
    dialog: &dyn Fn(&str, String) -> Dialog,
    cancel: &dyn Fn(&str) -> El,
    confirm: &dyn Fn(&str, bool, bool, Message) -> El,
    footer: &dyn Fn(Vec<El>) -> El,
) {
    let targets = match &d.targets {
        Loading::Ready(targets) => targets,
        Loading::Failed(e) => {
            return dialog("delete", "Could not list what would be deleted".into())
                .child(body(k, e.to_string()).color(k.c.danger.fg).wrap())
                .footer(footer(vec![cancel("Close")]))
                .build(k, layer);
        }
        _ => {
            return dialog("delete", "Counting files…".into())
                .child(Spinner::new().build(k))
                .footer(footer(vec![cancel("Cancel")]))
                .build(k, layer);
        }
    };
    let count = format::count(targets.len(), "file");
    if let Some(n) = d.progress {
        let part = n as f32 / targets.len().max(1) as f32;
        return dialog("delete", "Deleting…".into())
            .child(
                col()
                    .w_full()
                    .gap(8.0)
                    .child(Progress::new(Some(part)).build(k).w_full())
                    .child(muted(k, format!("{n} of {count}"))),
            )
            .footer(footer(vec![cancel("Stop")]))
            .build(k, layer);
    }

    let bytes: u64 = targets.iter().map(|o| o.size).sum();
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
    let mut content = col()
        .w_full()
        .gap(12.0)
        .child(body(k, format!("From {}", d.root)).wrap_anywhere())
        .child(name_list(k, d.picked.iter().cloned(), d.picked.len()))
        .child(body(k, recovery).wrap().color(if permanent {
            k.c.danger.fg
        } else {
            k.c.text_muted
        }));
    if d.needs_typing() && !targets.is_empty() {
        let input = TextInput::new(&d.typed)
            .placeholder(d.bucket.clone())
            .label("Bucket name")
            .on_edit_opt(|app: &mut App| match &mut app.modal {
                Some(Modal::Delete(d)) => Some(&mut d.typed),
                _ => None,
            })
            .on_submit(on(Message::ConfirmDelete))
            .build(k)
            .key("delete-typed")
            .w_full();
        content = content.child(
            Field::new()
                .label("Type the bucket name to confirm")
                .control(input)
                .build(k)
                .w_full(),
        );
    }
    dialog(
        "delete",
        format!("Delete {count} ({})?", format::bytes(bytes)),
    )
    .child(content)
    .footer(footer(vec![
        cancel("Cancel"),
        confirm("Delete", true, d.can_delete(), Message::ConfirmDelete),
    ]))
    .build(k, layer);
}
