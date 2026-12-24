//! AWS credentials and request signing. Profiles come from the files the AWS
//! CLI uses; the app never stores a key.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::auth::{self, find_binary};
use crate::storage::{Error, Result};

pub const DEFAULT_PROFILE: &str = "default";
/// The CLI may hand out keys that are already close to expiry, so don't hold
/// on to them for long.
const KEYS_TTL: Duration = Duration::from_secs(240);

// No Debug: this must not end up in a log.
#[derive(Clone)]
pub struct Keys {
    pub id: String,
    pub secret: String,
    pub token: Option<String>,
}

type Section = HashMap<String, String>;

#[derive(Clone)]
pub struct Profiles {
    config: PathBuf,
    credentials: PathBuf,
    cli: PathBuf,
    cache: Arc<Mutex<HashMap<String, (Instant, Keys)>>>,
}

impl Profiles {
    pub fn new() -> Self {
        let file = |var, name| {
            std::env::var_os(var).map_or_else(
                || {
                    std::env::home_dir()
                        .unwrap_or_default()
                        .join(".aws")
                        .join(name)
                },
                PathBuf::from,
            )
        };
        Self::with_files(
            file("AWS_CONFIG_FILE", "config"),
            file("AWS_SHARED_CREDENTIALS_FILE", "credentials"),
            find_binary(if cfg!(windows) { "aws.exe" } else { "aws" }),
        )
    }

    pub fn with_files(config: PathBuf, credentials: PathBuf, cli: PathBuf) -> Self {
        Self {
            config,
            credentials,
            cli,
            cache: Arc::default(),
        }
    }

    /// The settings of every profile, merged from both files.
    fn read(&self) -> HashMap<String, Section> {
        let mut all: HashMap<String, Section> = HashMap::new();
        for (path, is_config) in [(&self.config, true), (&self.credentials, false)] {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            for (name, section) in parse_ini(&text, is_config) {
                all.entry(name).or_default().extend(section);
            }
        }
        all
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.read().into_keys().collect();
        names.sort();
        names
    }

    pub async fn keys(&self, profile: &str) -> Result<Keys> {
        let mut cache = self.cache.lock().await;
        if let Some((at, keys)) = cache.get(profile)
            && at.elapsed() < KEYS_TTL
        {
            return Ok(keys.clone());
        }
        let keys = self.load(profile).await?;
        cache.insert(profile.to_owned(), (Instant::now(), keys.clone()));
        Ok(keys)
    }

    /// Forgets cached keys, after a new login or when they were rejected.
    pub async fn invalidate(&self, profile: &str) {
        self.cache.lock().await.remove(profile);
    }

