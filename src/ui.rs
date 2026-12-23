//! Connects the app logic to Rune: the window, and running what `update` asks for.

use std::sync::OnceLock;

use futures::StreamExt;
use rune::{AppHandle, AppSpec, Chrome, FileDialogOptions, Key, KeyEvent, QuitResponse, Tx};

use crate::app::{App, Message};
use crate::task::{Effect, Pick, Task};
use crate::view;

static WINDOW: OnceLock<AppHandle<App>> = OnceLock::new();

/// Runs the background work. Rune's own loop stays on the main thread.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| tokio::runtime::Runtime::new().expect("background threads"))
}

pub fn run() {
    let spec = AppSpec {
        min_size: Some((1000.0, 560.0)),
        fonts: &[
            include_bytes!("../assets/fonts/IBMPlexSansThai_400Regular.ttf"),
            include_bytes!("../assets/fonts/IBMPlexSansThai_500Medium.ttf"),
            include_bytes!("../assets/fonts/IBMPlexSansThai_600SemiBold.ttf"),
        ],
        // Covers Latin and Thai, so names look the same on every system.
        families: ("IBM Plex Sans Thai", "ui-monospace"),
        on_key: Some(on_key),
        ..AppSpec::without_init("Tung", (1180.0, 740.0), view::view)
    };
    // Lines the traffic lights up with the toolbar.
    let chrome = Chrome {
        full_size_content: true,
        traffic_lights: Some((16.0, 25.0)),
        drag_regions: true,
    };
    let app = rune::App::new_with(spec, || {
        let (app, start) = App::new();
        // Nothing has been drawn yet, so the work reports back through the
        // window's queue like everything else.
        spawn(start);
        app
    })
    .chrome(chrome)
    .on_quit_request(|app, _| {
        if app.may_quit() {
            QuitResponse::Quit
        } else {
            QuitResponse::Defer
        }
    });
    let _ = WINDOW.set(app.handle());
    app.run();
}

/// Handles a message and starts whatever it leads to.
pub fn send(app: &mut App, message: Message, tx: &mut Tx) {
    let mut task = app.update(message);
    for effect in std::mem::take(&mut task.effects) {
        apply(effect, tx);
    }
    spawn(task);
}

fn spawn(task: Task) {
    for mut job in task.jobs {
        runtime().spawn(async move {
            while let Some(message) = job.next().await {
                if let Some(window) = WINDOW.get() {
                    window.update(|app, tx| send(app, message, tx));
                }
            }
        });
    }
}

fn apply(effect: Effect, tx: &mut Tx) {
    match effect {
        Effect::Copy(text) => tx.copy(text),
        Effect::OpenUrl(url) => {
            // Only fails for addresses it refuses, and ours are always http(s).
            let _ = tx.open_url(&url);
        }
        Effect::Quit => tx.quit(),
        Effect::Pick(pick, picked) => {
            let mut options = FileDialogOptions::default();
            match pick {
                Pick::Files => {
                    tx.open_files(options, move |app: &mut App, files, tx| {
                        send(app, picked(files.unwrap_or_default()), tx);
                    });
                }
                Pick::File(extension) => {
                    let kind = extension.to_uppercase();
                    options.filters = vec![(kind, vec![extension.into()])];
                    tx.open_file(options, move |app: &mut App, file, tx| {
                        send(app, picked(file.unwrap_or_default().map(|f| vec![f])), tx);
                    });
                }
                Pick::Folder => tx.open_folder(options, move |app: &mut App, folder, tx| {
                    send(app, picked(folder.unwrap_or_default().map(|f| vec![f])), tx);
                }),
                Pick::Save(name) => {
                    options.file_name = Some(name);
                    tx.save_file(options, move |app: &mut App, file, tx| {
                        send(app, picked(file.unwrap_or_default().map(|f| vec![f])), tx);
                    });
                }
            }
        }
    }
}

fn on_key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if app.modal.is_some() {
        return false;
    }
    if rune_kit::shell::is_sidebar_toggle(event) {
        app.sidebar.toggle();
    } else if event.is_command('i') && event.mods.alt {
        app.inspector.toggle();
    } else if event.is_command('r') {
        send(app, Message::Refresh, tx);
    } else if event.is_command('f') {
        tx.focus("filter", true);
    } else if event.key == Key::Backspace && event.mods.cmd && !tx.text_focused() {
        let picked = app.table.selected().map(str::to_owned).collect();
        send(app, Message::AskDelete(picked), tx);
    } else {
        return false;
    }
    true
}
