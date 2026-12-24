//! Saved buckets: where they are and their optional CDN address. Setup files for sharing the
//! list have the same format. Neither holds credentials.

use std::io::Write;
use std::path::{Path, PathBuf};

use percent_encoding::utf8_percent_encode;
use serde::{Deserialize, Serialize};

use crate::aws::DEFAULT_PROFILE;
use crate::storage::SEGMENT;

/// Setup files and key files are a few KiB; don't read anything bigger.
const MAX_FILE: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[default]
    Gcp,
    Aws,
    /// Another server with the S3 API, at the connection's endpoint.
    S3,
}

impl Provider {
    pub const ALL: [Provider; 3] = [Provider::Gcp, Provider::Aws, Provider::S3];

    pub fn name(self) -> &'static str {
        match self {
            Provider::Gcp => "Google Cloud",
            Provider::Aws => "Amazon S3",
            Provider::S3 => "S3 compatible",
        }
    }

    /// For paths such as `gs://bucket/file`.
    pub fn scheme(self) -> &'static str {
        match self {
            Provider::Gcp => "gs",
            Provider::Aws | Provider::S3 => "s3",
        }
    }

    fn is_default(&self) -> bool {
        *self == Provider::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    #[serde(default, skip_serializing_if = "Provider::is_default")]
    pub provider: Provider,
    pub bucket: String,
    #[serde(default)]
    pub label: String,
    /// Normalised by [`parse_cdn`], without a trailing slash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdn: Option<String>,
    /// Address of an S3 compatible server, normalised by [`parse_endpoint`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// S3 only. Usually found without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// S3 only: the name of the AWS profile that holds the access key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl Connection {
    /// Checks and tidies what was typed or read from a file.
    pub fn normalised(self) -> Result<Self, String> {
        let bucket = parse_bucket(&self.bucket)?;
        let tidy = |text: Option<String>| {
            let text = text?.trim().to_owned();
            (!text.is_empty()).then_some(text)
        };
        let on_s3 = self.provider != Provider::Gcp;
        let region = tidy(self.region).filter(|_| on_s3);
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if region.as_ref().is_some_and(|r| !r.chars().all(plain)) {
            return Err("Enter the region like ap-southeast-1".into());
        }
        let profile = tidy(self.profile).filter(|p| on_s3 && p != DEFAULT_PROFILE);
        if profile
            .as_ref()
            .is_some_and(|p| p.starts_with('-') || p.contains(char::is_control))
        {
            return Err("Enter the name of an AWS profile".into());
        }
        let endpoint = if self.provider == Provider::S3 {
            let endpoint = parse_endpoint(self.endpoint.as_deref().unwrap_or_default())?;
            // Some consoles show the address with the bucket in it.
            let short = endpoint.strip_suffix(&format!("/{bucket}"));
            Some(short.unwrap_or(&endpoint).to_owned())
        } else {
            None
        };
        Ok(Self {
            provider: self.provider,
            label: self.label.trim().to_owned(),
            cdn: parse_cdn(self.cdn.as_deref().unwrap_or_default())?,
            bucket,
            endpoint,
            region,
            profile,
        })
    }

    /// Tells buckets with the same name at different providers apart.
    pub fn id(&self) -> String {
        match (self.provider, &self.endpoint) {
            (Provider::Gcp, _) => self.bucket.clone(),
            (_, None) => self.root(),
            (_, Some(endpoint)) => format!("{endpoint}/{}", self.bucket),
        }
    }

    /// `gs://bucket` or `s3://bucket`
    pub fn root(&self) -> String {
        format!("{}://{}", self.provider.scheme(), self.bucket)
    }

    pub fn profile(&self) -> &str {
        self.profile.as_deref().unwrap_or(DEFAULT_PROFILE)
    }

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
    if text.trim().is_empty() {
        return Ok(None);
    }
    match parse_url(text) {
        Some((url, host)) if host.contains('.') || host == "localhost" => Ok(Some(url)),
        _ => Err("Enter the CDN address like asset.example.com".into()),
    }
}

