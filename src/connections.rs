//! Saved buckets with their optional CDN address. Setup files for sharing the
//! list have the same format. Neither holds credentials.

use std::io::Write;
use std::path::{Path, PathBuf};

use percent_encoding::utf8_percent_encode;
use serde::{Deserialize, Serialize};

use crate::gcs::SEGMENT;

/// Setup files and key files are a few KiB; don't read anything bigger.
const MAX_FILE: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    pub bucket: String,
    #[serde(default)]
    pub label: String,
    /// Normalised by [`parse_cdn`], without a trailing slash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdn: Option<String>,
}

impl Connection {
    pub fn title(&self) -> &str {
        if self.label.is_empty() {
            &self.bucket
        } else {
            &self.label
        }
    }

    pub fn cdn_url(&self, object: &str) -> Option<String> {
        self.cdn.as_deref().map(|cdn| cdn_url(cdn, object))
    }

    /// The CDN address for display, with names such as Thai ones readable.
    /// Links must use [`Self::cdn_url`].
    pub fn cdn_label(&self, object: &str) -> Option<String> {
        self.cdn.as_deref().map(|cdn| format!("{cdn}/{object}"))
    }
}

/// `asset.example.com` + `a b/ไทย.png` -> `https://asset.example.com/a%20b/...`
pub fn cdn_url(cdn: &str, object: &str) -> String {
    let path: Vec<String> = object
        .split('/')
        .map(|part| utf8_percent_encode(part, SEGMENT).to_string())
        .collect();
    format!("{cdn}/{}", path.join("/"))
}

/// Accepts `asset.example.com`, with or without `https://` and a path.
pub fn parse_cdn(text: &str) -> Result<Option<String>, String> {
    let text = text.trim().trim_end_matches('/');
    if text.is_empty() {
        return Ok(None);
    }
    let full = if text.contains("://") {
        text.to_owned()
    } else {
        format!("https://{text}")
    };
    let valid = reqwest::Url::parse(&full).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.host_str()
                .is_some_and(|h| h.contains('.') || h == "localhost")
            && u.username().is_empty()
            && u.query().is_none()
            && u.fragment().is_none()
    });
    if valid && !full.contains(char::is_whitespace) {
        Ok(Some(full))
    } else {
        Err("Enter the CDN address like asset.example.com".into())
    }
}

/// Accepts `name` or `gs://name/`.
pub fn parse_bucket(text: &str) -> Result<String, String> {
    let name = text.trim();
    let name = name.strip_prefix("gs://").unwrap_or(name);
    let name = name.trim_end_matches('/');
    let ok = (3..=222).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_.".contains(c));
    if ok {
        Ok(name.to_owned())
    } else {
        Err("Enter just the bucket name, like my-assets".into())
    }
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    buckets: Vec<Connection>,
}

pub fn parse_setup(text: &str) -> Result<Vec<Connection>, String> {
    let file: File =
        serde_json::from_str(text).map_err(|e| format!("This is not a valid setup file: {e}"))?;
    if file.version != 1 {
        return Err("This setup file was made by a newer version of the app.".into());
    }
    file.buckets
        .into_iter()
        .map(|c| {
            Ok(Connection {
                bucket: parse_bucket(&c.bucket)?,
                cdn: parse_cdn(c.cdn.as_deref().unwrap_or_default())?,
                ..c
            })
        })
        .collect()
}

/// The buckets in a setup file, whatever it is called.
pub fn sniff(path: &Path) -> Option<Vec<Connection>> {
    parse_setup(&read_text(path).ok()?).ok()
}

/// Whether a file holds a service account key. Setup files from version 0.2 do.
pub fn holds_key(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE)
        && std::fs::read_to_string(path)
            .is_ok_and(|t| t.contains("private_key") && t.contains("service_account"))
}

pub fn read_text(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Err("This file is too large to be a setup file.".into());
    }
    std::fs::read_to_string(path).map_err(|_| "This file could not be read as text.".into())
}