    async fn load(&self, profile: &str) -> Result<Keys> {
        let Some(section) = self.read().remove(profile) else {
            return Err(Error::Auth(format!(
                "The AWS profile “{profile}” is not set up on this computer. Run: aws configure --profile {profile}"
            )));
        };
        let get = |name: &str| section.get(name).filter(|v| !v.is_empty()).cloned();
        let sso = get("sso_session").is_some() || get("sso_start_url").is_some();
        let indirect = sso || get("role_arn").is_some() || get("credential_process").is_some();
        // Plain keys work without the AWS CLI. Everything else is its job.
        if !indirect
            && let (Some(id), Some(secret)) =
                (get("aws_access_key_id"), get("aws_secret_access_key"))
        {
            let token = get("aws_session_token");
            return Ok(Keys { id, secret, token });
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Exported {
            access_key_id: String,
            secret_access_key: String,
            session_token: Option<String>,
        }
        let args = ["configure", "export-credentials", "--profile", profile];
        let json = match self.run(&args).await {
            Ok(json) => json,
            Err(e) if sso && !auth::is_missing(&e) => {
                let lower = e.to_lowercase();
                let expired = ["sso", "token", "expired"]
                    .iter()
                    .any(|w| lower.contains(w));
                return Err(if expired {
                    Error::AwsLogin(profile.to_owned())
                } else {
                    Error::Auth(e)
                });
            }
            Err(e) => return Err(Error::Auth(e)),
        };
        let keys: Exported = serde_json::from_str(&json)
            .map_err(|_| Error::Auth("The AWS CLI returned unusable credentials".into()))?;
        Ok(Keys {
            id: keys.access_key_id,
            secret: keys.secret_access_key,
            token: keys.session_token,
        })
    }

    /// Runs `aws sso login`, which opens the browser and waits.
    pub async fn login(&self, profile: &str) -> std::result::Result<(), String> {
        self.run(&["sso", "login", "--profile", profile]).await?;
        self.invalidate(profile).await;
        Ok(())
    }

    async fn run(&self, args: &[&str]) -> std::result::Result<String, String> {
        let mut command = tokio::process::Command::new(&self.cli);
        command
            .args(args)
            .env("AWS_CONFIG_FILE", &self.config)
            .env("AWS_SHARED_CREDENTIALS_FILE", &self.credentials);
        let result = auth::output(command, "aws", MISSING).await;
        // Version 1 lacks these commands and answers with a page of usage.
        result.map_err(|e| match e.contains("Invalid choice") {
            true => "This AWS profile needs version 2 of the AWS CLI. Get it from \
                     https://aws.amazon.com/cli/"
                .into(),
            false => e,
        })
    }
}

const MISSING: &str = "This AWS profile needs the AWS CLI (aws), which is not installed on this \
                       computer. Get it from https://aws.amazon.com/cli/";

impl Default for Profiles {
    fn default() -> Self {
        Self::new()
    }
}

/// Only what profiles use: `[name]`, `key = value`, comments, and nested
/// settings, which are skipped.
fn parse_ini(text: &str, is_config: bool) -> Vec<(String, Section)> {
    let mut sections: Vec<(String, Section)> = Vec::new();
    let mut known = false;
    for line in text.lines() {
        if line.starts_with([' ', '\t', '#', ';']) {
            continue;
        }
        let line = line.trim();
        if let Some(header) = line.strip_prefix('[') {
            let header = header.split(']').next().unwrap_or_default().trim();
            // The config file also has sections that are not profiles.
            let name = match header.strip_prefix("profile ") {
                Some(name) if is_config => Some(name.trim().trim_matches(['"', '\''])),
                _ if !is_config || header == DEFAULT_PROFILE => Some(header),
                _ => None,
            };
            known = name.is_some();
            if let Some(name) = name {
                sections.push((name.to_owned(), Section::new()));
            }
        } else if known
            && let Some((key, value)) = line.split_once('=')
            && let Some((_, section)) = sections.last_mut()
        {
            section.insert(key.trim().to_lowercase(), value.trim().to_owned());
        }
    }
    sections
}

// Signature Version 4

pub struct Signing<'a> {
    pub method: &'a str,
    pub host: &'a str,
    /// Percent-encoded, starting with a slash.
    pub path: &'a str,
    /// Encoded and sorted.
    pub query: &'a str,
    pub region: &'a str,
    /// Seconds since 1970.
    pub now: u64,
    pub body: &'a [u8],
}

/// The headers that authorise a request, besides `Host`.
pub fn sign(keys: &Keys, request: &Signing) -> Vec<(&'static str, String)> {
    let payload = hex(&Sha256::digest(request.body));
    let stamp = timestamp(request.now);
    let day = &stamp[..8];
    let mut signed = vec![
        ("host", request.host.to_owned()),
        ("x-amz-content-sha256", payload.clone()),
        ("x-amz-date", stamp.clone()),
    ];
    if let Some(token) = &keys.token {
        signed.push(("x-amz-security-token", token.clone()));
    }
    let names: Vec<&str> = signed.iter().map(|(name, _)| *name).collect();
    let names = names.join(";");
    let headers: String = signed.iter().map(|(n, v)| format!("{n}:{v}\n")).collect();
    let canonical = format!(
        "{}\n{}\n{}\n{headers}\n{names}\n{payload}",
        request.method, request.path, request.query
    );
    let scope = format!("{day}/{}/s3/aws4_request", request.region);
    let text = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        hex(&Sha256::digest(canonical))
    );
    let mut key = format!("AWS4{}", keys.secret).into_bytes();
    for part in [day, request.region, "s3", "aws4_request"] {
        key = hmac(&key, part);
    }
    let signature = hex(&hmac(&key, &text));
    signed.remove(0); // the HTTP client sends Host itself
    signed.push((
        "authorization",
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={signature}",
            keys.id
        ),
    ));
    signed
}

