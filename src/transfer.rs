//! Upload and download jobs, and the planning that turns a user's selection
//! into individual files.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::connections;
use crate::gcs::{Client, Object, Outcome, Result};
use futures::{SinkExt, Stream};

pub const CONCURRENCY: usize = 4;

#[derive(Debug, Clone)]
pub enum Kind {
    Upload { source: PathBuf, name: String },
    Download { object: Object, dest: PathBuf },
}

#[derive(Debug, Clone)]
pub struct Job {
    pub bucket: String,
    pub kind: Kind,
    pub total: u64,
    pub overwrite: bool,
}

impl Job {
    pub fn is_upload(&self) -> bool {
        matches!(self.kind, Kind::Upload { .. })
    }

    /// Where the data ends up, for display.
    pub fn target(&self) -> String {
        match &self.kind {
            Kind::Upload { name, .. } => format!("gs://{}/{name}", self.bucket),
            Kind::Download { dest, .. } => dest.display().to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Progress(u64),
    Finished(Result<Outcome>),
}

/// Runs a job. Dropping the stream cancels it.
pub fn run(client: Client, job: Job) -> impl Stream<Item = Event> {
    iced::stream::channel(4, async move |mut tx| {
        let done = AtomicU64::new(0);
        let progress = |n| done.store(n, Ordering::Relaxed);
        let work = async {
            match &job.kind {
                Kind::Upload { source, name } => {
                    client
                        .upload(&job.bucket, name, source, job.overwrite, progress)
                        .await
                }
                Kind::Download { object, dest } => {
                    client
                        .download(&job.bucket, object, dest, job.overwrite, progress)
                        .await
                }
            }
        };
        tokio::pin!(work);
        let mut tick = tokio::time::interval(Duration::from_millis(150));
        let result = loop {
            tokio::select! {
                result = &mut work => break result,
                _ = tick.tick() => {
                    let _ = tx.try_send(Event::Progress(done.load(Ordering::Relaxed)));
                }
            }
        };
        let _ = tx.send(Event::Finished(result)).await;
    })
}

/// Files to upload for the chosen paths; folders keep their own name as the
/// first path segment. Files holding a service account key are refused, since
/// buckets behind a CDN are public. Symlinks and Finder droppings are skipped.
pub fn plan_uploads(
    paths: &[PathBuf],
    prefix: &str,
) -> std::io::Result<Vec<(PathBuf, String, u64)>> {
    fn walk(
        path: &Path,
        name: String,
        out: &mut Vec<(PathBuf, String, u64)>,
    ) -> std::io::Result<()> {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.is_file() {
            if connections::holds_key(path) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "{} contains a private key. Nothing was uploaded.",
                        path.display()
                    ),
                ));
            }
            out.push((path.to_owned(), name, meta.len()));
        } else if meta.is_dir() {
            let mut entries = std::fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let file = utf8_name(&entry.path())?;
                if file != ".DS_Store" {
                    walk(&entry.path(), format!("{name}/{file}"), out)?;
                }
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for path in paths {
        walk(path, format!("{prefix}{}", utf8_name(path)?), &mut out)?;
    }
    Ok(out)
}

fn utf8_name(path: &Path) -> std::io::Result<String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} has no usable UTF-8 file name", path.display()),
            )
        })
}

/// Local path for an object below `dir`, or `None` if its name can't be
/// represented safely. Object names are arbitrary, so `../` must not escape.
pub fn local_path(dir: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = dir.to_owned();
    let mut parts = 0;
    for part in relative.split('/').filter(|p| !p.is_empty()) {
        let mut components = Path::new(part).components();
        let plain = matches!(components.next(), Some(Component::Normal(c)) if c == part)
            && components.next().is_none();
        if !plain || part.contains(['\\', '\0']) || (cfg!(windows) && part.contains(':')) {
            return None;
        }
        path.push(part);
        parts += 1;
    }
    (parts > 0).then_some(path)
}

/// Downloads for a set of listed objects, plus the names that were skipped
/// because they have no safe local equivalent.
pub fn plan_downloads(
    objects: Vec<Object>,
    prefix: &str,
    dir: &Path,
) -> (Vec<(Object, PathBuf)>, Vec<String>) {
    let mut jobs = Vec::new();
    let mut skipped = Vec::new();
    for object in objects {
        if object.name.ends_with('/') {
            continue; // folder placeholder
        }
        let relative = object.name.strip_prefix(prefix).unwrap_or(&object.name);
        match local_path(dir, relative) {
            Some(dest) => jobs.push((object, dest)),
            None => skipped.push(object.name),
        }
    }
    (jobs, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_names_cannot_escape_the_folder() {
        let dir = Path::new("/tmp/out");
        assert_eq!(local_path(dir, "a/b.txt"), Some(dir.join("a/b.txt")));
        assert_eq!(
            local_path(dir, "/etc//passwd"),
            Some(dir.join("etc/passwd"))
        );
        assert_eq!(local_path(dir, "../../.ssh/config"), None);
        assert_eq!(local_path(dir, "a/./b"), None);
        assert_eq!(local_path(dir, "a\\..\\b"), None);
        assert_eq!(local_path(dir, "//"), None);
    }

    #[test]
    fn folder_uploads_keep_their_structure() {
        let root = std::env::temp_dir().join(format!("bucket-gui-plan-{}", std::process::id()));
        std::fs::create_dir_all(root.join("site/css")).unwrap();
        std::fs::write(root.join("site/index.html"), "hi").unwrap();
        std::fs::write(root.join("site/css/a.css"), "").unwrap();
        std::fs::write(root.join("site/.DS_Store"), "x").unwrap();
        let plan = plan_uploads(&[root.join("site")], "web/").unwrap();
        let names: Vec<_> = plan.iter().map(|(_, n, s)| (n.as_str(), *s)).collect();
        assert_eq!(
            names,
            [("web/site/css/a.css", 0), ("web/site/index.html", 2)]
        );
        let key = r#"{"type":"service_account","client_email":"a","private_key":"b"}"#;
        std::fs::write(root.join("site/css/key.txt"), key).unwrap();
        let refused = plan_uploads(&[root.join("site")], "web/").unwrap_err();
        assert!(refused.to_string().contains("private key"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