/// Writes connections through a temporary file, so a crash can't lose them.
pub fn write(path: &Path, buckets: &[Connection]) -> std::io::Result<()> {
    let file = File {
        version: 1,
        buckets: buckets.to_vec(),
    };
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let written = (|| {
        let mut out = std::fs::File::create_new(&temp)?;
        out.write_all(serde_json::to_string_pretty(&file)?.as_bytes())?;
        out.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

pub struct Store {
    path: PathBuf,
    pub items: Vec<Connection>,
}

impl Store {
    pub fn default_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("BUCKET_GUI_CONFIG_DIR") {
            return dir.into();
        }
        let home = std::env::home_dir().unwrap_or_default();
        let base = if cfg!(target_os = "macos") {
            home.join("Library/Application Support")
        } else if cfg!(windows) {
            std::env::var_os("APPDATA").map_or(home, PathBuf::from)
        } else {
            std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from)
        };
        base.join("bucket-gui")
    }

    /// Loads the saved buckets. An unreadable file is set aside, not
    /// overwritten, and described in the second value.
    pub fn load(dir: &Path) -> (Self, Option<String>) {
        let path = dir.join("buckets.json");
        let (items, problem) = match std::fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
            Err(e) => (Vec::new(), Some(e.to_string())),
            Ok(text) => match parse_setup(&text) {
                Ok(items) => (items, None),
                Err(e) => (Vec::new(), Some(e)),
            },
        };
        let problem = problem.map(|e| {
            let aside = path.with_extension("broken.json");
            let _ = std::fs::rename(&path, &aside);
            format!(
                "Saved buckets could not be read and were moved to {}. {e}",
                aside.display()
            )
        });
        let mut store = Self { path, items };
        // Version 0.2 kept private keys here; don't leave them behind.
        if problem.is_none() && holds_key(&store.path) {
            let problem = store.save(store.items.clone()).err();
            return (store, problem);
        }
        (store, problem)
    }

    pub fn get(&self, bucket: &str) -> Option<&Connection> {
        self.items.iter().find(|c| c.bucket == bucket)
    }

    /// Adds connections, replacing those for the same bucket, and saves.
    pub fn upsert(&mut self, new: Vec<Connection>) -> Result<(), String> {
        let mut items = self.items.clone();
        for connection in new {
            match items.iter_mut().find(|c| c.bucket == connection.bucket) {
                Some(slot) => *slot = connection,
                None => items.push(connection),
            }
        }
        self.save(items)
    }

    pub fn remove(&mut self, bucket: &str) -> Result<(), String> {
        let mut items = self.items.clone();
        items.retain(|c| c.bucket != bucket);
        self.save(items)
    }

    fn save(&mut self, items: Vec<Connection>) -> Result<(), String> {
        let save = || {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            write(&self.path, &items)
        };
        save().map_err(|e: std::io::Error| format!("Could not save the settings: {e}"))?;
        self.items = items;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn connection(bucket: &str, cdn: Option<&str>) -> Connection {
        Connection {
            bucket: bucket.into(),
            label: String::new(),
            cdn: cdn.map(Into::into),
        }
    }

    #[test]
    fn cdn_addresses() {
        let ok = |s: &str| Ok(Some(s.to_owned()));
        assert_eq!(
            parse_cdn("cdn.example.com"),
            ok("https://cdn.example.com")
        );
        assert_eq!(parse_cdn(" https://a.co/x/ "), ok("https://a.co/x"));
        assert_eq!(parse_cdn("  "), Ok(None));
        for bad in ["asset", "ftp://a.co", "a.co/?x=1", "a b.co", "https://"] {
            assert!(parse_cdn(bad).is_err(), "{bad}");
        }
        assert_eq!(
            cdn_url("https://cdn.example.com", "banner/โปร 1#.png"),
            "https://cdn.example.com/banner/%E0%B9%82%E0%B8%9B%E0%B8%A3%201%23.png"
        );
    }

    #[test]
    fn bucket_names() {
        assert_eq!(
            parse_bucket(" gs://my-bucket/ ").as_deref(),
            Ok("my-bucket")
        );
        assert!(parse_bucket("gs://b/folder").is_err());
        assert!(parse_bucket("My Bucket").is_err());
    }

    #[test]
    fn saves_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("bucket-gui-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut store, problem) = Store::load(&dir);
        assert!(problem.is_none());
        store
            .upsert(vec![
                connection("one", None),
                connection("two", Some("https://a.co")),
            ])
            .unwrap();
        store
            .upsert(vec![connection("one", Some("https://b.co"))])
            .unwrap();
        store.remove("two").unwrap();
        let (again, _) = Store::load(&dir);
        assert_eq!(again.items, [connection("one", Some("https://b.co"))]);
        let path = dir.join("buckets.json");
        assert_eq!(sniff(&path), Some(again.items));

        std::fs::write(&path, "{ nope").unwrap();
        let (broken, problem) = Store::load(&dir);
        assert!(broken.items.is_empty() && problem.is_some());
        assert!(dir.join("buckets.broken.json").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keys_from_older_versions_are_removed() {
        let dir = std::env::temp_dir().join(format!("bucket-gui-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("buckets.json");
        let old = serde_json::json!({"version": 1, "buckets": [{
            "bucket": "one", "label": "Images", "cdn": "https://a.co",
            "key": {"type": "service_account", "client_email": "a", "private_key": "hidden"},
        }]});
        std::fs::write(&path, old.to_string()).unwrap();
        let (store, problem) = Store::load(&dir);
        assert!(problem.is_none());
        assert_eq!(store.items[0].title(), "Images");
        assert!(!std::fs::read_to_string(&path).unwrap().contains("hidden"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