fn hmac(key: &[u8], text: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length works");
    mac.update(text.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `20130524T000000Z`
fn timestamp(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Days to a date, counting years from March so leap days come last.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(timestamp(0), "19700101T000000Z");
        assert_eq!(timestamp(951_782_400), "20000229T000000Z");
        assert_eq!(timestamp(1_369_353_600), "20130524T000000Z");
        assert_eq!(timestamp(1_798_761_599), "20261231T235959Z");
    }

    /// The "GET Bucket (List Objects)" example in the S3 documentation.
    #[test]
    fn signs_like_the_documented_example() {
        let keys = Keys {
            id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            token: None,
        };
        let headers = sign(
            &keys,
            &Signing {
                method: "GET",
                host: "examplebucket.s3.amazonaws.com",
                path: "/",
                query: "max-keys=2&prefix=J",
                region: "us-east-1",
                now: 1_369_353_600,
                body: b"",
            },
        );
        let (_, authorization) = headers.last().unwrap();
        assert!(
            authorization.ends_with(
                "Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
            ),
            "{authorization}"
        );
    }

    #[test]
    fn reads_profiles() {
        let config = "[default]\nregion = x\ns3 =\n  max = 1\n[profile \"a b\"]\nsso_session=s\n\
                      [sso-session s]\nsso_region = y\n[stray]\nregion = z\n";
        let names: Vec<_> = parse_ini(config, true)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names, ["default", "a b"]);
        let credentials = "# note\n[po]\nAWS_Access_Key_Id = id\naws_secret_access_key=a/b=c\n";
        let po = &parse_ini(credentials, false)[0];
        assert_eq!(po.0, "po");
        assert_eq!(po.1["aws_access_key_id"], "id");
        assert_eq!(po.1["aws_secret_access_key"], "a/b=c");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sso_profiles_go_through_the_cli() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("bucket-gui-aws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("aws");
        let script = r#"#!/bin/sh
cd "$(dirname "$0")"
case "$1 $2" in
  "sso login") echo "$4" > login ;;
  "configure export-credentials")
    if [ -f login ]; then echo '{"Version":1,"AccessKeyId":"i","SecretAccessKey":"s","SessionToken":"t"}'
    else echo "Error when retrieving token from sso: Token has expired and refresh failed" >&2; exit 255; fi ;;
esac
"#;
        std::fs::write(&cli, script).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = dir.join("config");
        std::fs::write(&config, "[profile po]\nsso_session = main\n").unwrap();
        let credentials = dir.join("credentials");
        std::fs::write(
            &credentials,
            "[plain]\naws_access_key_id = p\naws_secret_access_key = q\n",
        )
        .unwrap();
        let profiles = Profiles::with_files(config, credentials, cli);

        assert_eq!(profiles.names(), ["plain", "po"]);
        assert_eq!(profiles.keys("plain").await.ok().unwrap().id, "p");
        let missing = profiles.keys("nope").await.err().unwrap();
        assert!(missing.to_string().contains("not set up"));
        let expired = profiles.keys("po").await.err().unwrap();
        assert_eq!(expired, Error::AwsLogin("po".into()));
        profiles.login("po").await.unwrap();
        let keys = profiles.keys("po").await.ok().unwrap();
        assert_eq!((keys.id.as_str(), keys.token.as_deref()), ("i", Some("t")));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