/// Accepts `minio.example.com:9000`, with or without `https://` and a path.
pub fn parse_endpoint(text: &str) -> Result<String, String> {
    let url = parse_url(text).map(|(url, _)| url);
    url.ok_or_else(|| "Enter the endpoint like https://s3.example.com".into())
}

/// An address without a trailing slash, and its host.
fn parse_url(text: &str) -> Option<(String, String)> {
    let text = text.trim().trim_end_matches('/');
    let full = if text.contains("://") {
        text.to_owned()
    } else {
        format!("https://{text}")
    };
    let url = reqwest::Url::parse(&full).ok()?;
    let host = url.host_str()?.to_owned();
    let valid = matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && !full.contains(char::is_whitespace);
    valid.then_some((full, host))
}

/// Accepts `name`, `gs://name/` or `s3://name/`.
pub fn parse_bucket(text: &str) -> Result<String, String> {
    let name = text.trim();
    let name = name
        .strip_prefix("gs://")
        .or_else(|| name.strip_prefix("s3://"))
        .unwrap_or(name);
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
    if !(1..=2).contains(&file.version) {
        return Err("This setup file was made by a newer version of the app.".into());
    }
    file.buckets
        .into_iter()
        .map(Connection::normalised)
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
    let only_gcp = buckets.iter().all(|c| c.provider == Provider::Gcp);
    let file = File {
        // Versions before 0.5 would take S3 buckets for ones on Google Cloud.
        version: if only_gcp { 1 } else { 2 },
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

    pub fn get(&self, id: &str) -> Option<&Connection> {
        self.items.iter().find(|c| c.id() == id)
    }

    /// Adds connections, replacing those for the same bucket, and saves.
    pub fn upsert(&mut self, new: Vec<Connection>) -> Result<(), String> {
        let mut items = self.items.clone();
        for connection in new {
            match items.iter_mut().find(|c| c.id() == connection.id()) {
                Some(slot) => *slot = connection,
                None => items.push(connection),
            }
        }
        self.save(items)
    }

    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        let mut items = self.items.clone();
        items.retain(|c| c.id() != id);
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
            cdn: cdn.map(Into::into),
            ..Default::default()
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
    fn s3_connections() {
        let typed = Connection {
            provider: Provider::S3,
            bucket: "s3://assets".into(),
            endpoint: Some("minio.example.com:9000/assets/".into()),
            region: Some(" ".into()),
            profile: Some("default".into()),
            ..Default::default()
        };
        let there = typed.clone().normalised().unwrap();
        assert_eq!(
            there.endpoint.as_deref(),
            Some("https://minio.example.com:9000")
        );
        assert_eq!(
            (there.region.as_deref(), there.profile()),
            (None, "default")
        );
        assert_eq!(there.root(), "s3://assets");

        let amazon = Connection {
            provider: Provider::Aws,
            ..there.clone()
        };
        let amazon = amazon.normalised().unwrap();
        assert_eq!(amazon.endpoint, None);
        let ids = [connection("assets", None).id(), amazon.id(), there.id()];
        assert_eq!(
            ids,
            [
                "assets",
                "s3://assets",
                "https://minio.example.com:9000/assets"
            ]
        );
        for (endpoint, profile) in [("", ""), ("ftp://a", ""), ("a.co", "--query")] {
            let bad = Connection {
                endpoint: Some(endpoint.into()),
                profile: Some(profile.into()),
                ..typed.clone()
            };
            assert!(bad.normalised().is_err(), "{endpoint} {profile}");
        }

        // Older versions must refuse a file with S3 buckets, not misread it.
        let path = std::env::temp_dir().join(format!("bucket-gui-version-{}", std::process::id()));
        write(&path, &[connection("one", None)]).unwrap();
        assert!(read_text(&path).unwrap().contains("\"version\": 1"));
        write(&path, std::slice::from_ref(&there)).unwrap();
        assert!(read_text(&path).unwrap().contains("\"version\": 2"));
        assert_eq!(sniff(&path), Some(vec![there]));
        std::fs::remove_file(path).unwrap();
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
