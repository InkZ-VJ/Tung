//! Google sign-in through the gcloud CLI. Tokens stay in memory; gcloud keeps
//! the login itself.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use tokio::process::Command;
use tokio::sync::Mutex;

pub const INSTALL_URL: &str = "https://cloud.google.com/sdk/docs/install";
const MISSING: &str = "The Google Cloud CLI (gcloud) is not installed on this computer.";

/// gcloud may hand out a cached token that is already close to expiry, so
/// don't hold on to it for long.
const TOKEN_TTL: Duration = Duration::from_secs(240);

#[derive(Clone)]
pub struct Auth {
    /// `None` sends no credentials, for the emulator.
    gcloud: Option<PathBuf>,
    token: Arc<Mutex<Option<(Instant, HeaderMap)>>>,
}

impl Auth {
    pub fn none() -> Self {
        Self {
            gcloud: None,
            token: Arc::default(),
        }
    }

    pub fn gcloud() -> Self {
        Self::with_binary(find_binary(if cfg!(windows) {
            "gcloud.cmd"
        } else {
            "gcloud"
        }))
    }

    pub fn with_binary(path: PathBuf) -> Self {
        Self {
            gcloud: Some(path),
            token: Arc::default(),
        }
    }

    pub fn is_emulator(&self) -> bool {
        self.gcloud.is_none()
    }

    pub async fn headers(&self) -> Result<HeaderMap, String> {
        if self.is_emulator() {
            return Ok(HeaderMap::new());
        }
        let mut slot = self.token.lock().await;
        if let Some((at, headers)) = &*slot
            && at.elapsed() < TOKEN_TTL
        {
            return Ok(headers.clone());
        }
        let token = self.run(&["auth", "print-access-token", "--quiet"]).await?;
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "gcloud returned an unusable token".to_owned())?;
        value.set_sensitive(true);
        let headers = HeaderMap::from_iter([(AUTHORIZATION, value)]);
        *slot = Some((Instant::now(), headers.clone()));
        Ok(headers)
    }

    /// Forgets the cached token, after a new login or when it was rejected.
    pub async fn invalidate(&self) {
        *self.token.lock().await = None;
    }

    /// The account gcloud is signed in with.
    pub async fn account(&self) -> Result<Option<String>, String> {
        if self.is_emulator() {
            return Ok(Some("Emulator".into()));
        }
        let account = self.run(&["config", "get-value", "account"]).await?;
        Ok(Some(account).filter(|a| !a.is_empty() && a != "(unset)"))
    }

    /// Runs `gcloud auth login`, which opens the browser and waits.
    pub async fn login(&self) -> Result<(), String> {
        if !self.is_emulator() {
            self.run(&["auth", "login", "--brief"]).await?;
            self.invalidate().await;
        }
        Ok(())
    }

    async fn run(&self, args: &[&str]) -> Result<String, String> {
        let gcloud = self.gcloud.as_ref().ok_or("no gcloud")?;
        let mut command = Command::new(gcloud);
        command.args(args);
        output(command, "gcloud", MISSING).await
    }
}

/// What a command line tool prints, or why it failed.
pub(crate) async fn output(
    mut command: Command,
    name: &str,
    missing: &str,
) -> Result<String, String> {
    command.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = command.output().await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            missing.to_owned()
        } else {
            format!("Could not run {name}: {e}")
        }
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("{name} failed ({})", output.status)
        } else {
            stderr.to_owned()
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Whether the command line tool itself was not found.
pub fn is_missing(error: &str) -> bool {
    error.contains("is not installed on this computer")
}

/// Apps started from Finder don't inherit the shell's PATH, so look in the
/// usual install locations as well.
pub(crate) fn find_binary(name: &str) -> PathBuf {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(
        [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/opt/homebrew/share/google-cloud-sdk/bin",
            "/usr/local/share/google-cloud-sdk/bin",
            "/snap/bin",
        ]
        .map(PathBuf::from),
    );
    if let Some(home) = std::env::home_dir() {
        for dir in ["", "Downloads", "Applications"] {
            dirs.push(home.join(dir).join("google-cloud-sdk/bin"));
        }
    }
    if cfg!(windows) {
        for var in ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(var) {
                let base = PathBuf::from(base);
                dirs.push(base.join("Google/Cloud SDK/google-cloud-sdk/bin"));
                dirs.push(base.join("Amazon/AWSCLIV2"));
            }
        }
    }
    dirs.into_iter()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| name.into())
}

pub fn emulator_host() -> Option<String> {
    let host = std::env::var("STORAGE_EMULATOR_HOST").ok()?;
    let host = host.trim().trim_end_matches('/');
    if host.is_empty() {
        None
    } else if host.contains("://") {
        Some(host.to_owned())
    } else {
        Some(format!("http://{host}"))
    }
}

/// Error text including its causes.
pub fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(e) = source {
        let s = e.to_string();
        if !text.contains(&s) {
            text.push_str(": ");
            text.push_str(&s);
        }
        source = e.source();
    }
    text
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A stand-in for gcloud that is signed out until `auth login` runs.
    pub(crate) fn fake_gcloud(dir: &Path) -> PathBuf {
        let path = dir.join("gcloud");
        let script = r#"#!/bin/sh
state="$(dirname "$0")/account"
case "$1 $2" in
  "auth login") echo po@example.com > "$state" ;;
  "config get-value") if [ -f "$state" ]; then cat "$state"; else echo "(unset)"; fi ;;
  "auth print-access-token")
    echo run >> "$(dirname "$0")/calls"
    if [ -f "$state" ]; then echo "token-$(cat "$state")"
    else echo "You do not currently have an active account selected." >&2; exit 1; fi ;;
esac
"#;
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn signs_in_and_caches_the_token() {
        let dir = std::env::temp_dir().join(format!("bucket-gui-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let auth = Auth::with_binary(fake_gcloud(&dir));
        assert_eq!(auth.account().await, Ok(None));
        assert!(auth.headers().await.unwrap_err().contains("active account"));
        auth.login().await.unwrap();
        assert_eq!(auth.account().await, Ok(Some("po@example.com".into())));
        for _ in 0..3 {
            let headers = auth.headers().await.unwrap();
            assert_eq!(headers["authorization"], "Bearer token-po@example.com");
        }
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        assert_eq!(calls.lines().count(), 2, "one failure, one cached token");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn explains_a_missing_gcloud() {
        let auth = Auth::with_binary("/nowhere/gcloud".into());
        assert!(is_missing(&auth.account().await.unwrap_err()));
    }
}
