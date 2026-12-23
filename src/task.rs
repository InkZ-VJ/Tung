//! What `App::update` wants done: background work that reports back with
//! messages, and requests to the window. Keeps the logic free of UI calls.

use std::path::PathBuf;

use futures::channel::mpsc;
use futures::future::AbortHandle;
use futures::stream::{self, BoxStream, SelectAll};
use futures::{Stream, StreamExt};

use crate::app::Message;

/// A native file dialog.
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    /// One file with this extension.
    File(&'static str),
    Files,
    Folder,
    /// Where to save, starting from this name.
    Save(String),
}

/// Turns the chosen paths, or `None` when cancelled, into a message.
pub type Picked = Box<dyn FnOnce(Option<Vec<PathBuf>>) -> Message>;

pub enum Effect {
    Copy(String),
    OpenUrl(String),
    Pick(Pick, Picked),
    Quit,
}

#[derive(Default)]
pub struct Task {
    pub jobs: Vec<BoxStream<'static, Message>>,
    pub effects: Vec<Effect>,
}

/// Stops the work it was created with.
#[derive(Debug, Clone)]
pub struct Handle(AbortHandle);

impl Handle {
    pub fn abort(&self) {
        self.0.abort();
    }
}

impl Task {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn done(message: Message) -> Self {
        Self::stream(stream::iter([message]))
    }

    pub fn perform<T: 'static>(
        work: impl Future<Output = T> + Send + 'static,
        report: impl FnOnce(T) -> Message + Send + 'static,
    ) -> Self {
        Self::stream(stream::once(async move { report(work.await) }))
    }

    pub fn stream(stream: impl Stream<Item = Message> + Send + 'static) -> Self {
        Self {
            jobs: vec![stream.boxed()],
            effects: Vec::new(),
        }
    }

    pub fn run<T: 'static>(
        stream: impl Stream<Item = T> + Send + 'static,
        report: impl FnMut(T) -> Message + Send + 'static,
    ) -> Self {
        Self::stream(stream.map(report))
    }

    pub fn batch(tasks: impl IntoIterator<Item = Task>) -> Self {
        let mut all = Self::default();
        for task in tasks {
            all.jobs.extend(task.jobs);
            all.effects.extend(task.effects);
        }
        all
    }

    fn effect(effect: Effect) -> Self {
        Self {
            jobs: Vec::new(),
            effects: vec![effect],
        }
    }

    pub fn copy(text: String) -> Self {
        Self::effect(Effect::Copy(text))
    }

    pub fn open_url(url: String) -> Self {
        Self::effect(Effect::OpenUrl(url))
    }

    pub fn quit() -> Self {
        Self::effect(Effect::Quit)
    }

    pub fn pick(
        pick: Pick,
        picked: impl FnOnce(Option<Vec<PathBuf>>) -> Message + 'static,
    ) -> Self {
        Self::effect(Effect::Pick(pick, Box::new(picked)))
    }

    /// Makes the background work stoppable. Its resources are dropped then.
    pub fn abortable(self) -> (Self, Handle) {
        let jobs: SelectAll<_> = stream::select_all(self.jobs);
        let (jobs, handle) = stream::abortable(jobs);
        let task = Self {
            jobs: vec![jobs.boxed()],
            effects: self.effects,
        };
        (task, Handle(handle))
    }
}

/// A stream fed by an async function through a channel.
pub fn channel<T: Send + 'static>(
    size: usize,
    work: impl AsyncFnOnce(mpsc::Sender<T>) + 'static,
) -> impl Stream<Item = T> {
    let (tx, rx) = mpsc::channel(size);
    let runner = stream::once(work(tx)).filter_map(|()| async { None });
    stream::select(rx, runner)
}
